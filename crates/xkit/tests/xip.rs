//! The installer format, read end to end from archives written by `common`.

mod common;

use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::PathBuf;

use common::*;
use xkit::plistx::DictExt;
use xkit::sdk;
use xkit::xip;

/// A path named by an environment variable, for the test that reads a real
/// download. A host without the download says so and the test passes for
/// what it cannot run; a host with it gets the real reader checked.
fn env_path(name: &str) -> Option<PathBuf> {
    std::env::var(name)
        .ok()
        .filter(|text| !text.is_empty())
        .map(PathBuf::from)
}

/// The reader against Apple's own archive: 2 GB of real `.xz` chunks spelling a
/// cpio stream of about 15 GB. It needs the download, so the environment
/// names where it lives; a host without it says so:
///
/// ```text
/// XTL_XCODE_XIP=/path/to/Xcode.xip XTL_XCODE_XIP_OUT=/path/to/out \
///   cargo test --release -p xkit --test xip -- --nocapture --test-threads=1
/// ```
#[test]
fn a_real_installer_unpacks() {
    let (Some(archive), Some(out)) = (env_path("XTL_XCODE_XIP"), env_path("XTL_XCODE_XIP_OUT"))
    else {
        eprintln!(
            "skipped: XTL_XCODE_XIP and XTL_XCODE_XIP_OUT must name the download and its output"
        );
        return;
    };
    std::fs::create_dir_all(&out).unwrap();

    let started = std::time::Instant::now();
    let mut decade = u64::MAX;
    let names = xip::extract(&archive, &out, |done, total| {
        // `extract` reports at each whole percent; a line every tenth is enough.
        if done * 100 / total / 10 != decade {
            decade = done * 100 / total / 10;
            eprintln!("  {}%", decade * 10);
        }
    })
    .unwrap();

    let app = out.join("Xcode.app");
    assert!(
        app.join("Contents/Info.plist").is_file(),
        "the app is unpacked"
    );
    assert!(
        app.join("Contents/Developer").is_dir(),
        "the developer tree is unpacked"
    );
    assert!(
        app.join("Contents/Developer/Toolchains/XcodeDefault.xctoolchain")
            .is_dir(),
        "the toolchain is unpacked"
    );
    assert!(
        names.iter().any(|n| sdk::is_wanted(n)),
        "an SDK can be built from it"
    );

    // The links are the point of the archive's inode table: Xcode.app links one
    // copy of a framework into several platforms.
    let links = linked_files(&app);
    eprintln!(
        "{} members, {links} files with more than one link, in {:.1?}, from {} bytes",
        names.len(),
        started.elapsed(),
        archive.metadata().unwrap().len()
    );
}

/// Files below `root` that share their data with another name.
fn linked_files(root: &std::path::Path) -> usize {
    let mut found = 0;
    let mut dirs = vec![root.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        for entry in std::fs::read_dir(&dir).expect("the tree it just wrote") {
            let path = entry.expect("a readable entry").path();
            let meta = std::fs::symlink_metadata(&path).expect("metadata");
            if meta.is_dir() {
                dirs.push(path);
            } else if meta.nlink() > 1 {
                found += 1;
            }
        }
    }
    found
}

