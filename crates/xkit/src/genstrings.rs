//! genstrings, the strings-file generator a project's script phase runs.
//!
//! A repo keeps its localized strings in `.strings` files, refreshed from
//! the sources by macOS's `genstrings`. The scan is plain work on the
//! sources: every `NSLocalizedString` call names a key, a table, a default
//! value and a comment, and the file's bytes answer the rest. This is that
//! scan, and the OpenStep writer for its output.
//!
//! The usage a script phase spells: `genstrings [-a] [-table Name]
//! [-o OutputDirectory] [-swift] Sources.m ...`. Without `-a` the scan
//! joins the file the repo keeps, and a key it already carries keeps its
//! shipped value; `-a` writes the scan's answer alone.

use std::path::{Path, PathBuf};

use crate::{Error, Result};

/// Run one genstrings invocation: `xtool __genstrings ...`.
pub fn run(args: &[String]) -> Result<()> {
    let mut out: Option<PathBuf> = None;
    let mut table: Option<String> = None;
    let mut all = false;
    let mut inputs: Vec<PathBuf> = Vec::new();
    let mut words = args.iter();
    while let Some(word) = words.next() {
        match word.as_str() {
            "-o" => {
                let dir = words.next().ok_or(missing("-o"))?;
                out = Some(PathBuf::from(dir));
            }
            "-table" => table = Some(words.next().ok_or(missing("-table"))?.clone()),
            "-a" => all = true,
            // The base language, the device region and the comment file
            // shape the macOS tool's output; none of them answers a key.
            "-base" | "-devregion" | "-comments" => {
                words.next();
            }
            "-w" | "-wsql" | "-swift" => {}
            other if other.starts_with('-') => {}
            file => inputs.push(PathBuf::from(file)),
        }
    }
    if inputs.is_empty() {
        return Err(Error::msg("genstrings names no sources"));
    }
    let out = out.unwrap_or_else(|| inputs[0].parent().unwrap_or(Path::new(".")).to_path_buf());
    std::fs::create_dir_all(&out)?;
    // The scan's tables, in the order they first appear: each key once,
    // with the value and comment the source gave it.
    let mut found: Vec<(String, Vec<Entry>)> = Vec::new();
    for input in &inputs {
        let Ok(text) = std::fs::read_to_string(input) else {
            continue;
        };
        // Apple's scanner reads a C-family source's comments as code: a
        // call left in a commented-out line - one of VLC's Google Drive
        // alerts - still names its key in the table.
        let swift = input.extension().is_some_and(|ext| ext == "swift");
        for call in scan(&text, swift) {
            if call.key.is_empty() {
                continue;
            }
            let (_, entries) = match found.iter_mut().find(|(name, _)| *name == call.table) {
                Some(entry) => entry,
                None => {
                    found.push((call.table.clone(), Vec::new()));
                    found.last_mut().unwrap()
                }
            };
            match entries.iter_mut().find(|(key, _, _)| *key == call.key) {
                // A key used again keeps the comment one of its uses gave:
                // VLC names one key with an empty comment and again with
                // the note its translators read.
                Some((_, _, comment)) => {
                    if comment.as_deref().is_none_or(str::is_empty) {
                        *comment = call.comment;
                    }
                }
                None => entries.push((call.key, call.value, call.comment)),
            }
        }
    }
    // `-table Name` says where every key lands: one file, the name it gives.
    if let Some(name) = table {
        let mut keys: Vec<Entry> = Vec::new();
        for (_, entries) in found.drain(..) {
            for entry in entries {
                if !keys.iter().any(|(key, _, _)| *key == entry.0) {
                    keys.push(entry);
                }
            }
        }
        found.push((name, keys));
    }
    for (table, entries) in found {
        let file = out.join(format!("{table}.strings"));
        write_strings(&file, &entries, all)?;
    }
    Ok(())
}

fn missing(flag: &str) -> Error {
    Error::msg(format!("genstrings: `{flag}` names no value"))
}

