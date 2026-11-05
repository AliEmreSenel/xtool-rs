//! UIKit NIBArchive object graphs.
//!
//! A 50-byte header contains version numbers and four count/offset pairs:
//! objects, keys, typed values and class names. An object is three varints
//! (class index, first value, value count). A value is a key index, a raw
//! type byte and its payload. Strings are NSString objects, not key indices.
//! Varints store the least significant seven bits first; bit 7 marks the
//! final byte. See https://github.com/matsmattsson/nibsqueeze/blob/master/NibArchive.md.

use crate::{Error, Result};

pub const MAGIC: &[u8; 10] = b"NIBArchive";
pub const HEADER: usize = 50;

#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    /// Convenience for the writer: intern an NSString and reference it.
    String(String),
    Inline(String),
    Reference(u32),
    Number(u64),
    Integer(i64),
    Real(f64),
    Bool(bool),
    Data(Vec<u8>),
    Nil,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Object {
    pub class: String,
    pub properties: Vec<(String, Value)>,
}

#[derive(Debug, Clone)]
pub struct Archive {
    pub objects: u32,
    /// The key table. Class names and string contents live in separate tables.
    pub pool: Vec<Vec<u8>>,
    pub classes: Vec<Vec<u8>>,
    records: Vec<Object>,
    bytes: Vec<u8>,
}

pub fn varint(mut value: u64) -> Vec<u8> {
    let mut out = Vec::new();
    while value >= 128 {
        out.push((value & 127) as u8);
        value >>= 7;
    }
    out.push(value as u8 | 128);
    out
}

pub fn read_varint(bytes: &[u8], at: &mut usize) -> Result<u64> {
    let mut value = 0u64;
    for shift in (0..64).step_by(7) {
        let byte = *bytes
            .get(*at)
            .ok_or_else(|| Error::msg("truncated nib varint"))?;
        *at += 1;
        if shift == 63 && byte & 0x7e != 0 {
            return Err(Error::msg("overflowing nib varint"));
        }
        value |= ((byte & 127) as u64) << shift;
        if byte & 128 != 0 {
            return Ok(value);
        }
    }
    Err(Error::msg("overflowing nib varint"))
}

fn take<'a>(bytes: &'a [u8], at: &mut usize, count: usize) -> Result<&'a [u8]> {
    let end = at
        .checked_add(count)
        .ok_or_else(|| Error::msg("nib length overflow"))?;
    let value = bytes
        .get(*at..end)
        .ok_or_else(|| Error::msg("truncated nib value"))?;
    *at = end;
    Ok(value)
}

impl Archive {
    pub fn write(&self) -> Vec<u8> {
        self.bytes.clone()
    }

    pub fn records(&self) -> Result<Vec<Object>> {
        Ok(self.records.clone())
    }

    pub fn string<'a>(&'a self, value: &'a Value) -> Option<&'a str> {
        match value {
            Value::String(s) | Value::Inline(s) => Some(s),
            Value::Reference(id) => {
                let object = self.records.get(*id as usize)?;
                if object.class != "NSString" {
                    return None;
                }
                object
                    .properties
                    .iter()
                    .find_map(|(key, value)| match (key.as_str(), value) {
                        ("NS.bytes", Value::Data(bytes)) => std::str::from_utf8(bytes).ok(),
                        _ => None,
                    })
            }
            _ => None,
        }
    }

