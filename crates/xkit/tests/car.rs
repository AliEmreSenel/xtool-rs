//! The catalog reader, checked against catalogs Apple's own tools compiled.
//!
//! The reader encodes the invariants a probe measured across all 156 `.car`
//! files Apple ships: the slot index ends where the file ends, every tree
//! carries exactly `path_count` records, a tree's keys ascend, and the
//! `RENDITIONS` tree holds exactly `CARHEADER.renditionCount` renditions.
//! This test runs those same measurements against the corpus, so a reader
//! that drifts from Apple's bytes fails here, not in a builder.

use std::path::{Path, PathBuf};

use xkit::car::{Bom, CarHeader, ExtendedMetadata, KeyFormat};

/// A path named by an environment variable. A host without the corpus says so
/// and the test passes for what it cannot run.
fn env_path(name: &str) -> Option<PathBuf> {
    std::env::var(name)
        .ok()
        .filter(|text| !text.is_empty())
        .map(PathBuf::from)
}

/// Every `.car` under a directory, depth first.
fn catalogs(root: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            catalogs(&path, out);
        } else if path.extension().is_some_and(|e| e == "car") {
            out.push(path);
        }
    }
}

/// The whole corpus: every store parses, every tree is complete, every key
/// list ascends, and the rendition count in the header is the true count.
///
/// ```text
/// XTL_CAR_CORPUS=/path/to/extracted/Xcode cargo test -p xkit --test car -- --nocapture --test-threads=1
/// ```
#[test]
fn every_apple_catalog_agrees_with_its_own_header() {
    let Some(root) = env_path("XTL_CAR_CORPUS") else {
        eprintln!("skipped: XTL_CAR_CORPUS must name a tree that holds .car files");
        return;
    };
    let mut files = Vec::new();
    catalogs(&root, &mut files);
    files.sort();
    assert!(!files.is_empty(), "{root:?} holds no .car files");

    let mut renditions = 0usize;
    for file in &files {
        let data = std::fs::read(file).unwrap();
        let bom =
            Bom::parse(&data).unwrap_or_else(|e| panic!("{}: not a store: {e}", file.display()));

        // The reader's fields retile the file: rebuild is byte-identical.
        assert_eq!(
            bom.rebuild(),
            data,
            "{}: rebuild is not byte-identical",
            file.display()
        );

        // The header's rendition count is the RENDITIONS tree's record count.
        let mut header = None;
        if let Some(b) = bom.block("CARHEADER").unwrap() {
            let h = CarHeader::parse(b)
                .unwrap_or_else(|e| panic!("{}: CARHEADER: {e}", file.display()));
            if let Some(tree) = bom.tree("RENDITIONS").unwrap() {
                assert_eq!(
                    tree.path_count as usize,
                    h.rendition_count as usize,
                    "{}: RENDITIONS tree and CARHEADER disagree",
                    file.display()
                );
            }
            renditions += h.rendition_count as usize;
            header = Some(h);
        }
        if let Some(b) = bom.block("META").unwrap() {
            ExtendedMetadata::parse(b).unwrap_or_else(|e| panic!("{}: META: {e}", file.display()));
        }
        if let Some(b) = bom.block("KEYFORMAT").unwrap() {
            KeyFormat::parse(b).unwrap_or_else(|e| panic!("{}: KEYFORMAT: {e}", file.display()));
        }

        // Every named tree: complete, and keys ascending.
        for name in &bom.var_order {
            let block = bom.block(name).unwrap().unwrap();
            if &block[..4] != b"tree" {
                continue;
            }
            let tree = bom
                .tree(name)
                .unwrap()
                .unwrap_or_else(|| panic!("{}: {name} is a tree", file.display()));
            if tree.flags & 1 != 0 {
                let rows = bom
                    .bitmap_records(name)
                    .unwrap_or_else(|e| panic!("{}: {name}: {e}", file.display()));
                assert_eq!(
                    rows.len() as u32,
                    tree.path_count,
                    "{}: {name} holds {} of {} records",
                    file.display(),
                    rows.len(),
                    tree.path_count
                );
            } else {
                let rows = bom
                    .records(name, true)
                    .unwrap_or_else(|e| panic!("{}: {name}: {e}", file.display()));
                assert_eq!(
                    rows.len() as u32,
                    tree.path_count,
                    "{}: {name} holds {} of {} records",
                    file.display(),
                    rows.len(),
                    tree.path_count
                );
            }
        }
        drop(header);
    }

    eprintln!(
        "{} catalogs, {renditions} renditions, all in agreement",
        files.len()
    );
}