/// One localized-string call a source makes.
struct Call {
    table: String,
    key: String,
    value: String,
    comment: Option<String>,
}

/// One key of a table, as the writer spells it: the key, the value to
/// ship under it, and the comment its source gave it.
type Entry = (String, String, Option<String>);

/// The scan: every localized-string call of a source, in file order.
///
/// The names are the family macOS spells: `NSLocalizedString` and its
/// table, bundle and default-value cousins, the `localizedStringForKey:`
/// message send, and Swift's `LocalizedStringResource`. An argument is a
/// string literal, a literal behind a Swift label, or an expression to
/// skip - a bundle, a nil, anything the scan has no use for. A literal
/// arrives quoted-stripped and escape-resolved.
fn scan(text: &str, skip_comments: bool) -> Vec<Call> {
    let bytes = text.as_bytes();
    let mut calls = Vec::new();
    let mut at = 0;
    while at < bytes.len() {
        if bytes[at] == b'"' || (bytes[at] == b'@' && bytes.get(at + 1) == Some(&b'"')) {
            let mut cursor = at;
            read_string(bytes, &mut cursor);
            at = cursor.max(at + 1);
            continue;
        }
        // A comment is not code, but Apple's scanner reads the calls in a
        // C-family source's comments all the same: its text is scanned on
        // its own, so a stray quote in it cannot swallow the code after.
        if bytes[at] == b'/' && bytes.get(at + 1) == Some(&b'/') {
            at += 2;
            let start = at;
            while at < bytes.len() && bytes[at] != b'\n' {
                at += 1;
            }
            if !skip_comments {
                calls.extend(scan(&text[start..at], false));
            }
            continue;
        }
        if bytes[at] == b'/' && bytes.get(at + 1) == Some(&b'*') {
            at += 2;
            let start = at;
            while at + 1 < bytes.len() && !(bytes[at] == b'*' && bytes.get(at + 1) == Some(&b'/')) {
                at += 1;
            }
            if !skip_comments {
                calls.extend(scan(&text[start..at.min(bytes.len())], false));
            }
            at = (at + 2).min(bytes.len());
            continue;
        }
        // The call names, longest first so the prefixes lose.
        let (name, shape) = NAMES
            .iter()
            .find(|(name, _)| {
                bytes[at..].starts_with(name.as_bytes())
                    && !at.checked_sub(1).is_some_and(|p| ident_byte(bytes[p]))
            })
            .map(|(name, shape)| (*name, *shape))
            .unwrap_or((NAME_NONE, 0));
        if name == NAME_NONE {
            at += 1;
            continue;
        }
        let mut cursor = at + name.len();
        if shape == SHAPE_SEND {
            // The message send: `localizedStringForKey:@"k" value:@"v"
            // table:@"t"`, the table's `nil` answering the default.
            skip_ws(bytes, &mut cursor);
            if bytes.get(cursor) != Some(&b':') {
                at += 1;
                continue;
            }
            cursor += 1;
            skip_ws(bytes, &mut cursor);
            let Some(key) = read_string(bytes, &mut cursor) else {
                at += 1;
                continue;
            };
            let (mut value, mut table) = (key.clone(), String::new());
            for label in ["value", "table"] {
                skip_ws(bytes, &mut cursor);
                if !bytes[cursor..].starts_with(label.as_bytes()) {
                    continue;
                }
                cursor += label.len();
                skip_ws(bytes, &mut cursor);
                if bytes.get(cursor) != Some(&b':') {
                    continue;
                }
                cursor += 1;
                skip_ws(bytes, &mut cursor);
                let word = read_string(bytes, &mut cursor);
                match (label, word) {
                    ("value", Some(word)) if !word.is_empty() => value = word,
                    ("table", Some(word)) if !word.is_empty() => table = word,
                    _ => {}
                }
            }
            calls.push(Call {
                table: default_table(table),
                key,
                value,
                comment: None,
            });
            at = cursor;
            continue;
        }
        skip_ws(bytes, &mut cursor);
        if bytes.get(cursor) != Some(&b'(') {
            at += 1;
            continue;
        }
        cursor += 1;
        // The call's arguments: a string literal, a literal behind a
        // Swift label, or an expression - a bundle, a nil, anything the
        // scan has no use for.
        let mut args: Vec<(String, Option<String>)> = Vec::new();
        loop {
            skip_ws(bytes, &mut cursor);
            match bytes.get(cursor) {
                None => break,
                Some(b')') => {
                    cursor += 1;
                    break;
                }
                Some(b',') => {
                    cursor += 1;
                    continue;
                }
                _ => {}
            }
            // A Swift label: the word, its colon, then the argument.
            let mut label = String::new();
            let mut probe = cursor;
            while probe < bytes.len() && ident_byte(bytes[probe]) {
                probe += 1;
            }
            if probe > cursor
                && bytes.get(probe) == Some(&b':')
                && bytes.get(probe + 1) != Some(&b':')
            {
                label = text[cursor..probe].to_owned();
                cursor = probe + 1;
                skip_ws(bytes, &mut cursor);
            }
            if let Some(value) = read_string(bytes, &mut cursor) {
                args.push((label, Some(value)));
                continue;
            }
            // An expression to the next comma at this depth: a bundle, a
            // nil, a computed thing. It answers no key, so the scan reads
            // it and lets it go.
            let mut depth = 0usize;
            while let Some(byte) = bytes.get(cursor) {
                match byte {
                    b'(' | b'[' => depth += 1,
                    b')' | b']' if depth == 0 => break,
                    b')' | b']' => depth -= 1,
                    b',' if depth == 0 => break,
                    _ => {}
                }
                cursor += 1;
            }
            args.push((label, None));
        }
        let call = call_of(name, &args);
        if let Some(call) = call {
            calls.push(call);
        }
        at = cursor.max(at + 1);
    }
    calls
}