/// A tree with every member type an installer carries, plus a file big enough
/// to span several pbzx chunks, so both the raw and the compressed path run.
#[test]
fn archive_members_are_restored() {
    let dir = tempfile::tempdir().unwrap();
    let tree = dir.path().join("Xcode.app");
    touch(&tree.join("Contents/Info.plist"), "<plist/>");
    touch(&tree.join("Contents/Developer/README"), "readme");
    touch(&tree.join("Contents/Developer/Tools/clang"), "#!/bin/sh\n");
    touch(
        &tree.join("Contents/Developer/Binary/big.bin"),
        &"x".repeat(300_000),
    );
    std::fs::set_permissions(
        tree.join("Contents/Developer/Tools"),
        std::fs::Permissions::from_mode(0o750),
    )
    .unwrap();
    std::fs::set_permissions(
        tree.join("Contents/Developer/Tools/clang"),
        std::fs::Permissions::from_mode(0o755),
    )
    .unwrap();
    std::fs::set_permissions(
        tree.join("Contents/Developer/README"),
        std::fs::Permissions::from_mode(0o640),
    )
    .unwrap();
    std::os::unix::fs::symlink("Info.plist", tree.join("Contents/Manifest.plist")).unwrap();
    std::fs::hard_link(
        tree.join("Contents/Info.plist"),
        tree.join("Contents/Copy.plist"),
    )
    .unwrap();

    let archive = dir.path().join("Xcode.xip");
    std::fs::write(&archive, xip(&cpio_tree(&tree))).unwrap();

    let out = dir.path().join("out");
    std::fs::create_dir(&out).unwrap();
    let mut last = (0, 0);
    let names = xip::extract(&archive, &out, |done, total| last = (done, total)).unwrap();

    // Contents, modes and links all survive the round trip through three formats.
    assert_eq!(read(&out.join("Xcode.app/Contents/Info.plist")), "<plist/>");
    assert_eq!(
        read(&out.join("Xcode.app/Contents/Developer/README")),
        "readme"
    );
    assert_eq!(mode(&out.join("Xcode.app/Contents/Developer/Tools")), 0o750);
    assert_eq!(
        mode(&out.join("Xcode.app/Contents/Developer/README")),
        0o640
    );
    assert_eq!(
        mode(&out.join("Xcode.app/Contents/Developer/Tools/clang")),
        0o755,
        "an executable keeps its bit"
    );
    assert_eq!(
        read(&out.join("Xcode.app/Contents/Developer/Binary/big.bin")).len(),
        300_000
    );
    assert!(is_symlink_to(
        &out.join("Xcode.app/Contents/Manifest.plist"),
        "Info.plist"
    ));
    let copy = out.join("Xcode.app/Contents/Copy.plist");
    assert_eq!(
        std::fs::metadata(&copy).unwrap().nlink(),
        2,
        "the hard link is linked, not copied"
    );
    assert_eq!(read(&copy), "<plist/>");

    // Names are the archive's own, so a filter can be applied to them, and the
    // archive's root directory is not a member.
    assert!(!names.iter().any(|n| n == "."), "{names:?}");
    assert!(
        names
            .iter()
            .any(|n| n == "Xcode.app/Contents/Developer/README"),
        "{names:?}"
    );
    assert!(names.iter().any(|n| sdk::is_wanted(n)));

    // Progress is the whole file: the archive is read to its last byte.
    assert_eq!(
        last.0,
        last.1,
        "{last:?} of {}",
        archive.metadata().unwrap().len()
    );
    assert_eq!(last.0, archive.metadata().unwrap().len());
}

/// The shape a real `Xcode_*.xip` has, and the one the fixtures above do not
/// cover: every chunk is its own `.xz` stream, and `Content` is named at an
/// offset in the data area, behind bytes that are not content. A reader that
/// only understood xar's `.lzma` framing, or that read `Content` from the start
/// of the data area, unpacks garbage out of Apple's archives.
#[test]
fn the_layout_of_a_real_installer_unpacks() {
    let dir = tempfile::tempdir().unwrap();
    let tree = dir.path().join("Xcode.app");
    touch(&tree.join("Contents/Info.plist"), "<plist/>");
    // Big enough to span several chunks, so the codec runs many times and the
    // chunks have to be concatenated in order.
    touch(
        &tree.join("Contents/Developer/Binary/big.bin"),
        &"x".repeat(300_000),
    );
    std::os::unix::fs::symlink("Info.plist", tree.join("Contents/Manifest.plist")).unwrap();

    let archive = dir.path().join("Xcode_27.1.xip");
    std::fs::write(&archive, xip_installer(&cpio_tree(&tree))).unwrap();

    let out = dir.path().join("out");
    std::fs::create_dir(&out).unwrap();
    let names = xip::extract(&archive, &out, |_, _| {}).unwrap();

    assert_eq!(read(&out.join("Xcode.app/Contents/Info.plist")), "<plist/>");
    assert_eq!(
        read(&out.join("Xcode.app/Contents/Developer/Binary/big.bin")).len(),
        300_000
    );
    assert!(is_symlink_to(
        &out.join("Xcode.app/Contents/Manifest.plist"),
        "Info.plist"
    ));
    assert!(
        names.iter().any(|n| n == "Xcode.app/Contents/Info.plist"),
        "{names:?}"
    );
}