    pub fn read(bytes: &[u8]) -> Result<Self> {
        if bytes.len() < HEADER || &bytes[..10] != MAGIC {
            return Err(Error::msg("not a NIBArchive"));
        }
        let words: Vec<u32> = bytes[10..HEADER]
            .chunks_exact(4)
            .map(|word| u32::from_le_bytes(word.try_into().unwrap()))
            .collect();
        if words[0] != 1 || !matches!(words[1], 9 | 10) {
            return Err(Error::msg(format!(
                "unsupported nib version {}.{}",
                words[0], words[1]
            )));
        }
        let counts = [words[2], words[4], words[6], words[8]];
        let offsets = [
            words[3] as usize,
            words[5] as usize,
            words[7] as usize,
            words[9] as usize,
            bytes.len(),
        ];
        if offsets[0] < HEADER || offsets.windows(2).any(|p| p[0] > p[1]) {
            return Err(Error::msg("nib tables do not run in order"));
        }
        // Every entry consumes at least one byte. Check before allocating.
        for i in 0..4 {
            if counts[i] as usize > offsets[i + 1] - offsets[i] {
                return Err(Error::msg("nib table count exceeds its data"));
            }
        }
        let table = |i: usize| &bytes[offsets[i]..offsets[i + 1]];
        let mut pool = Vec::new();
        let mut at = 0;
        for _ in 0..counts[1] {
            let len = read_varint(table(1), &mut at)? as usize;
            pool.push(take(table(1), &mut at, len)?.to_vec());
        }
        if at != table(1).len() {
            return Err(Error::msg("nib key count does not match its table"));
        }
        let mut classes = Vec::new();
        let mut at = 0;
        for _ in 0..counts[3] {
            let len = read_varint(table(3), &mut at)? as usize;
            let extra = read_varint(table(3), &mut at)? as usize;
            let extra_bytes = extra
                .checked_mul(4)
                .ok_or_else(|| Error::msg("nib class length overflow"))?;
            take(table(3), &mut at, extra_bytes)?;
            let name = take(table(3), &mut at, len)?;
            if name.last() != Some(&0) {
                return Err(Error::msg("unterminated nib class name"));
            }
            classes.push(name[..name.len() - 1].to_vec());
        }
        let mut values = Vec::new();
        let mut at = 0;
        for _ in 0..counts[2] {
            let key = read_varint(table(2), &mut at)? as usize;
            let key = pool
                .get(key)
                .ok_or_else(|| Error::msg("invalid nib key reference"))?;
            let key = String::from_utf8(key.clone()).map_err(|_| Error::msg("non-UTF8 nib key"))?;
            let tag = take(table(2), &mut at, 1)?[0];
            let value = match tag {
                0 => Value::Integer(take(table(2), &mut at, 1)?[0] as i8 as i64),
                1 => Value::Integer(i16::from_le_bytes(
                    take(table(2), &mut at, 2)?.try_into().unwrap(),
                ) as i64),
                2 => Value::Integer(i32::from_le_bytes(
                    take(table(2), &mut at, 4)?.try_into().unwrap(),
                ) as i64),
                3 => Value::Integer(i64::from_le_bytes(
                    take(table(2), &mut at, 8)?.try_into().unwrap(),
                )),
                4 => Value::Bool(false),
                5 => Value::Bool(true),
                6 => Value::Real(
                    f32::from_le_bytes(take(table(2), &mut at, 4)?.try_into().unwrap()) as f64,
                ),
                7 => Value::Real(f64::from_le_bytes(
                    take(table(2), &mut at, 8)?.try_into().unwrap(),
                )),
                8 => {
                    let len = read_varint(table(2), &mut at)? as usize;
                    Value::Data(take(table(2), &mut at, len)?.to_vec())
                }
                9 => Value::Nil,
                10 => {
                    let id = u32::from_le_bytes(take(table(2), &mut at, 4)?.try_into().unwrap());
                    if id >= counts[0] {
                        return Err(Error::msg("invalid nib object reference"));
                    }
                    Value::Reference(id)
                }
                _ => return Err(Error::msg(format!("invalid nib value type {tag}"))),
            };
            values.push((key, value));
        }
        if at != table(2).len() {
            return Err(Error::msg("nib value count does not match its table"));
        }
        let mut records = Vec::new();
        let mut at = 0;
        for _ in 0..counts[0] {
            let class = read_varint(table(0), &mut at)? as usize;
            let first = read_varint(table(0), &mut at)? as usize;
            let count = read_varint(table(0), &mut at)? as usize;
            let class = classes
                .get(class)
                .ok_or_else(|| Error::msg("invalid nib class reference"))?;
            let class =
                String::from_utf8(class.clone()).map_err(|_| Error::msg("non-UTF8 nib class"))?;
            let end = first
                .checked_add(count)
                .ok_or_else(|| Error::msg("nib value range overflow"))?;
            let properties = values
                .get(first..end)
                .ok_or_else(|| Error::msg("invalid nib object value range"))?
                .to_vec();
            records.push(Object { class, properties });
        }
        if at != table(0).len() {
            return Err(Error::msg("nib object count does not match its table"));
        }
        Ok(Self {
            objects: counts[0],
            pool,
            classes,
            records,
            bytes: bytes.to_vec(),
        })
    }
}

