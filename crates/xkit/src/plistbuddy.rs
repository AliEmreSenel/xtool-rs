//! PlistBuddy, the plist editor a project's script phase runs: `Print`,
//! `Set`, `Add`, `Delete` and `Clear` over a `:Key:Path`, on the file the
//! command names. The increment-build-number phase every third project ships
//! is one: it reads `CFBundleVersion` from the bundle's Info.plist, adds one,
//! and writes it back. macOS carries the tool at `/usr/libexec`; this host
//! carries no such file, and a build whose script phase cannot run is a build
//! that stops, so the commands are run here.

use std::path::Path;

use plist::{Dictionary, Integer, Value};

use crate::{Error, Result};

const USAGE: &str = "Usage: PlistBuddy [-x] [-m] [-c cmd] ... plistfile";

/// Which encoding a plist file carries, so the edit is written back as the
/// file was found: an Info.plist read as XML is written as XML, a binary
/// plist stays binary.
#[derive(Clone, Copy, PartialEq)]
enum Encoding {
    Xml,
    Binary,
    /// Plain-text OpenStep, which no writer here produces; the edit writes XML.
    Text,
}

fn encoding_of(data: &[u8]) -> Encoding {
    if data.starts_with(b"bplist00") {
        Encoding::Binary
    } else if data.starts_with(b"<") {
        Encoding::Xml
    } else {
        Encoding::Text
    }
}

/// Run PlistBuddy's command line, answering with the text it prints.
pub fn run(args: &[String]) -> Result<String> {
    let mut commands: Vec<&String> = Vec::new();
    let mut file: Option<&str> = None;
    let mut create = false;
    let mut index = 0;
    while index < args.len() {
        let arg = &args[index];
        index += 1;
        match arg.as_str() {
            "-c" => {
                let command = args
                    .get(index)
                    .ok_or_else(|| Error::msg("PlistBuddy: -c names no command"))?;
                commands.push(command);
                index += 1;
            }
            // `-x` asks for XML in the output, which is what a container
            // prints as; `-m` creates the file when it is absent. The rest are
            // the tool's input-format options, which the decoder's own
            // sniffing of the file's bytes answers.
            "-x" | "-m" | "-S" | "-E" | "-D" => create = create || arg == "-m",
            other => {
                if let Some(flag) = other.strip_prefix('-').filter(|flag| !flag.is_empty()) {
                    return Err(Error::msg(format!("PlistBuddy: {flag}\n{USAGE}")));
                }
                file = Some(arg);
            }
        }
    }
    let name = file.ok_or_else(|| Error::msg(format!("PlistBuddy: no file\n{USAGE}")))?;
    let path = Path::new(name);
    let (mut value, encoding) = match std::fs::read(path) {
        Ok(data) => {
            let encoding = encoding_of(&data);
            let value = match encoding {
                Encoding::Text => crate::openstep::parse(&String::from_utf8_lossy(&data))?,
                _ => crate::plistx::decode(&data)?,
            };
            (value, encoding)
        }
        Err(_e) if create => (Value::Dictionary(Dictionary::new()), Encoding::Xml),
        Err(e) => return Err(Error::msg(format!("PlistBuddy: cannot read {name}: {e}"))),
    };

    let mut out = String::new();
    let mut edited = false;
    for command in commands {
        // A command is a tool's own argv: words split on whitespace, a quoted
        // word for the value that carries a space.
        let words = crate::pbxproj::shell_words(command);
        let Some(name) = words.first() else { continue };
        let tail = &words[1..];
        // Commands answer in any case: Signal's build script says `add`.
        match name.to_ascii_lowercase().as_str() {
            "print" => {
                let value = entry(&mut value, token_path(tail))?;
                out.push_str(&print(value));
                out.push('\n');
            }
            "list" => {
                let value = entry(&mut value, token_path(tail))?;
                out.push_str(&crate::plistx::summarize(value));
                out.push('\n');
            }
            "set" => {
                let (path, text) = pair(tail, name)?;
                set(entry(&mut value, tokens(path))?, text)?;
                edited = true;
            }
            "add" => {
                add(
                    &mut value,
                    &token_path(tail),
                    tail.first().map_or(&[][..], |_| &tail[1..]),
                )?;
                edited = true;
            }
            "delete" => {
                remove(&mut value, token_path(tail))?;
                edited = true;
            }
            "clear" => clear(entry(&mut value, token_path(tail))?),
            // The file is written when the commands are done; an explicit
            // save, and the quit that ends an interactive session, are here.
            "save" | "save_all" | "quit" | "exit" => {}
            other => return Err(Error::msg(format!("PlistBuddy: {other}\n{USAGE}"))),
        }
    }
    if edited {
        let data = match encoding {
            Encoding::Binary => crate::plistx::encode_binary(&value)?,
            // Saved the way macOS's PlistBuddy saves: CoreFoundation's XML.
            Encoding::Xml | Encoding::Text => crate::plistx::encode_xml_cf(&value),
        };
        std::fs::write(path, data)
            .map_err(|e| Error::msg(format!("PlistBuddy: cannot write {name}: {e}")))?;
    }
    Ok(out)
}

