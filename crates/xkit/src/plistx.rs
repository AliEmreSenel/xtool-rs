//! Helpers for Apple property lists.
//!
//! Grand Slam speaks XML plists, lockdownd speaks binary plists, and provisioning
//! profiles embed one, so most protocol code needs cheap conversions.

use plist::{Dictionary, Value};

use crate::{Error, Result};

/// Decode a plist in any supported encoding (binary, XML, plain text).
pub fn decode(data: &[u8]) -> Result<Value> {
    let mut cursor = std::io::Cursor::new(data);
    Ok(Value::from_reader(&mut cursor)?)
}

pub fn encode_xml(value: &Value) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    value.to_writer_xml(&mut out)?;
    Ok(out)
}

/// XML the way CoreFoundation writes it, as macOS's `PlistBuddy` and
/// `plutil` save a file: dictionary keys sorted, one tab per level, only
/// `&`, `<` and `>` escaped, and a newline after the closing tag. A file
/// a Mac saved this way reads back to the same bytes once edited back.
pub fn encode_xml_cf(value: &Value) -> Vec<u8> {
    let mut out = String::from(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
         <plist version=\"1.0\">\n",
    );
    write_cf(&mut out, value, 0);
    out.push_str("</plist>\n");
    out.into_bytes()
}

fn escape_cf(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn write_cf(out: &mut String, value: &Value, depth: usize) {
    let pad = "\t".repeat(depth);
    match value {
        Value::Dictionary(dict) if dict.is_empty() => out.push_str(&format!("{pad}<dict/>\n")),
        Value::Dictionary(dict) => {
            out.push_str(&format!("{pad}<dict>\n"));
            let mut keys: Vec<&String> = dict.keys().collect();
            keys.sort();
            for key in keys {
                out.push_str(&format!("{pad}\t<key>{}</key>\n", escape_cf(key)));
                if let Some(value) = dict.get(key) {
                    write_cf(out, value, depth + 1);
                }
            }
            out.push_str(&format!("{pad}</dict>\n"));
        }
        Value::Array(items) if items.is_empty() => out.push_str(&format!("{pad}<array/>\n")),
        Value::Array(items) => {
            out.push_str(&format!("{pad}<array>\n"));
            for item in items {
                write_cf(out, item, depth + 1);
            }
            out.push_str(&format!("{pad}</array>\n"));
        }
        Value::Boolean(true) => out.push_str(&format!("{pad}<true/>\n")),
        Value::Boolean(false) => out.push_str(&format!("{pad}<false/>\n")),
        Value::Integer(n) => out.push_str(&format!("{pad}<integer>{n}</integer>\n")),
        Value::Real(r) => out.push_str(&format!("{pad}<real>{r}</real>\n")),
        Value::String(text) => {
            out.push_str(&format!("{pad}<string>{}</string>\n", escape_cf(text)))
        }
        Value::Date(date) => {
            let time: std::time::SystemTime = (*date).into();
            let stamp = chrono::DateTime::<chrono::Utc>::from(time).format("%Y-%m-%dT%H:%M:%SZ");
            out.push_str(&format!("{pad}<date>{stamp}</date>\n"));
        }
        Value::Data(bytes) => {
            use base64::Engine as _;
            let encoded = base64::engine::general_purpose::STANDARD.encode(bytes);
            out.push_str(&format!("{pad}<data>\n"));
            for line in encoded.as_bytes().chunks(76) {
                out.push_str(&format!("{pad}{}\n", String::from_utf8_lossy(line)));
            }
            out.push_str(&format!("{pad}</data>\n"));
        }
        Value::Uid(uid) => out.push_str(&format!(
            "{pad}<dict>\n{pad}\t<key>CF$UID</key>\n{pad}\t<integer>{}</integer>\n{pad}</dict>\n",
            uid.get()
        )),
        _ => {}
    }
}

pub fn encode_binary(value: &Value) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    value.to_writer_binary(&mut out)?;
    Ok(out)
}

/// Build a dictionary: `dict_of(|d| { d.insert("Key".into(), Value::from(1)); })`.
pub fn dict_of(f: impl FnOnce(&mut Dictionary)) -> Dictionary {
    let mut d = Dictionary::new();
    f(&mut d);
    d
}

