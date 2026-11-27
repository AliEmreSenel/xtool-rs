//! Xcode's incremental build: a step whose command and inputs are as the
//! last build left them, and whose outputs are still there, does not run
//! again.
//!
//! Xcode's build system records, for every task it ran, the task's
//! signature - its command line and the tool it ran - and the file
//! information of each input it read, the inputs a tool discovers among
//! them: the headers clang's dependency file names, the modules swiftc's
//! does, the libraries the linker's dependency info lists. The next build
//! runs a task again when its signature differs, when an input's file
//! information is not the recorded one, or when an output is gone. This is
//! that record, kept with the build's intermediates.
//!
//! An output is judged by whether it is there, not by its file
//! information: code signing rewrites the binary a link wrote, in place,
//! and a link judged by its output would run again after every signed
//! build.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::process::Command;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// The record's format. A record of another format is read as no record:
/// the build runs every step and writes this one.
const VERSION: u32 = 1;

/// A file as a record knows it: when it last changed, to the nanosecond,
/// and its size; `None` for a file that was not there. A file rewritten with
/// the same bytes has changed, as it has for Xcode - the build's own writers
/// leave a file whose bytes they would not change alone.
type Stamp = Option<(u64, u64)>;

fn stamp(path: &Path) -> Stamp {
    let meta = std::fs::metadata(path).ok()?;
    let modified = meta
        .modified()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |since| since.as_nanos() as u64);
    Some((modified, meta.len()))
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Store {
    version: u32,
    /// Every input path any record names, once: a header a thousand
    /// sources include is one string.
    paths: Vec<PathBuf>,
    /// Each step's record, by the path of its first output.
    records: BTreeMap<String, Record>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Record {
    signature: String,
    /// Each input, by its index in `paths`, with its file information when
    /// the step ran.
    inputs: Vec<(u32, Stamp)>,
}

/// The record of one build directory's steps.
#[derive(Debug)]
pub struct BuildCache {
    file: Option<PathBuf>,
    store: Store,
    index: HashMap<PathBuf, u32>,
    changed: bool,
    /// How many steps this build found up to date, and how many it ran.
    fresh: usize,
    stale: usize,
}

impl BuildCache {
    /// The record kept at `file`; an empty one when there is none, or when
    /// it cannot be read.
    pub fn open(file: PathBuf) -> BuildCache {
        let store = std::fs::read(&file)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Store>(&bytes).ok())
            .filter(|store| store.version == VERSION)
            .unwrap_or_else(|| Store {
                version: VERSION,
                ..Store::default()
            });
        let index = store
            .paths
            .iter()
            .enumerate()
            .map(|(i, path)| (path.clone(), i as u32))
            .collect();
        BuildCache {
            file: Some(file),
            store,
            index,
            changed: false,
            fresh: 0,
            stale: 0,
        }
    }

    /// A record kept nowhere: every step runs.
    pub fn none() -> BuildCache {
        BuildCache {
            file: None,
            store: Store {
                version: VERSION,
                ..Store::default()
            },
            index: HashMap::new(),
            changed: false,
            fresh: 0,
            stale: 0,
        }
    }

    /// Whether the step that writes `outputs` - the first names it - can be
    /// skipped: it ran under `signature`, every input it read is as it was,
    /// and every output is there.
    pub fn is_fresh(&mut self, signature: &str, outputs: &[&Path]) -> bool {
        let stale = self.why_stale(signature, outputs);
        match &stale {
            None => self.fresh += 1,
            Some(reason) => {
                self.stale += 1;
                if let Some(output) = outputs.first() {
                    tracing::debug!("{} runs: {reason}", output.display());
                }
            }
        }
        stale.is_none()
    }

    /// Why the step that writes `outputs` has to run, or `None` when it
    /// does not.
    fn why_stale(&self, signature: &str, outputs: &[&Path]) -> Option<String> {
        self.file.as_ref()?;
        let Some(key) = outputs.first() else {
            return Some("it names no output".into());
        };
        let Some(record) = self.store.records.get(&key_of(key)) else {
            return Some("no build ran it here".into());
        };
        if record.signature != signature {
            return Some("its command changed".into());
        }
        if let Some(missing) = outputs.iter().find(|output| !output.exists()) {
            return Some(format!("{} is missing", missing.display()));
        }
        record.inputs.iter().find_map(|(index, recorded)| {
            let path = self.store.paths.get(*index as usize)?;
            (stamp(path) != *recorded).then(|| format!("{} changed", path.display()))
        })
    }

    /// The steps this build found up to date, and the steps it ran.
    pub fn counts(&self) -> (usize, usize) {
        (self.fresh, self.stale)
    }

    /// Record that the step writing `output` ran under `signature` and read
    /// `inputs`, as they are now.
    pub fn record(
        &mut self,
        output: &Path,
        signature: String,
        inputs: impl IntoIterator<Item = PathBuf>,
    ) {
        if self.file.is_none() {
            return;
        }
        let mut seen = std::collections::HashSet::new();
        let mut recorded = Vec::new();
        for input in inputs {
            let index = match self.index.get(&input) {
                Some(index) => *index,
                None => {
                    let index = self.store.paths.len() as u32;
                    self.store.paths.push(input.clone());
                    self.index.insert(input.clone(), index);
                    index
                }
            };
            if seen.insert(index) {
                recorded.push((index, stamp(&input)));
            }
        }
        self.store.records.insert(
            key_of(output),
            Record {
                signature,
                inputs: recorded,
            },
        );
        self.changed = true;
    }

    /// Forget the step that writes `output`: it runs next time.
    pub fn forget(&mut self, output: &Path) {
        if self.store.records.remove(&key_of(output)).is_some() {
            self.changed = true;
        }
    }

    /// Write the record where it is kept, when it changed: beside a temporary
    /// first, so an interrupted write leaves the last record whole.
    pub fn save(&mut self) -> std::io::Result<()> {
        let Some(file) = &self.file else {
            return Ok(());
        };
        if !self.changed {
            return Ok(());
        }
        // Paths no record names any more are dropped, so the table does not
        // grow with every header a build ever read.
        let mut used = vec![false; self.store.paths.len()];
        for record in self.store.records.values() {
            for (index, _) in &record.inputs {
                if let Some(slot) = used.get_mut(*index as usize) {
                    *slot = true;
                }
            }
        }
        let mut renumber = vec![0u32; self.store.paths.len()];
        let mut paths = Vec::new();
        for (index, path) in self.store.paths.iter().enumerate() {
            if used[index] {
                renumber[index] = paths.len() as u32;
                paths.push(path.clone());
            }
        }
        for record in self.store.records.values_mut() {
            for (index, _) in &mut record.inputs {
                *index = renumber[*index as usize];
            }
        }
        self.store.paths = paths;
        self.index = self
            .store
            .paths
            .iter()
            .enumerate()
            .map(|(i, path)| (path.clone(), i as u32))
            .collect();
        if let Some(dir) = file.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let temporary = file.with_extension("tmp");
        std::fs::write(&temporary, serde_json::to_vec(&self.store)?)?;
        std::fs::rename(&temporary, file)?;
        self.changed = false;
        Ok(())
    }
}