fn pair<'a>(words: &'a [String], command: &str) -> Result<(&'a str, &'a str)> {
    match (words.first(), words.get(1)) {
        (Some(path), Some(value)) => Ok((path, value)),
        _ => Err(Error::msg(format!(
            "PlistBuddy: {command} needs a path and a value\n{USAGE}"
        ))),
    }
}

/// The path of a command that takes one, which may be absent: `Print` with
/// no path names the whole file.
fn token_path(words: &[String]) -> Vec<String> {
    tokens(words.first().map(String::as_str).unwrap_or_default())
}

/// A command's path as the key sequence PlistBuddy spells it: `:A:B:0`, a
/// colon inside a key escaped as `\:`. The leading colon names the root, so
/// `CFBundleVersion` and `:CFBundleVersion` answer the same entry.
fn tokens(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut word = String::new();
    let mut escaped = false;
    for c in text.chars() {
        if escaped {
            word.push(c);
            escaped = false;
        } else if c == '\\' {
            escaped = true;
        } else if c == ':' {
            if !word.is_empty() || !out.is_empty() {
                out.push(std::mem::take(&mut word));
            }
        } else {
            word.push(c);
        }
    }
    if !word.is_empty() {
        out.push(word);
    }
    out
}

fn find<'v>(value: &'v mut Value, tokens: &[String]) -> Option<&'v mut Value> {
    let mut slot = value;
    for token in tokens {
        slot = match slot {
            Value::Dictionary(dict) => dict.get_mut(token)?,
            Value::Array(items) => items.get_mut(token.parse::<usize>().ok()?)?,
            _ => return None,
        };
    }
    Some(slot)
}

fn entry(value: &mut Value, tokens: Vec<String>) -> Result<&mut Value> {
    let path = tokens.join(":");
    find(value, &tokens)
        .ok_or_else(|| Error::msg(format!("PlistBuddy: Entry, \"{path}\", Does Not Exist")))
}

/// One value as PlistBuddy prints it: a string on its own, a boolean by the
/// capitalised word macOS prints, a container in the plist's own spelling.
fn print(value: &Value) -> String {
    match value {
        Value::String(text) => text.to_owned(),
        Value::Integer(number) => number.to_string(),
        Value::Real(number) => number.to_string(),
        Value::Boolean(flag) => if *flag { "True" } else { "False" }.to_owned(),
        Value::Date(date) => date.to_xml_format(),
        container => crate::plistx::summarize(container),
    }
}

/// `Set` writes the text as the type the entry already carries, the way
/// PlistBuddy keeps an integer build number an integer when the script's
/// `Set :CFBundleVersion 12` arrives.
fn set(slot: &mut Value, text: &str) -> Result<()> {
    match slot {
        Value::String(current) => *current = text.to_owned(),
        Value::Integer(current) => {
            *current = Integer::from(text.parse::<i64>().map_err(|_| untyped(text, "integer"))?);
        }
        Value::Real(current) => *current = text.parse().map_err(|_| untyped(text, "real"))?,
        Value::Boolean(current) => *current = boolean(text)?,
        Value::Date(current) => {
            *current = plist::Date::from_xml_format(text).map_err(|_| untyped(text, "date"))?
        }
        Value::Data(current) => *current = text.as_bytes().to_vec(),
        _ => {
            return Err(Error::msg(
                "PlistBuddy: Set writes a value, not a container",
            ))
        }
    }
    Ok(())
}

fn untyped(text: &str, kind: &str) -> Error {
    Error::msg(format!("PlistBuddy: `{text}` is not a valid {kind} value"))
}

fn boolean(text: &str) -> Result<bool> {
    match text.to_ascii_lowercase().as_str() {
        "true" | "yes" | "y" | "1" => Ok(true),
        "false" | "no" | "n" | "0" => Ok(false),
        _ => Err(untyped(text, "bool")),
    }
}

