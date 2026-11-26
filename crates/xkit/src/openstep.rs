//! The OpenStep property-list encoding — the plain-text format pbxproj files
//! are written in.
//!
//! The `plist` crate reads XML, binary and (its own flavour of) plain text,
//! but not this encoding: quoted *and* bare strings, `()` lists, `//` and
//! `/* */` comments, object-id comments. Xcode writes pbxproj files,
//! workspace data and xcdata in it, so reading a project starts here.
//!
//! The syntax accepted is Xcode's own writer's output plus what its parser
//! tolerates: `key = value;` pairs in `{}`, comma-separated values in `()`,
//! `<hex bytes>` data, integers and reals as bare tokens, trailing commas,
//! escapes (`\n`, `\"`, `\\`, `\Uxxxx`) in quoted strings, and comments
//! anywhere whitespace is allowed. `YES`/`NO`/`true`/`false` stay strings;
//! the format has no booleans.

use plist::{Dictionary, Value};

use crate::{Error, Result};

/// Parse an OpenStep plist, e.g. the contents of a `project.pbxproj`.
pub fn parse(text: &str) -> Result<Value> {
    parse_with(text, true)
}

/// Parse a project file: as [`parse`], but a bare token with a dot stays the
/// text it is. Xcode reads every bare token as a string, and a setting like
/// `IPHONEOS_DEPLOYMENT_TARGET = 5.0` or `MACOSX_DEPLOYMENT_TARGET = 10.10`
/// is a version: as a real it would print as `5` and `10.1`.
pub fn parse_project(text: &str) -> Result<Value> {
    parse_with(text, false)
}

fn parse_with(text: &str, reals: bool) -> Result<Value> {
    let mut parser = Parser {
        text: text.as_bytes(),
        pos: 0,
        reals,
    };
    parser.skip_trivia();
    let value = parser.value()?;
    parser.skip_trivia();
    if parser.pos < parser.text.len() {
        return Err(parser.error("trailing content after the top-level value"));
    }
    Ok(value)
}

struct Parser<'a> {
    text: &'a [u8],
    pos: usize,
    /// Whether a bare token with a dot reads as a real.
    reals: bool,
}

/// Bytes that end a bare (unquoted) string.
const DELIMITERS: &[u8] = b"{}();,=\"";

fn is_space(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c)
}