fn intern(table: &mut Vec<Vec<u8>>, bytes: &[u8]) -> usize {
    match table.iter().position(|item| item == bytes) {
        Some(index) => index,
        None => {
            table.push(bytes.to_vec());
            table.len() - 1
        }
    }
}

pub fn build(objects: &[Object]) -> Archive {
    let mut records = objects.to_vec();
    let mut strings: Vec<(String, u32)> = Vec::new();
    for object in &mut records {
        for (_, value) in &mut object.properties {
            if let Value::String(text) | Value::Inline(text) = value {
                let id = match strings.iter().find(|(s, _)| s == text) {
                    Some((_, id)) => *id,
                    None => {
                        let id = (objects.len() + strings.len()) as u32;
                        strings.push((text.clone(), id));
                        id
                    }
                };
                *value = Value::Reference(id);
            }
        }
    }
    for (text, _) in strings {
        records.push(Object {
            class: "NSString".into(),
            properties: vec![("NS.bytes".into(), Value::Data(text.into_bytes()))],
        });
    }
    let mut keys = Vec::new();
    let mut classes = Vec::new();
    let mut object_data = Vec::new();
    let mut value_data = Vec::new();
    let mut value_count = 0u32;
    for record in &records {
        object_data.extend(varint(intern(&mut classes, record.class.as_bytes()) as u64));
        object_data.extend(varint(value_count as u64));
        object_data.extend(varint(record.properties.len() as u64));
        value_count += record.properties.len() as u32;
        for (key, value) in &record.properties {
            value_data.extend(varint(intern(&mut keys, key.as_bytes()) as u64));
            match value {
                Value::Number(v) => {
                    value_data.push(3);
                    value_data.extend(v.to_le_bytes());
                }
                Value::Integer(v) => {
                    value_data.push(3);
                    value_data.extend(v.to_le_bytes());
                }
                Value::Real(v) => {
                    value_data.push(7);
                    value_data.extend(v.to_le_bytes());
                }
                Value::Bool(v) => value_data.push(if *v { 5 } else { 4 }),
                Value::Data(bytes) => {
                    value_data.push(8);
                    value_data.extend(varint(bytes.len() as u64));
                    value_data.extend(bytes);
                }
                Value::Nil => value_data.push(9),
                Value::Reference(id) => {
                    value_data.push(10);
                    value_data.extend(id.to_le_bytes());
                }
                Value::String(_) | Value::Inline(_) => unreachable!("strings normalized above"),
            }
        }
    }
    let mut key_data = Vec::new();
    for key in &keys {
        key_data.extend(varint(key.len() as u64));
        key_data.extend(key);
    }
    let mut class_data = Vec::new();
    for class in &classes {
        class_data.extend(varint(class.len() as u64 + 1));
        class_data.extend(varint(0));
        class_data.extend(class);
        class_data.push(0);
    }
    let object_offset = HEADER as u32;
    let key_offset = object_offset + object_data.len() as u32;
    let value_offset = key_offset + key_data.len() as u32;
    let class_offset = value_offset + value_data.len() as u32;
    let mut bytes = MAGIC.to_vec();
    for word in [
        1,
        9,
        records.len() as u32,
        object_offset,
        keys.len() as u32,
        key_offset,
        value_count,
        value_offset,
        classes.len() as u32,
        class_offset,
    ] {
        bytes.extend(word.to_le_bytes());
    }
    bytes.extend(object_data);
    bytes.extend(key_data);
    bytes.extend(value_data);
    bytes.extend(class_data);
    Archive {
        objects: records.len() as u32,
        pool: keys,
        classes,
        records,
        bytes,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn varints_are_little_endian_and_bounded() {
        for (value, bytes) in [
            (0, vec![0x80]),
            (127, vec![0xff]),
            (128, vec![0, 0x81]),
            (16383, vec![127, 255]),
            (16384, vec![0, 0, 129]),
        ] {
            assert_eq!(varint(value), bytes);
            assert_eq!(read_varint(&bytes, &mut 0).unwrap(), value);
        }
        assert!(read_varint(&[0; 11], &mut 0).is_err());
    }

    #[test]
    fn known_wire_bytes_have_independent_counted_tables() {
        // One NSObject, one key "enabled", one true value. The wire bytes
        // are specified directly rather than generated by the writer.
        let mut bytes = b"NIBArchive".to_vec();
        for word in [1u32, 9, 1, 50, 1, 53, 1, 61, 1, 63] {
            bytes.extend(word.to_le_bytes());
        }
        bytes.extend([0x80, 0x80, 0x81]); // class 0, first value 0, one value
        bytes.extend(b"\x87enabled");
        bytes.extend([0x80, 5]); // key 0, BOOL true (raw tag, not varint)
        bytes.extend(b"\x89\x80NSObject\0");
        let archive = Archive::read(&bytes).unwrap();
        assert_eq!(
            archive.records[0],
            Object {
                class: "NSObject".into(),
                properties: vec![("enabled".into(), Value::Bool(true))]
            }
        );
        assert_eq!(build(&archive.records).write(), bytes);
        for end in 0..bytes.len() {
            assert!(Archive::read(&bytes[..end]).is_err(), "truncation at {end}");
        }
    }

    #[test]
    fn strings_are_objects_and_values_have_explicit_types() {
        let objects = vec![Object {
            class: "NSObject".into(),
            properties: vec![
                ("title".into(), Value::String("hello".into())),
                ("again".into(), Value::String("hello".into())),
                ("count".into(), Value::Integer(-2)),
                ("size".into(), Value::Real(2.5)),
                ("missing".into(), Value::Nil),
            ],
        }];
        let archive = Archive::read(&build(&objects).write()).unwrap();
        assert_eq!(archive.objects, 2);
        assert_eq!(archive.records[1].class, "NSString");
        assert_eq!(
            archive.string(&archive.records[0].properties[0].1),
            Some("hello")
        );
        assert_eq!(
            archive.records[0].properties[0].1,
            archive.records[0].properties[1].1
        );
        assert_eq!(archive.records[0].properties[2].1, Value::Integer(-2));
        assert_eq!(archive.records[0].properties[3].1, Value::Real(2.5));
        assert!(!archive.pool.iter().any(|key| key == b"hello"));
    }

    #[test]
    fn malformed_table_indices_are_rejected() {
        let bytes = build(&[Object {
            class: "NSObject".into(),
            properties: vec![("bad".into(), Value::Reference(99))],
        }])
        .write();
        assert!(Archive::read(&bytes)
            .unwrap_err()
            .to_string()
            .contains("object reference"));
        let mut bytes = build(&[Object {
            class: "NSObject".into(),
            properties: vec![],
        }])
        .write();
        bytes[50] = 0xff;
        assert!(Archive::read(&bytes)
            .unwrap_err()
            .to_string()
            .contains("class reference"));
    }
}