/// The archive names a directory read-only and its members follow. Extraction
/// builds the tree as it streams, so a directory keeps its owner's write bit
/// while the members that live inside it are written.
#[test]
fn a_read_only_directory_yields_its_members() {
    let dir = tempfile::tempdir().unwrap();
    let tree = dir.path().join("Xcode.app");
    touch(&tree.join("Contents/Info.plist"), "<plist/>");
    touch(&tree.join("Contents/Developer/README"), "readme");
    std::fs::set_permissions(
        tree.join("Contents/Developer"),
        std::fs::Permissions::from_mode(0o555),
    )
    .unwrap();

    let archive = dir.path().join("Xcode.xip");
    std::fs::write(&archive, xip(&cpio_tree(&tree))).unwrap();
    let out = dir.path().join("out");
    std::fs::create_dir(&out).unwrap();
    let names = xip::extract(&archive, &out, |_, _| {}).unwrap();

    assert!(
        names
            .iter()
            .any(|n| n == "Xcode.app/Contents/Developer/README"),
        "{names:?}"
    );
    assert_eq!(
        read(&out.join("Xcode.app/Contents/Developer/README")),
        "readme"
    );
}

/// An archive can name one path twice under two inodes, and the first copy's
/// mode — SDK headers are read-only — refuses the write of the second, so a
/// file is made new.
#[test]
fn a_path_named_twice_is_written_twice() {
    let dir = tempfile::tempdir().unwrap();
    let tree = dir.path().join("Xcode.app");
    touch(&tree.join("Contents/Info.plist"), "<plist/>");
    std::fs::set_permissions(
        tree.join("Contents/Info.plist"),
        std::fs::Permissions::from_mode(0o444),
    )
    .unwrap();

    let archive = dir.path().join("Xcode.xip");
    std::fs::write(
        &archive,
        xip(&cpio_tree_named_twice(
            &tree,
            "Xcode.app/Contents/Info.plist",
            "second",
        )),
    )
    .unwrap();
    let out = dir.path().join("out");
    std::fs::create_dir(&out).unwrap();
    xip::extract(&archive, &out, |_, _| {}).unwrap();

    assert_eq!(read(&out.join("Xcode.app/Contents/Info.plist")), "second");
}

/// A member that repeats an inode with real bytes of its own is a file of its
/// own, written again, and its bytes are consumed either way: skipping them
/// leaves the next header mid-file, where the bytes are data and not a cpio
/// header.
#[test]
fn a_path_named_twice_is_written_once() {
    let dir = tempfile::tempdir().unwrap();
    let mut first = member("a/file", 0o100644, b"payload");
    first.ino = 5;
    first.nlink = 2;
    let mut second = member("a/file", 0o100644, b"payload");
    second.ino = 5;
    second.nlink = 2;
    let archive = dir.path().join("twice.xip");
    std::fs::write(
        &archive,
        xip(&cpio(&[
            member("a", 0o040755, b""),
            first,
            second,
            member("a/next", 0o100644, b"next"),
            trailer(),
        ])),
    )
    .unwrap();

    let out = dir.path().join("out");
    std::fs::create_dir(&out).unwrap();
    xip::extract(&archive, &out, |_, _| {}).unwrap();

    assert_eq!(read(&out.join("a/file")), "payload");
    assert_eq!(
        read(&out.join("a/next")),
        "next",
        "the repeated member's data is consumed, not parsed"
    );
}

#[test]
fn a_member_naming_a_path_outside_the_output_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let members = vec![member("../evil", 0o100644, b"payload"), trailer()];
    let archive = dir.path().join("evil.xip");
    std::fs::write(&archive, xip(&cpio(&members))).unwrap();

    let out = dir.path().join("out");
    std::fs::create_dir(&out).unwrap();
    let error = xip::extract(&archive, &out, |_, _| {})
        .unwrap_err()
        .to_string();
    assert!(error.contains("escapes the output directory"), "{error}");
    assert!(!dir.path().join("evil").exists());
}

#[test]
fn a_file_that_is_not_an_installer_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("out");
    std::fs::create_dir(&out).unwrap();

    let not_xar = dir.path().join("sdk.tar.gz");
    std::fs::write(&not_xar, b"\x1f\x8b\x08\x00 not a xip").unwrap();
    let error = xip::extract(&not_xar, &out, |_, _| {})
        .unwrap_err()
        .to_string();
    assert!(error.contains("missing the 'xar!' magic"), "{error}");

    // A table of contents that names no Content file is not an installer.
    let no_content = dir.path().join("empty.xip");
    std::fs::write(
        &no_content,
        xar(
            r#"<?xml version="1.0"?><xar><toc><file id="2"><name>Other</name></file></toc></xar>"#,
            b"payload",
        ),
    )
    .unwrap();
    let error = xip::extract(&no_content, &out, |_, _| {})
        .unwrap_err()
        .to_string();
    assert!(error.contains("no Content file"), "{error}");

    // A payload that is not a pbzx stream is refused the same way.
    let raw = dir.path().join("raw.xip");
    std::fs::write(&raw, xar(&content_toc(7), b"not pbzx!")).unwrap();
    let error = xip::extract(&raw, &out, |_, _| {}).unwrap_err().to_string();
    assert!(error.contains("not a pbzx stream"), "{error}");
}