/// `Add` writes the entry a path names: a dictionary takes the key, an array
/// the index, which is at most its length - the entry an array appends.
fn add(value: &mut Value, tokens: &[String], rest: &[String]) -> Result<()> {
    let path = tokens.join(":");
    // The entry's name is the path's last token; its parent is all the rest.
    let (key, head) = tokens
        .split_last()
        .ok_or_else(|| Error::msg(format!("PlistBuddy: Add needs a path\n{USAGE}")))?;
    let parent = find(value, head).ok_or_else(|| {
        Error::msg(format!(
            "PlistBuddy: Add, \"{path}\", Cannot Be Added to a Non-existent/invalid Parent"
        ))
    })?;
    let entry = new_entry(rest)?;
    match parent {
        Value::Dictionary(dict) => {
            dict.insert(key.clone(), entry);
        }
        Value::Array(items) => {
            let index: usize = key
                .parse()
                .map_err(|_| Error::msg(format!("PlistBuddy: Add, \"{path}\": not an index")))?;
            if index > items.len() {
                return Err(Error::msg(format!(
                    "PlistBuddy: Add, \"{path}\": beyond the array's end"
                )));
            }
            items.insert(index, entry);
        }
        _ => {
            return Err(Error::msg(format!(
                "PlistBuddy: Add, \"{path}\", Cannot Be Added to a Non-existent/invalid Parent"
            )))
        }
    }
    Ok(())
}

/// The entry `Add` writes: `string value`, `integer 5`, `bool true`, `array`,
/// `dict`; a bare `Add :Key` is the empty dictionary PlistBuddy writes.
fn new_entry(rest: &[String]) -> Result<Value> {
    let Some(kind) = rest.first() else {
        return Ok(Value::Dictionary(Dictionary::new()));
    };
    // A container needs no value; the leaves take the next word as theirs.
    let container = match kind.as_str() {
        "array" => Some(Value::from(Vec::<Value>::new())),
        "dict" | "dictionary" => Some(Value::Dictionary(Dictionary::new())),
        _ => None,
    };
    if let Some(entry) = container {
        return Ok(entry);
    }
    let text = rest
        .get(1)
        .map(String::as_str)
        .ok_or_else(|| Error::msg(format!("PlistBuddy: Add, a {kind}, needs a value\n{USAGE}")))?;
    Ok(match kind.as_str() {
        "string" => Value::from(text),
        "integer" => Value::from(text.parse::<i64>().map_err(|_| untyped(text, "integer"))?),
        "real" => Value::from(text.parse::<f64>().map_err(|_| untyped(text, "real"))?),
        "bool" | "boolean" => Value::from(boolean(text)?),
        "date" => {
            Value::from(plist::Date::from_xml_format(text).map_err(|_| untyped(text, "date"))?)
        }
        "data" => Value::Data(text.as_bytes().to_vec()),
        other => {
            return Err(Error::msg(format!(
                "PlistBuddy: Add, `{other}`, is no type\n{USAGE}"
            )))
        }
    })
}

fn remove(value: &mut Value, tokens: Vec<String>) -> Result<()> {
    let path = tokens.join(":");
    let missing = || Error::msg(format!("PlistBuddy: Delete, \"{path}\", Does Not Exist"));
    let (key, head) = tokens
        .split_last()
        .ok_or_else(|| Error::msg(format!("PlistBuddy: Delete needs a path\n{USAGE}")))?;
    match find(value, head).ok_or_else(missing)? {
        Value::Dictionary(dict) => {
            dict.remove(key).ok_or_else(missing)?;
        }
        Value::Array(items) => {
            let index: usize = key
                .parse()
                .map_err(|_| Error::msg(format!("PlistBuddy: Delete, \"{path}\": not an index")))?;
            if index >= items.len() {
                return Err(missing());
            }
            items.remove(index);
        }
        _ => return Err(missing()),
    }
    Ok(())
}