impl Parser<'_> {
    fn peek(&self) -> Option<u8> {
        self.text.get(self.pos).copied()
    }

    fn starts_with(&self, prefix: &[u8]) -> bool {
        self.text.len() >= self.pos + prefix.len()
            && &self.text[self.pos..self.pos + prefix.len()] == prefix
    }

    fn error(&self, msg: &str) -> Error {
        let line = self.text[..self.pos.min(self.text.len())]
            .iter()
            .filter(|b| **b == b'\n')
            .count()
            + 1;
        Error::msg(format!("openstep plist line {line}: {msg}"))
    }

    /// Whitespace and both comment styles.
    fn skip_trivia(&mut self) {
        loop {
            while self.peek().is_some_and(is_space) {
                self.pos += 1;
            }
            if self.starts_with(b"//") {
                while self.pos < self.text.len() {
                    self.pos += 1;
                    if self.text[self.pos - 1] == b'\n' {
                        break;
                    }
                }
            } else if self.starts_with(b"/*") {
                self.pos += 2;
                while !self.starts_with(b"*/") && self.pos < self.text.len() {
                    self.pos += 1;
                }
                self.pos = (self.pos + 2).min(self.text.len());
            } else {
                return;
            }
        }
    }

    /// Consume `c`, failing with `what` when it is not there.
    fn expect(&mut self, c: u8, what: &str) -> Result<()> {
        if self.peek() == Some(c) {
            self.pos += 1;
            Ok(())
        } else {
            Err(self.error(what))
        }
    }

    fn value(&mut self) -> Result<Value> {
        match self.peek() {
            Some(b'(') => self.array(),
            Some(b'{') => self.dictionary(),
            Some(b'<') => self.data(),
            Some(b'"') => Ok(Value::from(self.quoted_string()?)),
            Some(b) if !DELIMITERS.contains(&b) && !is_space(b) => {
                let token = self.bare_string()?;
                let coerced = match self.reals || !token.contains('.') {
                    true => number(&token),
                    false => None,
                };
                Ok(coerced.unwrap_or(Value::from(token)))
            }
            _ => Err(self.error("expected a value")),
        }
    }

    fn array(&mut self) -> Result<Value> {
        self.expect(b'(', "expected '('")?;
        let mut items = Vec::new();
        loop {
            self.skip_trivia();
            if self.peek() == Some(b')') {
                self.pos += 1;
                return Ok(Value::Array(items));
            }
            items.push(self.value()?);
            self.skip_trivia();
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b')') => {
                    self.pos += 1;
                    return Ok(Value::Array(items));
                }
                _ => return Err(self.error("expected ',' or ')' in a list")),
            }
        }
    }

    fn dictionary(&mut self) -> Result<Value> {
        self.expect(b'{', "expected '{'")?;
        let mut dict = Dictionary::new();
        loop {
            self.skip_trivia();
            if self.peek() == Some(b'}') {
                self.pos += 1;
                return Ok(Value::Dictionary(dict));
            }
            let key = self.string()?;
            self.skip_trivia();
            self.expect(b'=', "expected '=' after a key")?;
            self.skip_trivia();
            let value = self.value()?;
            dict.insert(key, value);
            self.skip_trivia();
            // Xcode always writes ';'; the trailing one before '}' is optional.
            if self.peek() == Some(b';') {
                self.pos += 1;
            }
        }
    }

    /// A quoted or bare string.
    fn string(&mut self) -> Result<String> {
        if self.peek() == Some(b'"') {
            self.quoted_string()
        } else {
            self.bare_string()
        }
    }

    fn quoted_string(&mut self) -> Result<String> {
        self.expect(b'"', "expected '\"'")?;
        let mut out = String::new();
        loop {
            let Some(b) = self.peek() else {
                return Err(self.error("unterminated string"));
            };
            self.pos += 1;
            match b {
                b'"' => return Ok(out),
                b'\\' => out.push_str(&self.escape()?),
                _ => {
                    // Copy the whole UTF-8 sequence the byte starts.
                    let start = self.pos - 1;
                    let len = utf8_len(b);
                    self.pos = start + len;
                    let bytes = self
                        .text
                        .get(start..self.pos)
                        .ok_or_else(|| self.error("unterminated string"))?;
                    out.push_str(
                        std::str::from_utf8(bytes)
                            .map_err(|e| self.error(&format!("bad UTF-8: {e}")))?,
                    );
                }
            }
        }
    }

    /// The character after a backslash, inside a quoted string.
    fn escape(&mut self) -> Result<String> {
        let Some(b) = self.peek() else {
            return Err(self.error("unterminated escape"));
        };
        self.pos += 1;
        let plain = match b {
            b'n' => "\n",
            b'r' => "\r",
            b't' => "\t",
            b'a' => "\u{7}",
            b'b' => "\u{8}",
            b'f' => "\u{c}",
            b'v' => "\u{b}",
            b'0' => "\0",
            b'\\' => "\\",
            b'"' => "\"",
            b'\n' => "",
            b'U' => {
                // \Uxxxx, the one escape that builds a character from hex.
                let hex = self
                    .text
                    .get(self.pos..self.pos + 4)
                    .ok_or_else(|| self.error("expected four hex digits after \\U"))?;
                let code = u32::from_str_radix(
                    std::str::from_utf8(hex).map_err(|e| self.error(&e.to_string()))?,
                    16,
                )
                .map_err(|_| self.error("bad \\U escape"))?;
                self.pos += 4;
                return char::from_u32(code)
                    .map(|c| c.to_string())
                    .ok_or_else(|| self.error("\\U escape is not a character"));
            }
            // Unknown escapes stand for the byte itself, as Xcode's reader does.
            other => return Ok((other as char).to_string()),
        };
        Ok(plain.to_owned())
    }

    fn bare_string(&mut self) -> Result<String> {
        let start = self.pos;
        while let Some(b) = self.peek() {
            if DELIMITERS.contains(&b) || is_space(b) {
                break;
            }
            // A bare '/' is a path separator; '//' and '/*' start a comment.
            if b == b'/' && matches!(self.text.get(self.pos + 1), Some(b'/' | b'*')) {
                break;
            }
            self.pos += 1;
        }
        if self.pos == start {
            return Err(self.error("expected a string"));
        }
        let bytes = &self.text[start..self.pos];
        std::str::from_utf8(bytes)
            .map(str::to_owned)
            .map_err(|e| self.error(&format!("bad UTF-8: {e}")))
    }

    fn data(&mut self) -> Result<Value> {
        self.expect(b'<', "expected '<'")?;
        let mut bytes = Vec::new();
        let mut nibble: Option<u8> = None;
        loop {
            let Some(b) = self.peek() else {
                return Err(self.error("unterminated data"));
            };
            self.pos += 1;
            if b == b'>' {
                break;
            }
            if is_space(b) {
                continue;
            }
            let digit = b
                .to_ascii_lowercase()
                .checked_sub(b'0')
                .filter(|d| *d < 10)
                .or_else(|| {
                    b.to_ascii_lowercase()
                        .checked_sub(b'a')
                        .filter(|d| *d < 6)
                        .map(|d| d + 10)
                })
                .ok_or_else(|| self.error("non-hex byte in data"))?;
            match nibble.take() {
                Some(high) => bytes.push(high << 4 | digit),
                None => nibble = Some(digit),
            }
        }
        if nibble.is_some() {
            return Err(self.error("odd number of hex digits in data"));
        }
        Ok(Value::Data(bytes))
    }
}