impl Drop for BuildCache {
    /// A build that stops early - a compile fails - keeps what its steps
    /// did, so the next build starts where this one stopped.
    fn drop(&mut self) {
        if let Err(e) = self.save() {
            tracing::warn!("cannot save the build's record of its steps: {e}");
        }
    }
}

fn key_of(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

/// A command's signature: the tool it runs, as the file it is now, its
/// arguments, the environment it changes and the directory it runs in, and
/// whatever else `extra` says the step depends on. A tool that is updated is
/// a different tool.
pub fn signature(cmd: &Command, extra: &[&str]) -> String {
    let mut hash = Sha256::new();
    let mut put = |bytes: &[u8]| {
        hash.update((bytes.len() as u64).to_le_bytes());
        hash.update(bytes);
    };
    let program = Path::new(cmd.get_program());
    put(program.as_os_str().as_encoded_bytes());
    put(format!("{:?}", stamp(program)).as_bytes());
    for arg in cmd.get_args() {
        put(arg.as_encoded_bytes());
    }
    let mut envs: Vec<_> = cmd.get_envs().collect();
    envs.sort();
    for (key, value) in envs {
        put(key.as_encoded_bytes());
        put(value.map_or(b"\0unset".as_slice(), |v| v.as_encoded_bytes()));
    }
    if let Some(dir) = cmd.get_current_dir() {
        put(dir.as_os_str().as_encoded_bytes());
    }
    for item in extra {
        put(item.as_bytes());
    }
    hash.finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// The files a make-style dependency file names - clang's `-MMD`, swiftc's
/// `-emit-dependencies` - every rule's prerequisites, spelled absolute
/// against `dir`, the directory the tool ran in.
pub fn make_dependencies(text: &str, dir: &Path) -> Vec<PathBuf> {
    let mut words = Vec::new();
    let mut word = String::new();
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' => match chars.peek() {
                // A line continuation.
                Some('\n') => {
                    chars.next();
                    if !word.is_empty() {
                        words.push(std::mem::take(&mut word));
                    }
                }
                Some('\r') => {
                    chars.next();
                    if chars.peek() == Some(&'\n') {
                        chars.next();
                    }
                    if !word.is_empty() {
                        words.push(std::mem::take(&mut word));
                    }
                }
                // An escaped space, `#` or backslash is part of the name.
                Some(&next @ (' ' | '#' | '\\')) => {
                    chars.next();
                    word.push(next);
                }
                _ => word.push('\\'),
            },
            '$' if chars.peek() == Some(&'$') => {
                chars.next();
                word.push('$');
            }
            ' ' | '\t' | '\n' | '\r' => {
                if !word.is_empty() {
                    words.push(std::mem::take(&mut word));
                }
            }
            _ => word.push(c),
        }
    }
    if !word.is_empty() {
        words.push(word);
    }
    // A rule is `target...: prerequisite...`; a target ends with the colon,
    // or the colon stands alone. Every word after a colon, up to the next
    // target, is a prerequisite.
    let mut deps = Vec::new();
    let mut i = 0;
    let mut in_prerequisites = false;
    while i < words.len() {
        let w = &words[i];
        let next_is_colon = words.get(i + 1).is_some_and(|n| n == ":");
        if w.ends_with(':') {
            in_prerequisites = true;
        } else if next_is_colon {
            in_prerequisites = false;
        } else if in_prerequisites {
            deps.push(dir.join(w));
        }
        i += 1;
    }
    deps
}