fn clear(slot: &mut Value) {
    let cleared = match &*slot {
        Value::String(_) => Value::from(""),
        Value::Integer(_) => Value::from(0),
        Value::Real(_) => Value::from(0.0),
        Value::Boolean(_) => Value::from(false),
        Value::Data(_) => Value::Data(Vec::new()),
        Value::Array(_) => Value::from(Vec::<Value>::new()),
        Value::Dictionary(_) => Value::Dictionary(Dictionary::new()),
        other => other.clone(),
    };
    *slot = cleared;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plistx::DictExt;

    fn args(commands: &[&str], file: &Path) -> Vec<String> {
        let mut args = Vec::new();
        for command in commands {
            args.push("-c".to_owned());
            args.push((*command).to_owned());
        }
        args.push(file.to_string_lossy().into_owned());
        args
    }

    /// Signal's build script deletes and re-adds a dictionary, in lower
    /// case, in a file a Mac saved: macOS's PlistBuddy leaves the file as
    /// it was, byte for byte, and so does this one.
    #[test]
    fn a_mac_saved_file_reads_back_to_its_own_bytes() {
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join("Info.plist");
        let saved = "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
                     <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
                     <plist version=\"1.0\">\n\
                     <dict>\n\
                     \t<key>BuildDetails</key>\n\
                     \t<dict/>\n\
                     \t<key>CFBundleName</key>\n\
                     \t<string>It's &amp; &lt;it&gt;</string>\n\
                     \t<key>Modes</key>\n\
                     \t<array>\n\
                     \t\t<string>audio</string>\n\
                     \t</array>\n\
                     \t<key>Scale</key>\n\
                     \t<real>1.5</real>\n\
                     \t<key>Zoom</key>\n\
                     \t<true/>\n\
                     </dict>\n\
                     </plist>\n";
        std::fs::write(&file, saved).unwrap();
        run(&args(&["Delete BuildDetails"], &file)).unwrap();
        run(&args(&["add BuildDetails dict"], &file)).unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), saved);
    }

    /// The phase a project's script runs: read the version, add one, and
    /// write the file back as the XML plist it was.
    #[test]
    fn a_script_phase_reads_and_bumps_the_build_number() {
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join("Info.plist");
        std::fs::write(
            &file,
            concat!(
                "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n",
                "<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" ",
                "\"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n",
                "<plist version=\"1.0\"><dict>",
                "<key>CFBundleVersion</key><string>7</string>",
                "<key>CFBundleIdentifier</key><string>dev.xtool.app</string>",
                "</dict></plist>\n"
            ),
        )
        .unwrap();

        // The path answers with and without its leading colon.
        assert_eq!(
            run(&args(&["Print CFBundleVersion"], &file)).unwrap(),
            "7\n"
        );
        assert_eq!(
            run(&args(&["Print :CFBundleIdentifier"], &file)).unwrap(),
            "dev.xtool.app\n"
        );
        // A missing entry is the tool's own failure, not an empty answer.
        assert!(run(&args(&["Print :Nope"], &file)).is_err());

        // The bump: a string stays a string, and the file keeps its keys.
        run(&args(&["Set :CFBundleVersion 8"], &file)).unwrap();
        let value = crate::plistx::decode(&std::fs::read(&file).unwrap()).unwrap();
        let dict = value.as_dictionary().unwrap();
        assert_eq!(dict.str("CFBundleVersion"), Some("8"));
        assert_eq!(dict.str("CFBundleIdentifier"), Some("dev.xtool.app"));

        // Add writes the type it names, and Delete takes the entry away.
        run(&args(
            &["Add :NewKey string hello", "Add :Nested dict"],
            &file,
        ))
        .unwrap();
        run(&args(&["Add :Nested:Deep integer 42"], &file)).unwrap();
        let value = crate::plistx::decode(&std::fs::read(&file).unwrap()).unwrap();
        let dict = value.as_dictionary().unwrap();
        assert_eq!(dict.str("NewKey"), Some("hello"));
        assert_eq!(dict.dict("Nested").and_then(|d| d.int("Deep")), Some(42));
        run(&args(&["Delete :NewKey"], &file)).unwrap();
        let value = crate::plistx::decode(&std::fs::read(&file).unwrap()).unwrap();
        assert!(!value.as_dictionary().unwrap().contains_key("NewKey"));
    }

    /// A binary plist is edited and written back as a binary plist: the tool
    /// keeps the encoding of the file it was given.
    #[test]
    fn a_binary_plist_is_written_as_one() {
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join("Binary.plist");
        let value = crate::plistx::dict_with(|d| {
            d.insert("Count".into(), Value::from(3));
        });
        std::fs::write(&file, crate::plistx::encode_binary(&value).unwrap()).unwrap();
        run(&args(&["Set :Count 9"], &file)).unwrap();
        let data = std::fs::read(&file).unwrap();
        assert!(data.starts_with(b"bplist00"), "the encoding is kept");
        let value = crate::plistx::decode(&data).unwrap();
        assert_eq!(value.as_dictionary().unwrap().int("Count"), Some(9));
    }

    #[test]
    fn a_path_is_split_on_its_colons() {
        assert_eq!(tokens(":A:B:0"), ["A", "B", "0"]);
        assert_eq!(tokens("A:B"), ["A", "B"]);
        assert_eq!(tokens(""), Vec::<String>::new());
        assert_eq!(tokens(r":A\:B:C"), ["A:B", "C"]);
    }
}