fn utf8_len(first: u8) -> usize {
    match first {
        0x00..=0x7f => 1,
        0xc0..=0xdf => 2,
        0xe0..=0xef => 3,
        _ => 4,
    }
}

/// Bare tokens that are numbers come back as numbers, as Xcode's reader
/// coerces them: `objectVersion = 56`, `includeInIndex = 0`. Only an integer
/// or a real with a dot: Rust reads a 24-hex object id like
/// `504642E53053488800601248` as scientific notation, and a reader that takes
/// an id for a number drops the entry it names — a source file lost from a
/// build phase. All 24-hex object ids must stay strings, including all-digit
/// ids with leading zeroes that would otherwise parse as small integers.
/// The format's own reals carry a dot.
fn number(token: &str) -> Option<Value> {
    if token.len() == 24 && token.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    if let Ok(i) = token.parse::<i64>() {
        return Some(Value::from(i));
    }
    token
        .contains('.')
        .then(|| token.parse::<f64>().ok())
        .flatten()
        .map(Value::from)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plistx::DictExt;

    fn dict(text: &str) -> Dictionary {
        parse(text).unwrap().into_dictionary().unwrap()
    }

    #[test]
    fn quoted_and_bare_everything() {
        let d = dict(
            r#"// !$*UTF8*$!
            {
                "archiveVersion" = 1;
                classes = {};
                objectVersion = 56;
                "rootObject" = 244210E48437B6556980A702;
            }"#,
        );
        assert_eq!(d.int("archiveVersion"), Some(1));
        assert_eq!(d.int("objectVersion"), Some(56));
        assert_eq!(d.str("rootObject"), Some("244210E48437B6556980A702"));
        assert!(d.dict("classes").is_some());
    }

    #[test]
    fn comments_and_object_id_annotations() {
        let d = dict(
            r#"{
            /* a block comment */
            id = ABC /* the comment Xcode writes after ids */;
            list = (
                ONE, // trailing note
                "TWO",
            );
            }"#,
        );
        assert_eq!(d.str("id"), Some("ABC"));
        let items = d.array("list").unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].as_string(), Some("ONE"));
        assert_eq!(items[1].as_string(), Some("TWO"));
    }

    #[test]
    fn paths_survive_bare_strings() {
        // Slashes are path bytes, not comments, unless doubled.
        let d = dict(r#"{ path = System/Library/Frameworks/UIKit.framework; }"#);
        assert_eq!(
            d.str("path"),
            Some("System/Library/Frameworks/UIKit.framework")
        );
    }

    #[test]
    fn an_object_id_that_reads_as_exponent_stays_a_string() {
        // Xcode writes object ids as 24 hex chars, and Rust reads the digits
        // before an `E` as scientific notation: `504642E53053488800601248` is
        // 5.04642 × 10^53053488800601248. A reader that takes an id for a
        // number drops the entry it names — one app's BannerStore.swift
        // left its Sources phase, and the build, this way.
        let d = dict(
            r#"{
            files = (
                504642E53053488800601248 /* BannerStore.swift in Sources */,
            );
            }"#,
        );
        let items = d.array("files").unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(
            items[0].as_string(),
            Some("504642E53053488800601248"),
            "an id is a string, not a number"
        );
    }

    #[test]
    fn all_digit_object_ids_stay_strings() {
        let d = dict(
            r#"{
            rootObject = 000000000000000000000005;
            targets = (000000000000000000000004, 123456789012345678901234,);
            }"#,
        );
        assert_eq!(d.str("rootObject"), Some("000000000000000000000005"));
        let targets = d.array("targets").unwrap();
        assert_eq!(targets[0].as_string(), Some("000000000000000000000004"));
        assert_eq!(targets[1].as_string(), Some("123456789012345678901234"));
    }

    #[test]
    fn escapes_and_numbers() {
        let d = dict(
            r#"{
            quoted = "a \" b \\ c \t d";
            mask = 2147483647;
            negative = -3;
            real = 2.5;
            flag = NO;
            bytes = <0102 ff>;
            }"#,
        );
        assert_eq!(d.str("quoted"), Some("a \" b \\ c \t d"));
        assert_eq!(d.int("mask"), Some(2147483647));
        assert_eq!(d.int("negative"), Some(-3));
        assert_eq!(d.get("real").and_then(|v| v.as_real()), Some(2.5));
        let project = parse_project("{ IPHONEOS_DEPLOYMENT_TARGET = 5.0; MACOSX = 10.10; n = 7; }")
            .unwrap()
            .into_dictionary()
            .unwrap();
        assert_eq!(
            project
                .get("IPHONEOS_DEPLOYMENT_TARGET")
                .and_then(|v| v.as_string()),
            Some("5.0")
        );
        assert_eq!(
            project.get("MACOSX").and_then(|v| v.as_string()),
            Some("10.10")
        );
        assert_eq!(
            project.get("n").and_then(|v| v.as_signed_integer()),
            Some(7)
        );
        // The format has no booleans: YES/NO are strings.
        assert_eq!(d.str("flag"), Some("NO"));
        assert_eq!(d.data("bytes"), Some(&[1u8, 2, 0xff][..]));
    }

    #[test]
    fn nesting_and_trailing_commas() {
        let d = dict("{ objects = { A = { isa = X; children = (1, 2,); }; }; }");
        let objects = d.dict("objects").unwrap();
        let a = objects.dict("A").unwrap();
        assert_eq!(a.str("isa"), Some("X"));
        assert_eq!(a.array("children").unwrap().len(), 2);
    }

    #[test]
    fn errors_point_at_lines() {
        let err = parse("{\n\tkey = value\n}\ntrailing")
            .unwrap_err()
            .to_string();
        assert!(err.contains("line 4"), "{err}");
        let err = parse("{ key = \"unterminated; }").unwrap_err().to_string();
        assert!(err.contains("unterminated string"), "{err}");
    }
}