#[tokio::test]
async fn a_slim_sdk_is_built_from_an_installer() {
    let dir = tempfile::tempdir().unwrap();
    if machine_can_build(dir.path()).is_none() {
        return;
    }
    let clang = fake_clang_headers(dir.path());

    let app = fake_xcode(dir.path());
    let xip_path = dir.path().join("Xcode.xip");
    std::fs::write(&xip_path, xip(&cpio_tree(&app))).unwrap();
    assert!(matches!(
        sdk::Input::detect(&xip_path).unwrap(),
        sdk::Input::Xip(_)
    ));

    let output = dir.path().join("out");
    let builder = sdk::Builder {
        input: sdk::Input::detect(&xip_path).unwrap(),
        output: output.clone(),
        mode: sdk::Mode::BuildSlim,
        overrides: overrides(&clang),
    };
    builder.build().await.unwrap();

    // The filtered developer tree, built from an archive and nothing else.
    let dev = output.join("Developer");
    assert_eq!(
        read(&dev.join("Toolchains/XcodeDefault.xctoolchain/usr/lib/swift/README.txt")),
        "swift libs"
    );
    assert!(dev
        .join("Platforms/iPhoneOS.platform/Developer/SDKs/iPhoneOS18.2.sdk/SDKSettings.plist")
        .is_file());
    assert!(
        !dev.join("Extra").exists(),
        "the filter is applied to archive paths too"
    );
    assert!(
        !dev.join("usr").exists(),
        "Xcode's own usr/bin is not part of an SDK"
    );
    assert!(
        !dev.join(
            "Toolchains/XcodeDefault.xctoolchain/usr/lib/swift/macosx/arm64/prebuilt-modules"
        )
        .exists(),
        "prebuilt modules are excluded"
    );

    // The unpacked app is staging, not part of a slim bundle.
    assert!(
        !output.join("DeveloperStage").exists(),
        "the staging directory is cleaned up"
    );
    assert!(!output.join("Xcode.app").exists());

    let built = sdk::DarwinSDK::new(&output).unwrap();
    assert_eq!(built.flavor, sdk::Flavor::Slim);
    assert!(built.is_up_to_date());
}

#[tokio::test]
async fn an_installer_cannot_update_an_installed_sdk() {
    let dir = tempfile::tempdir().unwrap();
    if machine_can_build(dir.path()).is_none() {
        return;
    }
    let clang = fake_clang_headers(dir.path());

    let app = fake_xcode(dir.path());
    let xip_path = dir.path().join("Xcode.xip");
    std::fs::write(&xip_path, xip(&cpio_tree(&app))).unwrap();

    let builder = sdk::Builder {
        input: sdk::Input::detect(&xip_path).unwrap(),
        output: dir.path().join("out"),
        mode: sdk::Mode::Update,
        overrides: overrides(&clang),
    };
    let error = builder.build().await.unwrap_err().to_string();
    assert_eq!(error, "Can't update with xip input");
}

/// An unpacked `.xip` and an unpacked `.app` must produce the same SDK.
#[tokio::test]
async fn a_normal_sdk_from_an_installer_keeps_the_app_it_unpacked() {
    let dir = tempfile::tempdir().unwrap();
    if machine_can_build(dir.path()).is_none() {
        return;
    }
    let clang = fake_clang_headers(dir.path());

    let app = fake_xcode(dir.path());
    let xip_path = dir.path().join("Xcode.xip");
    std::fs::write(&xip_path, xip(&cpio_tree(&app))).unwrap();

    let output = dir.path().join("normal");
    let builder = sdk::Builder {
        input: sdk::Input::detect(&xip_path).unwrap(),
        output: output.clone(),
        mode: sdk::Mode::BuildNormal,
        overrides: overrides(&clang),
    };
    builder.build().await.unwrap();

    // The app is the bundle's own, so it is kept and its files are linked once.
    assert!(output.join("Xcode.app/Contents/Info.plist").is_file());
    assert!(output
        .join("Xcode.app/Contents/Developer/Platforms/iPhoneOS.platform/Info.plist")
        .is_file());
    let linked =
        output.join("Developer/Toolchains/XcodeDefault.xctoolchain/usr/lib/swift/README.txt");
    assert_eq!(std::fs::metadata(&linked).unwrap().nlink(), 2);

    // The SDK's manifest is patched; Xcode's own copy is not.
    let manifest = plist::Value::from_reader(&mut std::io::Cursor::new(
        std::fs::read(output.join("Developer/Platforms/iPhoneOS.platform/Info.plist")).unwrap(),
    ))
    .unwrap();
    assert_eq!(
        manifest
            .as_dictionary()
            .unwrap()
            .dict("DefaultProperties")
            .unwrap()
            .str("ALTERNATE_LINKER"),
        Some("lld")
    );

    assert_eq!(
        sdk::DarwinSDK::new(&output).unwrap().flavor,
        sdk::Flavor::Normal
    );
}