/// The files ld64's `-dependency_info` names: what the link read, and the
/// paths it looked in and found nothing - a library that appears at one is
/// what the next link would read, so its absence is an input too.
pub fn linker_dependencies(bytes: &[u8]) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut rest = bytes;
    while let Some((&opcode, tail)) = rest.split_first() {
        let end = tail.iter().position(|b| *b == 0).unwrap_or(tail.len());
        let text = &tail[..end];
        rest = tail.get(end + 1..).unwrap_or_default();
        // 0x10 an input file, 0x11 a path searched and not found; 0x00 is
        // the linker's version, 0x40 the output.
        if matches!(opcode, 0x10 | 0x11) {
            use std::os::unix::ffi::OsStrExt;
            out.push(PathBuf::from(std::ffi::OsStr::from_bytes(text)));
        }
    }
    out
}

/// Write `bytes` to `path` unless the file already holds them: a file the
/// build would write unchanged keeps its file information, and nothing
/// that reads it runs again.
pub fn write_if_changed(path: &Path, bytes: &[u8]) -> std::io::Result<bool> {
    if std::fs::read(path).is_ok_and(|existing| existing == bytes) {
        return Ok(false);
    }
    tracing::debug!("writing {}", path.display());
    std::fs::write(path, bytes)?;
    Ok(true)
}

/// Copy `from` to `to` unless `to` is already its copy, and give the copy
/// the file's own modification time, as Xcode's resource copies do: a file
/// copied again unchanged is the same input to whatever reads it.
///
/// A source written again with the bytes it held leaves its copy as it
/// is: VLC's strings script rewrites its `Localizable.strings` every
/// build, and a copy that took the new time would have the app's archive
/// written again for a file that did not change.
pub fn copy_if_changed(from: &Path, to: &Path) -> std::io::Result<bool> {
    let source = std::fs::metadata(from)?;
    if let Ok(dest) = std::fs::symlink_metadata(to) {
        if dest.is_file()
            && dest.len() == source.len()
            && (dest.modified().ok() == source.modified().ok() || same_bytes(from, to)?)
        {
            return Ok(false);
        }
        // A file is overwritten where it is: removed and made again, it
        // changes the directory it is in, which an archive of the bundle
        // reads as a change.
        if dest.is_dir() {
            std::fs::remove_dir_all(to)?;
        } else if !dest.is_file() {
            std::fs::remove_file(to)?;
        }
    }
    tracing::debug!("copying {} to {}", from.display(), to.display());
    if let Err(e) = std::fs::copy(from, to) {
        // A read-only file is not overwritten where it is: it is replaced.
        if e.kind() != std::io::ErrorKind::PermissionDenied {
            return Err(e);
        }
        std::fs::remove_file(to)?;
        std::fs::copy(from, to)?;
    }
    if let Ok(modified) = source.modified() {
        // Its owner sets a file's times through any handle on it, so a
        // read-only copy keeps its source's time too.
        std::fs::File::open(to)?.set_modified(modified)?;
    }
    Ok(true)
}