const NAME_NONE: &str = "";
const SHAPE_SEND: u8 = 1;
const SHAPE_CALL: u8 = 0;

/// The call names, longest first, with the shape of each.
const NAMES: &[(&str, u8)] = &[
    ("NSLocalizedStringWithDefaultValue", SHAPE_CALL),
    ("NSLocalizedStringFromTableInBundle", SHAPE_CALL),
    ("LocalizedStringResource", SHAPE_CALL),
    ("NSLocalizedStringFromTable", SHAPE_CALL),
    ("localizedStringForKey", SHAPE_SEND),
    ("NSLocalizedString", SHAPE_CALL),
];

fn default_table(table: String) -> String {
    if table.is_empty() {
        "Localizable".to_owned()
    } else {
        table
    }
}

/// One call's record: the arguments, and the call's name. Only a string
/// literal answers a key, a table, a value or a comment; an expression -
/// a bundle, a nil, anything computed - answers nothing, and a call whose
/// key is no literal is no key.
fn call_of(name: &str, args: &[(String, Option<String>)]) -> Option<Call> {
    // The positional arguments, in the order the language spells them.
    let arg = |index: usize| {
        args.get(index)
            .filter(|(label, _)| label.is_empty())
            .and_then(|(_, value)| value.clone())
    };
    // A Swift label's literal, when the call carries one.
    let labeled = |label: &str| {
        args.iter()
            .find(|(name, _)| name == label)
            .and_then(|(_, value)| value.clone())
    };
    match name {
        // NSLocalizedStringWithDefaultValue(key, table, bundle, value, comment)
        "NSLocalizedStringWithDefaultValue" => Some(Call {
            table: arg(1).map(default_table)?,
            key: arg(0)?,
            value: arg(3).or_else(|| arg(0))?,
            comment: arg(4),
        }),
        // NSLocalizedStringFromTableInBundle(key, table, bundle, comment)
        "NSLocalizedStringFromTableInBundle" => Some(Call {
            table: arg(1).map(default_table)?,
            key: arg(0)?,
            value: arg(0)?,
            comment: arg(3),
        }),
        // NSLocalizedStringFromTable(key, table, comment)
        "NSLocalizedStringFromTable" => Some(Call {
            table: arg(1).map(default_table)?,
            key: arg(0)?,
            value: arg(0)?,
            comment: arg(2),
        }),
        // NSLocalizedString(key, comment) and Swift's labelled family.
        "NSLocalizedString" => Some(Call {
            table: labeled("tableName")
                .map(default_table)
                .unwrap_or_else(|| "Localizable".to_owned()),
            key: arg(0)?,
            value: labeled("value").or_else(|| arg(0))?,
            comment: labeled("comment").or_else(|| arg(1)),
        }),
        "LocalizedStringResource" => Some(Call {
            table: "Localizable".to_owned(),
            key: arg(0)?,
            value: arg(0)?,
            comment: labeled("comment"),
        }),
        _ => None,
    }
}