/// Xcode's archive keeps a file's bytes with the first member of its inode;
/// the members that repeat it hold `NULLcanary` and zeros of the same length.
/// A wanted name whose bytes sit with a skipped member gets them from a
/// second read, and the names that share them stay one file.
#[test]
fn a_placeholder_member_takes_the_bytes_of_the_member_it_repeats() {
    let dir = tempfile::tempdir().unwrap();
    let placeholder = |len: usize| {
        let mut data = b"NULLcanary".to_vec();
        data.resize(len, 0);
        data
    };
    let at = |name: &str, ino: u64, data: &[u8]| {
        let mut m = member(name, 0o100444, data);
        m.ino = ino;
        m
    };
    let archive = dir.path().join("links.xip");
    std::fs::write(
        &archive,
        xip(&cpio(&[
            member("AppleTVOS", 0o040755, b""),
            at("AppleTVOS/types.h", 7, b"typedef int t;\n"),
            member("iPhoneOS", 0o040755, b""),
            at("iPhoneOS/types.h", 7, &placeholder(15)),
            at("iPhoneOS/again.h", 7, &placeholder(15)),
            at("iPhoneOS/own.h", 8, b"own bytes"),
            at("iPhoneOS/twin.h", 8, &placeholder(9)),
            at("iPhoneOS/next.h", 9, b"next"),
            trailer(),
        ])),
    )
    .unwrap();

    let out = dir.path().join("out");
    std::fs::create_dir(&out).unwrap();
    xip::extract_matching(&archive, &out, &|n| n.starts_with("iPhoneOS/"), |_, _| {}).unwrap();

    assert_eq!(
        read(&out.join("iPhoneOS/types.h")),
        "typedef int t;\n",
        "from the skipped member"
    );
    assert_eq!(read(&out.join("iPhoneOS/again.h")), "typedef int t;\n");
    assert!(
        !out.join("AppleTVOS/types.h").exists(),
        "the skipped member stays unwritten"
    );
    use std::os::unix::fs::MetadataExt;
    let ino = |p: &str| std::fs::metadata(out.join(p)).unwrap().ino();
    assert_eq!(
        ino("iPhoneOS/types.h"),
        ino("iPhoneOS/again.h"),
        "one file, two names"
    );
    assert_eq!(
        read(&out.join("iPhoneOS/twin.h")),
        "own bytes",
        "linked to a written member"
    );
    assert_eq!(ino("iPhoneOS/twin.h"), ino("iPhoneOS/own.h"));
    assert_eq!(read(&out.join("iPhoneOS/next.h")), "next");

    // A visitor hears a repeat of a member it was handed as that member, and
    // a repeat of one it was not handed as an error, never the placeholder.
    let mut heard = Vec::new();
    xip::visit_matching(
        &archive,
        &|n| n.starts_with("iPhoneOS/own") || n.ends_with("twin.h"),
        &mut |name, m| {
            heard.push(match m {
                xip::Member::Data(reader, _) => {
                    let mut text = String::new();
                    reader.read_to_string(&mut text).unwrap();
                    format!("{name}={text}")
                }
                xip::Member::Same(original) => format!("{name}->{original}"),
            });
            Ok(())
        },
    )
    .unwrap();
    assert_eq!(
        heard,
        [
            "iPhoneOS/own.h=own bytes",
            "iPhoneOS/twin.h->iPhoneOS/own.h"
        ]
    );
    let refused = xip::visit_matching(&archive, &|n| n == "iPhoneOS/types.h", &mut |_, _| Ok(()));
    assert!(
        refused.is_err(),
        "a placeholder is never handed over as bytes"
    );
}