/// As [`dict_of`], wrapped as a [`Value`].
pub fn dict_with(f: impl FnOnce(&mut Dictionary)) -> Value {
    Value::Dictionary(dict_of(f))
}

pub trait DictExt {
    fn str(&self, key: &str) -> Option<&str>;
    fn int(&self, key: &str) -> Option<i64>;
    fn boolean(&self, key: &str) -> Option<bool>;
    fn data(&self, key: &str) -> Option<&[u8]>;
    fn dict(&self, key: &str) -> Option<&Dictionary>;
    fn array(&self, key: &str) -> Option<&[Value]>;
    /// Seconds since the unix epoch, for date keys.
    fn timestamp(&self, key: &str) -> Option<i64>;
}

impl DictExt for Dictionary {
    fn str(&self, key: &str) -> Option<&str> {
        self.get(key).and_then(|v| v.as_string())
    }

    fn int(&self, key: &str) -> Option<i64> {
        self.get(key).and_then(|v| v.as_signed_integer())
    }

    fn boolean(&self, key: &str) -> Option<bool> {
        self.get(key).and_then(|v| v.as_boolean())
    }

    fn data(&self, key: &str) -> Option<&[u8]> {
        self.get(key).and_then(|v| v.as_data())
    }

    fn dict(&self, key: &str) -> Option<&Dictionary> {
        self.get(key).and_then(|v| v.as_dictionary())
    }

    fn array(&self, key: &str) -> Option<&[Value]> {
        self.get(key).and_then(|v| v.as_array().map(Vec::as_slice))
    }

    fn timestamp(&self, key: &str) -> Option<i64> {
        self.get(key)
            .and_then(|v| v.as_date())
            .and_then(|d| chrono::DateTime::parse_from_rfc3339(&d.to_xml_format()).ok())
            .map(|d| d.timestamp())
    }
}

/// Convert serde_json to plist. Grand Slam request bodies are assembled as JSON.
pub fn from_json(value: &serde_json::Value) -> Value {
    use serde_json::Value as J;
    match value {
        J::Null => Value::Boolean(false),
        J::Bool(b) => Value::Boolean(*b),
        J::Number(n) => {
            if let Some(i) = n.as_i64() {
                Value::from(i)
            } else if let Some(u) = n.as_u64() {
                Value::from(u as i64)
            } else {
                Value::from(n.as_f64().unwrap_or_default())
            }
        }
        J::String(s) => Value::from(s.as_str()),
        J::Array(items) => Value::Array(items.iter().map(from_json).collect()),
        J::Object(map) => {
            let mut d = Dictionary::new();
            for (k, v) in map {
                d.insert(k.clone(), from_json(v));
            }
            Value::Dictionary(d)
        }
    }
}

/// Convert plist to serde_json, for debug logging and CLI `--json` output.
pub fn to_json(value: &Value) -> serde_json::Value {
    use plist::Value as P;
    match value {
        P::Boolean(b) => serde_json::Value::Bool(*b),
        P::Integer(i) => serde_json::json!(i),
        P::Real(r) => serde_json::json!(r),
        P::String(s) => serde_json::Value::String(s.clone()),
        P::Data(d) => serde_json::Value::String(hex::encode(d)),
        P::Date(d) => serde_json::json!(d.to_xml_format()),
        P::Array(items) => serde_json::Value::Array(items.iter().map(to_json).collect()),
        P::Dictionary(map) => {
            let mut m = serde_json::Map::new();
            for (k, v) in map {
                m.insert(k.clone(), to_json(v));
            }
            serde_json::Value::Object(m)
        }
        P::Uid(u) => serde_json::json!(u.get()),
        // `plist::Value` is `#[non_exhaustive]`.
        _ => serde_json::Value::Null,
    }
}

/// Single-line rendering of a plist, for tracing.
pub fn summarize(value: &Value) -> String {
    serde_json::to_string(&to_json(value)).unwrap_or_else(|_| "<plist>".to_string())
}

pub fn expect_dict(value: Value) -> Result<Dictionary> {
    match value {
        Value::Dictionary(d) => Ok(d),
        other => Err(Error::msg(format!(
            "expected a dictionary, got {}",
            summarize(&other)
        ))),
    }
}