fn ident_byte(byte: u8) -> bool {
    byte == b'_' || byte.is_ascii_alphanumeric()
}

fn skip_ws(bytes: &[u8], at: &mut usize) {
    while matches!(bytes.get(*at), Some(b' ' | b'\t' | b'\r' | b'\n')) {
        *at += 1;
    }
}

/// A string literal at `at`: C's `@"..."` and Swift's `"..."`, escapes
/// resolved. `at` moves past the literal; None when it is not one.
fn read_string(bytes: &[u8], at: &mut usize) -> Option<String> {
    let mut cursor = *at;
    let quoted = if bytes.get(cursor) == Some(&b'@') {
        cursor += 1;
        true
    } else {
        false
    };
    if bytes.get(cursor) != Some(&b'"') {
        return None;
    }
    cursor += 1;
    let mut text = String::new();
    while let Some(byte) = bytes.get(cursor) {
        match byte {
            b'"' => {
                *at = cursor + 1;
                let _ = quoted;
                return Some(text);
            }
            b'\\' => {
                cursor += 1;
                match bytes.get(cursor) {
                    Some(b'n') => text.push('\n'),
                    Some(b't') => text.push('\t'),
                    Some(b'r') => text.push('\r'),
                    Some(other) => text.push(*other as char),
                    None => return None,
                }
                cursor += 1;
            }
            _ => {
                // Copy the whole UTF-8 sequence at once: a multibyte
                // character's tail is not a byte to reinterpret.
                let start = cursor;
                cursor += 1;
                while cursor < bytes.len() && (bytes[cursor] & 0xc0) == 0x80 {
                    cursor += 1;
                }
                text.push_str(std::str::from_utf8(&bytes[start..cursor]).unwrap_or("\u{fffd}"));
            }
        }
    }
    None
}

/// Write one table's `.strings`: the OpenStep text Foundation reads. The
/// file a repo keeps joins the scan: a key it carries keeps its shipped
/// value, and a key the scan found stands under the comment the source
/// gave it. `-a` writes the scan's answer alone.
fn write_strings(file: &Path, entries: &[Entry], all: bool) -> Result<()> {
    let mut merged: Vec<Entry> = Vec::new();
    if !all {
        if let Ok(text) = std::fs::read_to_string(file) {
            // A .strings file is a dictionary's body: Foundation reads the
            // pairs brace-less, so they go between braces for the parser.
            let wrapped = format!("{{\n{text}\n}}");
            if let Ok(plist::Value::Dictionary(map)) = crate::openstep::parse(&wrapped) {
                for (key, value) in map {
                    let plist::Value::String(text) = value else {
                        continue;
                    };
                    merged.push((key, text, None));
                }
            }
        }
    }
    for (key, value, comment) in entries {
        if !merged.iter().any(|(have, _, _)| have == key) {
            merged.push((key.clone(), value.clone(), comment.clone()));
        }
    }
    // Apple's layout, which the scripts that read the output parse: the
    // keys in order, each under its comment - "No comment provided by
    // engineer." where the source gave none - and a blank line after it.
    // VLC's update_strings.py carries a comment over to the next pair until
    // it reaches a blank line.
    merged.sort_by(|a, b| a.0.cmp(&b.0));
    let mut text = String::new();
    for (key, value, comment) in &merged {
        let comment = comment
            .as_deref()
            .filter(|comment| !comment.is_empty())
            .unwrap_or("No comment provided by engineer.");
        // The comment as the source spelled it: its escapes stay escapes,
        // and the comment stays on its line.
        text.push_str(&format!("/* {} */\n", escape(comment).replace("*/", "* /")));
        text.push_str(&format!("\"{}\" = \"{}\";\n\n", escape(key), escape(value)));
    }
    std::fs::write(file, text)?;
    Ok(())
}

fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            _ => out.push(ch),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("xtool-genstrings-{name}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp");
        dir
    }

    #[test]
    fn the_objc_call_family_is_scanned() {
        let dir = temp("objc");
        let source = dir.join("File.m");
        std::fs::write(
            &source,
            r#"
NSString *a = NSLocalizedString(@"greeting", @"A greeting");
NSString *b = NSLocalizedStringFromTable(@"bye", @"Chat", @"A farewell");
NSString *c = NSLocalizedStringWithDefaultValue(@"title", @"Chat", bundle, @"Example", @"A name");
NSString *d = [[NSBundle mainBundle] localizedStringForKey:@"seed" value:@"Seed me" table:@"Settings"];
"#,
        )
        .expect("write");
        run(&[
            "-o".to_owned(),
            dir.join("out").display().to_string(),
            source.display().to_string(),
        ])
        .expect("scans");
        let plain = std::fs::read_to_string(dir.join("out/Localizable.strings")).expect("plain");
        assert!(plain.contains("\"greeting\" = \"greeting\";"), "{plain}");
        assert!(plain.contains("/* A greeting */"), "{plain}");
        let chat = std::fs::read_to_string(dir.join("out/Chat.strings")).expect("chat");
        assert!(chat.contains("\"bye\" = \"bye\";"), "{chat}");
        // The default value wins for a WithDefaultValue key, and the
        // message send's own value for a localizedStringForKey one.
        assert!(chat.contains("\"title\" = \"Example\";"), "{chat}");
        let settings = std::fs::read_to_string(dir.join("out/Settings.strings")).expect("settings");
        assert!(settings.contains("\"seed\" = \"Seed me\";"), "{settings}");
    }

    #[test]
    fn the_swift_call_family_is_scanned() {
        let dir = temp("swift");
        let source = dir.join("File.swift");
        std::fs::write(
            &source,
            r#"
let a = NSLocalizedString("hi", comment: "A greeting")
let b = NSLocalizedString("titled", tableName: "Chat", value: "Title", comment: "A title")
"#,
        )
        .expect("write");
        run(&[
            "-o".to_owned(),
            dir.join("out").display().to_string(),
            source.display().to_string(),
        ])
        .expect("scans");
        let plain = std::fs::read_to_string(dir.join("out/Localizable.strings")).expect("plain");
        assert!(plain.contains("\"hi\" = \"hi\";"), "{plain}");
        let chat = std::fs::read_to_string(dir.join("out/Chat.strings")).expect("chat");
        assert!(chat.contains("\"titled\" = \"Title\";"), "{chat}");
    }

    #[test]
    fn a_refresh_joins_the_file_the_repo_keeps() {
        let dir = temp("merge");
        let out = dir.join("out");
        std::fs::create_dir_all(&out).expect("out");
        std::fs::write(
            out.join("Localizable.strings"),
            "\"kept\" = \"Kept value\";\n",
        )
        .expect("write");
        let source = dir.join("File.m");
        std::fs::write(
            &source,
            "NSString *a = NSLocalizedString(@\"kept\", @\"now\");\n\
             NSString *b = NSLocalizedString(@\"new\", @\"fresh\");\n",
        )
        .expect("write");
        run(&[
            "-o".to_owned(),
            out.display().to_string(),
            source.display().to_string(),
        ])
        .expect("scans");
        let text = std::fs::read_to_string(out.join("Localizable.strings")).expect("read");
        // The shipped key keeps its shipped value; the new key joins
        // under the value the language gives it - the key itself - and the
        // comment its source named.
        assert!(text.contains("\"kept\" = \"Kept value\";"), "{text}");
        assert!(text.contains("\"new\" = \"new\";"), "{text}");
        assert!(text.contains("/* fresh */"), "{text}");

        // -a writes the scan's answer alone.
        run(&[
            "-a".to_owned(),
            "-o".to_owned(),
            out.display().to_string(),
            source.display().to_string(),
        ])
        .expect("scans");
        let text = std::fs::read_to_string(out.join("Localizable.strings")).expect("read");
        assert!(text.contains("\"kept\" = \"kept\";"), "{text}");
    }

    /// Each pair stands under its own comment, and a blank line ends it: a
    /// script that reads the file a line at a time - VLC's - takes a
    /// comment for every pair up to the next blank line.
    #[test]
    fn each_pair_is_written_as_genstrings_writes_it() {
        let dir = temp("layout");
        let source = dir.join("a.m");
        std::fs::write(
            &source,
            "NSString *a = NSLocalizedString(@\"ROTATE\", @\"A hint\");\n\
             NSString *b = NSLocalizedString(@\"AUDIO\", nil);\n",
        )
        .unwrap();
        run(&[
            "-o".to_owned(),
            dir.display().to_string(),
            source.display().to_string(),
        ])
        .unwrap();
        let text = std::fs::read_to_string(dir.join("Localizable.strings")).unwrap();
        assert_eq!(
            text,
            "/* No comment provided by engineer. */\n\"AUDIO\" = \"AUDIO\";\n\n\
             /* A hint */\n\"ROTATE\" = \"ROTATE\";\n\n"
        );
    }

    /// What Apple's tool writes for VLC: a key left in a commented-out
    /// Objective-C line is in the table, a key named twice keeps the
    /// comment one use gave it, and that comment is written as the source
    /// spelled it, escapes and all. A Swift comment names no key.
    #[test]
    fn a_c_family_comment_names_its_keys_and_a_comment_keeps_its_escapes() {
        let dir = temp("vlc");
        let objc = dir.join("Drive.m");
        std::fs::write(
            &objc,
            "// don't \"quote\n\
             //[self showAlert:NSLocalizedString(@\"OLD_TITLE\",nil)];\n\
             NSString *a = NSLocalizedString(@\"LIVE\", nil);\n",
        )
        .unwrap();
        let swift = dir.join("View.swift");
        std::fs::write(
            &swift,
            "let a = NSLocalizedString(\"ADDITION\", comment:\"\")\n\
             let b = NSLocalizedString(\"ADDITION\", comment:\"\\n should stay\")\n\
             // NSLocalizedString(\"SWIFT_GONE\", comment: \"\")\n",
        )
        .unwrap();
        run(&[
            "-o".to_owned(),
            dir.display().to_string(),
            objc.display().to_string(),
            swift.display().to_string(),
        ])
        .unwrap();
        let text = std::fs::read_to_string(dir.join("Localizable.strings")).unwrap();
        assert!(text.contains("\"OLD_TITLE\" = \"OLD_TITLE\";"), "{text}");
        assert!(text.contains("\"LIVE\" = \"LIVE\";"), "{text}");
        assert!(
            text.contains("/* \\n should stay */\n\"ADDITION\" = \"ADDITION\";"),
            "{text}"
        );
        assert!(!text.contains("SWIFT_GONE"), "{text}");
    }

    #[test]
    fn the_named_table_names_the_file() {
        let dir = temp("table");
        let source = dir.join("File.m");
        std::fs::write(
            &source,
            "NSString *a = NSLocalizedString(@\"k\", @\"c\");\n",
        )
        .expect("write");
        run(&[
            "-table".to_owned(),
            "Custom".to_owned(),
            "-o".to_owned(),
            dir.join("out").display().to_string(),
            source.display().to_string(),
        ])
        .expect("scans");
        assert!(dir.join("out/Custom.strings").is_file());
    }
}