/// Whether two files of one length hold the same bytes.
fn same_bytes(one: &Path, other: &Path) -> std::io::Result<bool> {
    use std::io::Read;
    let fill = |file: &mut std::fs::File, buffer: &mut [u8]| -> std::io::Result<usize> {
        let mut filled = 0;
        while filled < buffer.len() {
            match file.read(&mut buffer[filled..])? {
                0 => break,
                read => filled += read,
            }
        }
        Ok(filled)
    };
    let (mut one, mut other) = (std::fs::File::open(one)?, std::fs::File::open(other)?);
    let (mut left, mut right) = (vec![0; 1 << 16], vec![0; 1 << 16]);
    loop {
        let (read, read_other) = (fill(&mut one, &mut left)?, fill(&mut other, &mut right)?);
        if left[..read] != right[..read_other] {
            return Ok(false);
        }
        if read == 0 {
            return Ok(true);
        }
    }
}

/// Every file and directory under `root`, and `root` itself: the inputs of
/// a step that reads a whole tree - an asset catalog. A directory's own
/// information changes when an entry is added or removed.
pub fn tree(root: &Path) -> Vec<PathBuf> {
    let mut out = vec![root.to_path_buf()];
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        let mut entries: Vec<_> = entries.flatten().map(|e| e.path()).collect();
        entries.sort();
        for path in entries {
            if path.is_dir() {
                stack.push(path.clone());
            }
            out.push(path);
        }
    }
    out
}

/// Every file under `root`, in order: the inputs of a step that reads a
/// tree's files, not its directories - an archive of a bundle whose
/// directories other steps write into.
pub fn files(root: &Path) -> Vec<PathBuf> {
    tree(root)
        .into_iter()
        .filter(|path| path.is_file())
        .collect()
}

/// Every file of a source tree under `root`: what a package's build reads.
/// Git's own store and a build folder are not sources, and a directory
/// reached through a link is not entered - the tree it links to is read
/// where it lives.
pub fn sources(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        let mut entries: Vec<_> = entries.flatten().collect();
        entries.sort_by_key(|entry| entry.file_name());
        for entry in entries {
            let path = entry.path();
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_dir() {
                if !matches!(entry.file_name().to_str(), Some(".git" | ".build")) {
                    stack.push(path);
                }
            } else if kind.is_file() || path.is_file() {
                out.push(path);
            }
        }
    }
    out
}

/// A signature for a step that runs no command: the hash of what it
/// depends on besides its inputs.
pub fn digest(parts: &[&str]) -> String {
    let mut hash = Sha256::new();
    for part in parts {
        hash.update((part.len() as u64).to_le_bytes());
        hash.update(part.as_bytes());
    }
    hash.finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_source_tree_is_its_files_without_gits_store_or_a_build() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("pkg");
        for file in [
            "Package.swift",
            "Sources/A/a.swift",
            ".git/HEAD",
            ".build/debug/a.o",
            "Sources/B/.git",
        ] {
            let path = root.join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, "").unwrap();
        }
        std::os::unix::fs::symlink(root.join("Sources"), root.join("Linked")).unwrap();
        let found: Vec<_> = sources(&root)
            .into_iter()
            .map(|path| path.strip_prefix(&root).unwrap().to_path_buf())
            .collect();
        assert_eq!(
            found,
            [
                PathBuf::from("Package.swift"),
                PathBuf::from("Sources/B/.git"),
                PathBuf::from("Sources/A/a.swift"),
            ]
        );
    }

    #[test]
    fn a_step_is_fresh_until_an_input_or_its_command_changes() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("a.c");
        let output = dir.path().join("a.o");
        std::fs::write(&input, "int a;").unwrap();
        std::fs::write(&output, "obj").unwrap();
        let file = dir.path().join("cache.json");

        let mut cache = BuildCache::open(file.clone());
        assert!(!cache.is_fresh("sig", &[&output]), "nothing ran yet");
        cache.record(&output, "sig".into(), [input.clone()]);
        assert!(cache.is_fresh("sig", &[&output]));
        assert!(!cache.is_fresh("other", &[&output]), "another command");
        drop(cache);

        // The record outlives the build that wrote it.
        let mut cache = BuildCache::open(file.clone());
        assert!(cache.is_fresh("sig", &[&output]));
        // An edit is a change, even one that keeps the size.
        std::thread::sleep(std::time::Duration::from_millis(10));
        std::fs::write(&input, "int b;").unwrap();
        assert!(!cache.is_fresh("sig", &[&output]));
        drop(cache);

        // A missing output runs the step again.
        let mut cache = BuildCache::open(file);
        cache.record(&output, "sig".into(), [input.clone()]);
        assert!(cache.is_fresh("sig", &[&output]));
        std::fs::remove_file(&output).unwrap();
        assert!(!cache.is_fresh("sig", &[&output]));
    }

    #[test]
    fn an_input_that_was_missing_is_a_change_when_it_appears() {
        let dir = tempfile::tempdir().unwrap();
        let output = dir.path().join("app");
        std::fs::write(&output, "bin").unwrap();
        let library = dir.path().join("libz.a");
        let mut cache = BuildCache::open(dir.path().join("cache.json"));
        cache.record(&output, "link".into(), [library.clone()]);
        assert!(cache.is_fresh("link", &[&output]));
        std::fs::write(&library, "lib").unwrap();
        assert!(!cache.is_fresh("link", &[&output]));
    }

    #[test]
    fn a_dependency_file_names_every_rules_prerequisites() {
        let dir = Path::new("/build");
        let clang =
            "a.o: \\\n  /sdk/SDKSettings.json \\\n  a.m inc/Pod/module.modulemap my\\ header.h\n";
        assert_eq!(
            make_dependencies(clang, dir),
            [
                PathBuf::from("/sdk/SDKSettings.json"),
                PathBuf::from("/build/a.m"),
                PathBuf::from("/build/inc/Pod/module.modulemap"),
                PathBuf::from("/build/my header.h"),
            ]
        );
        // swiftc writes a rule per output, its target and colon apart.
        let swift =
            "/out/M.o : a.swift /lib/Glibc.swiftmodule\n/out/M.swiftmodule : a.swift b.swift\n";
        assert_eq!(
            make_dependencies(swift, dir),
            [
                PathBuf::from("/build/a.swift"),
                PathBuf::from("/lib/Glibc.swiftmodule"),
                PathBuf::from("/build/a.swift"),
                PathBuf::from("/build/b.swift"),
            ]
        );
    }

    #[test]
    fn the_linker_names_what_it_read_and_what_it_did_not_find() {
        let mut info = vec![0x00];
        info.extend(b"lld\0");
        info.push(0x10);
        info.extend(b"/obj/a.o\0");
        info.push(0x11);
        info.extend(b"/sdk/usr/lib/libz.tbd\0");
        info.push(0x40);
        info.extend(b"/out/App\0");
        assert_eq!(
            linker_dependencies(&info),
            [
                PathBuf::from("/obj/a.o"),
                PathBuf::from("/sdk/usr/lib/libz.tbd")
            ]
        );
    }

    #[test]
    fn a_file_written_or_copied_unchanged_keeps_its_time() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("Info.plist");
        assert!(write_if_changed(&path, b"plist").unwrap());
        let before = stamp(&path);
        std::thread::sleep(std::time::Duration::from_millis(10));
        assert!(!write_if_changed(&path, b"plist").unwrap());
        assert_eq!(stamp(&path), before);

        let copy = dir.path().join("copy.plist");
        assert!(copy_if_changed(&path, &copy).unwrap());
        assert_eq!(
            stamp(&copy),
            stamp(&path),
            "the copy carries the file's time"
        );
        assert!(!copy_if_changed(&path, &copy).unwrap());
        std::thread::sleep(std::time::Duration::from_millis(10));
        assert!(write_if_changed(&path, b"other").unwrap());
        assert!(copy_if_changed(&path, &copy).unwrap());
        assert_eq!(std::fs::read(&copy).unwrap(), b"other");

        // A source written again with its own bytes - a script that
        // regenerates it - leaves its copy, and the copy's time, alone.
        let copied = stamp(&copy);
        std::thread::sleep(std::time::Duration::from_millis(10));
        std::fs::write(&path, b"other").unwrap();
        assert_ne!(stamp(&path), copied);
        assert!(!copy_if_changed(&path, &copy).unwrap());
        assert_eq!(stamp(&copy), copied);

        // A read-only file - a framework from an archive - copies too, and
        // again over its read-only copy.
        use std::os::unix::fs::PermissionsExt;
        let locked = dir.path().join("locked.h");
        std::fs::write(&locked, b"int a;").unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o444)).unwrap();
        let locked_copy = dir.path().join("locked-copy.h");
        assert!(copy_if_changed(&locked, &locked_copy).unwrap());
        assert_eq!(stamp(&locked_copy), stamp(&locked));
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o644)).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(10));
        std::fs::write(&locked, b"int bb;").unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o444)).unwrap();
        assert!(copy_if_changed(&locked, &locked_copy).unwrap());
        assert_eq!(std::fs::read(&locked_copy).unwrap(), b"int bb;");
    }
}
