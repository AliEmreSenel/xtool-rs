//! The asset catalog compiler, from Apple's measured catalog bytes.
//!
//! xcodebuild compiles a target's `Assets.xcassets` into an `Assets.car`:
//! a BOMStore the device's CoreUI reads. This module writes that file from
//! the facts measured in Apple's own CoreUI-1007 catalogs — the `RATC`
//! header stamp, the `tmfk` key-format list, the FACETKEYS name table, the
//! APPEARANCEKEYS appearance ids, the RENDITIONS tree of fixed u16 slot
//! keys, the BITMAPKEYS bitmap index, and the payload stamps — on top of
//! [`crate::car`]'s measured container layout.
//!
//! The rendition key model, measured: KEYFORMAT lists the attribute ids a
//! store keys with (`[7, 1, 2, 17, 10, 14, 12, 19, 18]`); a rendition key
//! is one little-endian u16 per attribute, in that slot order. Attribute
//! 17 is the name identifier, 12 the scale, 7 the appearance. FACETKEYS
//! maps `name\0` to the key's attribute/value pairs, APPEARANCEKEYS maps
//! an appearance's name to its u16 id, and BITMAPKEYS packs
//! `scale-1 << 30 | identifier << 16` into a u32 that indexes the same
//! renditions — riding the entry's key word as that number's little-endian
//! bytes, so the first asset at 1x reads there as `0x100`.
//!
//! The CSIX header is measured on the 78 CSIX renditions of the
//! Xcode-built iOS app stores scanned: the magic, version 1, zeroes to
//! 0x24, and the image's own bytes riding at 0x24, a PNG's whole. Two
//! facts stay open, disclosed rather than hidden: Apple re-encodes some
//! payloads (a 220214-byte rendition carries a JPEG behind its PNG), and
//! Apple's writer's name-to-identifier hash is unmeasured, its ids read
//! by CoreUI from the CAR's own FACETKEYS, so this compiler interns ids
//! self-consistently (sorted names, 1-based).
//!
//! A build's catalogs merge into one store: the first catalog's asset
//! wins a name a later catalog carries too, the priority order Apple's
//! actool reads its `--compile` inputs in.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use plist::Dictionary;

use crate::car::{self, Record, StoreBuilder, TreeParams};
use crate::pack;
use crate::{Error, Result};

mod icons;

/// The attribute ids of a 1007 store, in slot order, measured from
/// Apple's `KEYFORMAT` block.
pub const KEYFORMAT_ATTRS: [u32; 9] = [7, 1, 2, 17, 10, 14, 12, 19, 18];
/// The slot one attribute occupies in a rendition key.
pub fn slot_of(attr: u32) -> usize {
    KEYFORMAT_ATTRS
        .iter()
        .position(|a| *a == attr)
        .unwrap_or(usize::MAX)
}

/// The name identifier attribute, the scale attribute, the appearance
/// attribute, and the pair of type attributes every measured facet
/// carries: attributes 1 and 2 carry 85 and 217 in every facet of the
/// Xcode-built iOS app stores measured — an image's and a color's alike.
pub const ATTR_IDENTIFIER: u32 = 17;
pub const ATTR_SCALE: u32 = 12;
pub const ATTR_APPEARANCE: u32 = 7;
pub const TYPE_ATTRS: [(u32, u16); 2] = [(1, 85), (2, 217)];

/// The appearances a 1007 store names, with the ids measured from Apple's
/// APPEARANCEKEYS tree, in tree order.
pub const APPEARANCES: [(&str, u16); 4] = [
    ("NSAppearanceNameAccessibilityDarkAqua", 6),
    ("NSAppearanceNameAccessibilitySystem", 3),
    ("NSAppearanceNameDarkAqua", 1),
    ("NSAppearanceNameSystem", 0),
];

/// One rendition: a key's attribute values and its payload bytes.
pub struct Rendition {
    pub appearance: u16,
    pub scale: u16,
    pub payload: Vec<u8>,
}

/// One named asset and its renditions.
pub struct Asset {
    pub name: String,
    pub renditions: Vec<Rendition>,
}

/// A compiled catalog: the store's bytes and the asset names it carries.
pub struct Compiled {
    pub car: Vec<u8>,
    pub names: Vec<String>,
}

/// A rendition key: the slot array as measured, little-endian u16 per slot.
pub fn rendition_key(appearance: u16, scale: u16, identifier: u16) -> Vec<u8> {
    let mut slots = [0u16; 9];
    slots[slot_of(ATTR_APPEARANCE)] = appearance;
    slots[slot_of(ATTR_SCALE)] = scale;
    slots[slot_of(ATTR_IDENTIFIER)] = identifier;
    slots.iter().flat_map(|s| s.to_le_bytes()).collect()
}

/// The BITMAPKEYS key for one rendition, packing scale and identifier.
pub fn bitmap_key(appearance: u16, scale: u16, identifier: u16) -> u32 {
    let _ = appearance;
    ((scale.saturating_sub(1) as u32 & 3) << 30) | ((identifier as u32 & 0x3fff) << 16)
}

/// The `RATC` header, stamped as measured: version 1007, the CoreUI banner
/// at 0x14, the writer's banner at 148, and the tail fields 2, 1, 1.
pub fn car_header() -> Vec<u8> {
    let mut h = vec![0u8; 436];
    h[..4].copy_from_slice(b"RATC");
    for (at, v) in [(4, 1007u32), (8, 17), (12, 0), (16, 4)] {
        h[at..at + 4].copy_from_slice(&v.to_le_bytes());
    }
    copy_str(&mut h, 0x14, "@(#PROGRAM:CoreUI  PROJECT:CoreUI-1007 [LAR]");
    copy_str(
        &mut h,
        148,
        "Xcode 27.1 (27A9272) via AssetCatalogAgent-AssetRuntime",
    );
    for (at, v) in [(424, 2u32), (428, 1), (432, 1)] {
        h[at..at + 4].copy_from_slice(&v.to_le_bytes());
    }
    h
}

/// The `META` block, 1028 bytes: the deployment version at 260, the
/// platform at 516, and the CoreThemeDefinition banner at 772.
pub fn meta(platform: &str, min_os: &str) -> Vec<u8> {
    let mut m = vec![0u8; 1028];
    m[..4].copy_from_slice(b"META");
    copy_str(&mut m, 260, min_os);
    copy_str(&mut m, 516, platform);
    copy_str(
        &mut m,
        772,
        "@(#PROGRAM:CoreThemeDefinition  PROJECT:CoreThemeDefinition-664 [LAR] [IOS-2846][LAR] AppleJPEG[1][32]  CMPhoto[1][218]] [IR-115(sw)]",
    );
    m
}

/// The `tmfk` key-format block, byte for byte as measured.
pub fn keyformat() -> Vec<u8> {
    let mut k = Vec::with_capacity(48);
    k.extend_from_slice(b"tmfk");
    k.extend_from_slice(&0u32.to_le_bytes());
    k.extend_from_slice(&(KEYFORMAT_ATTRS.len() as u32).to_le_bytes());
    for attr in KEYFORMAT_ATTRS {
        k.extend_from_slice(&attr.to_le_bytes());
    }
    k
}

/// The ISTC payload of a color rendition: the 260-byte layout measured —
/// the schema at 36, the asset name at 40, the metric fields from 168,
/// the `RLOC` stamp at 212, and the tail bytes of Apple's own payload.
pub fn istc_color(name: &str) -> Vec<u8> {
    let mut p = vec![0u8; 260];
    p[..4].copy_from_slice(b"ISTC");
    p[4..8].copy_from_slice(&1u32.to_le_bytes());
    p[36..40].copy_from_slice(&1009u32.to_le_bytes());
    copy_str(&mut p, 40, name);
    for (at, v) in [
        (168, 28u32),
        (172, 1),
        (176, 0),
        (180, 48),
        (184, 1004),
        (188, 8),
        (192, 0),
        (196, 0),
        (200, 1006),
        (204, 4),
    ] {
        p[at..at + 4].copy_from_slice(&v.to_le_bytes());
    }
    p[212..216].copy_from_slice(b"RLOC");
    for (at, v) in [(216, 1u32), (220, 4), (224, 4)] {
        p[at..at + 4].copy_from_slice(&v.to_le_bytes());
    }
    p[255] = 0xa0;
    p[256..260].copy_from_slice(&[0x99, 0x99, 0xb9, 0x3f]);
    p
}

/// The payload of an image rendition: the measured CSIX header — the
/// magic, version 1, and zeroes to 0x24 — with the image riding behind it
/// whole. The 78 CSIX renditions of the Xcode-built iOS app stores carry
/// exactly this header and the input's PNG bytes at 0x24.
pub fn csix_image(png: &[u8]) -> Vec<u8> {
    let mut p = Vec::with_capacity(36 + png.len());
    p.extend_from_slice(b"CSIX");
    p.extend_from_slice(&1u32.to_le_bytes());
    p.extend_from_slice(&[0u8; 28]);
    p.extend_from_slice(png);
    p
}

/// The BITMAPKEYS list one key carries: the rendition count, the first
/// rendition's value slot, and the appearance fields, as measured.
pub fn bitmap_list(count: u32, first_value_slot: u32) -> Vec<u8> {
    let mut v = Vec::with_capacity(52);
    for word in [count, 0, first_value_slot, 9] {
        v.extend_from_slice(&word.to_le_bytes());
    }
    for word in [
        u32::MAX,
        u32::MAX,
        u32::MAX,
        u32::MAX,
        u32::MAX,
        1,
        1,
        2,
        1,
        u32::MAX,
    ] {
        v.extend_from_slice(&word.to_le_bytes());
    }
    v
}

/// The FACETKEYS value: the key's attribute/value pairs, little-endian,
/// under the measured two-word header.
pub fn facet_value(identifier: u16) -> Vec<u8> {
    let pairs: Vec<(u32, u16)> = TYPE_ATTRS
        .iter()
        .map(|(a, v)| (*a, *v))
        .chain(std::iter::once((ATTR_IDENTIFIER, identifier)))
        .collect();
    let mut v = Vec::with_capacity(6 + 4 * pairs.len());
    v.extend_from_slice(&0u16.to_le_bytes());
    v.extend_from_slice(&0u16.to_le_bytes());
    v.extend_from_slice(&(pairs.len() as u16).to_le_bytes());
    for (attr, value) in pairs {
        v.extend_from_slice(&(attr as u16).to_le_bytes());
        v.extend_from_slice(&value.to_le_bytes());
    }
    v
}

/// Build a store from compiled assets: every tree, slot and stamp, in the
/// slot and name order measured from Apple's catalogs.
pub fn build_store(assets: &[Asset], platform: &str, min_os: &str) -> Result<Vec<u8>> {
    if assets.is_empty() {
        return Err(Error::msg("an asset catalog carries no assets"));
    }
    let mut names: Vec<&str> = assets.iter().map(|a| a.name.as_str()).collect();
    names.sort_unstable();
    names.dedup();
    let id_of = |name: &str| -> u16 { names.binary_search(&name).unwrap_or(0) as u16 + 1 };

    // RENDITIONS: every rendition, keyed and sorted by its key bytes.
    // (key bytes, payload, (appearance, scale))
    type Keyed = (Vec<u8>, Vec<u8>, (u16, u16));
    let mut renditions: Vec<Keyed> = Vec::new();
    for asset in assets {
        let id = id_of(&asset.name);
        for r in &asset.renditions {
            renditions.push((
                rendition_key(r.appearance, r.scale, id),
                r.payload.clone(),
                (r.appearance, r.scale),
            ));
        }
    }
    renditions.sort_by(|a, b| a.0.cmp(&b.0));

    let mut sb = StoreBuilder::new();
    let mut header = car_header();
    header[16..20].copy_from_slice(&(renditions.len() as u32).to_le_bytes());
    sb.add(&header);
    let rend: Vec<Record> = renditions.iter().map(|(k, v, _)| Record(k, v)).collect();
    let rend_params = TreeParams {
        node_size: 4096,
        flags: 0,
        key_len: 18,
    };
    let renditions_header = car::add_tree(&mut sb, "RENDITIONS", rend_params, &rend)?;
    // The first rendition's value slot, where the BITMAPKEYS list points.
    let leaves = car::leaf_starts(rend_params, &rend).len();

    // FACETKEYS: one record per asset: name + NUL, the key's pairs.
    let facets: Vec<(Vec<u8>, Vec<u8>)> = names
        .iter()
        .map(|name| {
            let mut key = name.as_bytes().to_vec();
            key.push(0);
            (key, facet_value(id_of(name)))
        })
        .collect();
    let facet_refs: Vec<Record> = facets.iter().map(|(k, v)| Record(k, v)).collect();
    let facet_len = facets.iter().map(|(k, _)| k.len()).max().unwrap_or(1) as i32;
    car::add_tree(
        &mut sb,
        "FACETKEYS",
        TreeParams {
            node_size: 4096,
            flags: 0,
            key_len: facet_len,
        },
        &facet_refs,
    )?;
    // APPEARANCEKEYS: the measured names, the measured ids.
    let app_ids: Vec<[u8; 2]> = APPEARANCES.iter().map(|(_, id)| id.to_le_bytes()).collect();
    let app: Vec<Record> = APPEARANCES
        .iter()
        .zip(&app_ids)
        .map(|((name, _), bytes)| Record(name.as_bytes(), bytes))
        .collect();
    car::add_tree(
        &mut sb,
        "APPEARANCEKEYS",
        TreeParams {
            node_size: 4096,
            flags: 0,
            key_len: -1,
        },
        &app,
    )?;
    sb.add(&keyformat());
    sb.name("KEYFORMAT", sb.next_slot() - 1);
    sb.add(&meta(platform, min_os));
    sb.name("EXTENDED_METADATA", sb.next_slot() - 1);
    // BITMAPKEYS: one key per scale, pointing at the renditions.
    let mut bitmaps: Vec<(u32, Vec<u8>)> = Vec::new();
    let mut seen: Vec<u32> = Vec::new();
    for (_, _, (appearance, scale)) in &renditions {
        // The identifier is the asset's, recovered from the key's slot.
        let _ = appearance;
        let _ = scale;
    }
    for asset in assets {
        let id = id_of(&asset.name);
        for r in &asset.renditions {
            let key = bitmap_key(r.appearance, r.scale, id);
            if seen.contains(&key) {
                continue;
            }
            seen.push(key);
            let count = renditions
                .iter()
                .filter(|(_, _, (a, s))| bitmap_key(*a, *s, id) == key)
                .count() as u32;
            let first = renditions
                .iter()
                .position(|(_, _, (a, s))| bitmap_key(*a, *s, id) == key)
                .unwrap_or(0) as u32;
            bitmaps.push((
                key,
                bitmap_list(count, renditions_header + 1 + leaves as u32 + 2 * first + 1),
            ));
        }
    }
    bitmaps.sort_by_key(|(key, _)| key.to_le_bytes());
    let bm_keys: Vec<[u8; 4]> = bitmaps.iter().map(|(k, _)| k.to_le_bytes()).collect();
    let bm: Vec<Record> = bm_keys
        .iter()
        .zip(&bitmaps)
        .map(|(k, (_, v))| Record(k, v))
        .collect();
    car::add_tree(
        &mut sb,
        "BITMAPKEYS",
        TreeParams {
            node_size: 1024,
            flags: 1,
            key_len: 0,
        },
        &bm,
    )?;
    sb.name("CARHEADER", 1);
    Ok(sb.finish())
}

/// The assets of a catalog: one per `*.appiconset`, `*.colorset` and
/// `*.imageset` directory, with the renditions its `Contents.json` names.
pub fn walk(dir: &Path) -> Result<Vec<Asset>> {
    let mut assets = Vec::new();
    let entries = std::fs::read_dir(dir)
        .map_err(|e| Error::msg(format!("cannot read {}: {e}", dir.display())))?;
    let mut dirs: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .filter(|p| {
            let n = p.to_string_lossy();
            n.ends_with(".appiconset") || n.ends_with(".colorset") || n.ends_with(".imageset")
        })
        .collect();
    dirs.sort();
    for dir in dirs {
        let name = dir
            .file_stem()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        let contents: PathBuf = dir.join("Contents.json");
        let text = std::fs::read_to_string(&contents)
            .map_err(|e| Error::msg(format!("cannot read {}: {e}", contents.display())))?;
        let json: serde_json::Value = serde_json::from_str(&text)
            .map_err(|e| Error::msg(format!("{} is not JSON: {e}", contents.display())))?;
        let is_color = dir.to_string_lossy().ends_with(".colorset");
        let list = if is_color {
            json.get("colors").and_then(|v| v.as_array()).cloned()
        } else {
            json.get("images").and_then(|v| v.as_array()).cloned()
        }
        .unwrap_or_default();
        let mut renditions = Vec::new();
        for item in list {
            let appearance = item
                .get("appearances")
                .and_then(|v| v.get(0))
                .and_then(|v| v.get("name"))
                .and_then(|v| v.as_str())
                .map_or(0, appearance_id);
            let scale = item
                .get("scale")
                .and_then(|v| v.as_str())
                .map(parse_scale)
                .unwrap_or(1);
            let payload = if is_color {
                istc_color(&name)
            } else {
                match item.get("filename").and_then(|v| v.as_str()) {
                    Some(file) => {
                        let path = dir.join(file);
                        match std::fs::read(&path) {
                            Ok(png) => csix_image(&png),
                            Err(_) => continue,
                        }
                    }
                    None => continue,
                }
            };
            renditions.push(Rendition {
                appearance,
                scale,
                payload,
            });
        }
        if !renditions.is_empty() {
            assets.push(Asset { name, renditions });
        }
    }
    Ok(assets)
}

/// The id of one appearance name, from the measured table; a name the
/// table does not carry rides the default appearance.
pub fn appearance_id(name: &str) -> u16 {
    let want = format!("NSAppearanceName{}", cap(name));
    APPEARANCES
        .iter()
        .find(|(n, _)| *n == want)
        .map(|(_, id)| *id)
        .unwrap_or(0)
}

fn cap(name: &str) -> String {
    let mut out = String::new();
    for word in name.split('-') {
        let mut chars = word.chars();
        if let Some(c) = chars.next() {
            out.extend(c.to_uppercase());
            out.push_str(chars.as_str());
        }
    }
    out
}

/// A Contents.json scale: "2x" is 2; a missing scale is 1.
pub fn parse_scale(scale: &str) -> u16 {
    scale.trim_end_matches('x').parse().unwrap_or(1)
}

/// Compile a catalog directory into a store.
pub fn compile_catalog(dir: &Path, platform: &str, min_os: &str) -> Result<Compiled> {
    let assets = walk(dir)?;
    let car = build_store(&assets, platform, min_os)?;
    let names = assets.iter().map(|a| a.name.clone()).collect();
    Ok(Compiled { car, names })
}

/// Answer an `actool` invocation: compile the named catalogs into the
/// `--compile` store, and write the Info.plist fragment the build merges.
pub fn run(args: &[String]) -> Result<()> {
    let out = value(args, "--compile").ok_or_else(|| Error::msg("actool needs --compile"))?;
    let inputs: Vec<&Path> = args
        .iter()
        .filter(|a| a.ends_with(".xcassets"))
        .map(Path::new)
        .collect();
    if inputs.is_empty() {
        return Err(Error::msg("actool needs an .xcassets input"));
    }
    let platform = value(args, "--platform").unwrap_or("iphoneos");
    let min_os = value(args, "--minimum-deployment-target").unwrap_or("17.0");
    // A build's catalogs merge into one store: the first catalog's asset
    // wins a name a later catalog carries too, the priority order Apple's
    // actool reads its --compile inputs in. Compiling each catalog to its
    // own store and keeping the last would leave the earlier assets' code
    // reading names the store lost.
    let mut assets: Vec<Asset> = Vec::new();
    for input in &inputs {
        for asset in walk(input)? {
            if !assets.iter().any(|a| a.name == asset.name) {
                assets.push(asset);
            }
        }
    }
    let mut names: Vec<String> = assets.iter().map(|a| a.name.clone()).collect();
    names.sort();
    names.dedup();
    let car = build_store(&assets, platform, min_os)?;
    // A --compile path that is an existing directory is Swift Build's
    // shape: the CompileAssetCatalogVariant job pre-creates the thinned
    // output directory, and Apple's actool writes the store inside it as
    // Assets.car. A path naming a file — a build that compiles straight
    // into the bundle — writes the file.
    let dir = Path::new(out);
    let file = if dir.is_dir() {
        dir.join("Assets.car")
    } else {
        dir.to_path_buf()
    };
    std::fs::write(&file, &car)
        .map_err(|e| Error::msg(format!("cannot write {}: {e}", file.display())))?;
    if let Some(icon) =
        value(args, "--app-icon").and_then(|name| assets.iter().find(|a| a.name == name))
    {
        icons::emit(file.parent().unwrap_or(Path::new(".")), icon)?;
    }
    if let Some(path) = value(args, "--output-partial-info-plist") {
        write_partial_plist(Path::new(path), args, &names)?;
    }
    // Swift Build's engine reads the dependency file after the compile:
    // its absence fails the job with "unable to open dependencies file".
    if let Some(path) = value(args, "--export-dependency-info") {
        write_dependency_info(Path::new(path), &file, &inputs)?;
    }
    // The code target's compile lists the Swift asset symbols as an input,
    // and the file's absence fails SwiftCompile with "error opening input
    // file" - a package build died at its catalog for it.
    // Swift Build passes --generate-swift-asset-symbols with
    // $(DERIVED_SOURCES_DIR)/GeneratedAssetSymbols.swift. A package's
    // resources ride `.module`, the accessor its resource_bundle_accessor
    // defines - the store of a SwiftPM build is built under Products; a
    // target compiled straight into an app reads `.main`.
    if let Some(path) = value(args, "--generate-swift-asset-symbols") {
        let bundle = if Path::new(out)
            .ancestors()
            .any(|a| a.file_name().is_some_and(|n| n == "Products"))
        {
            "module"
        } else {
            "main"
        };
        write_asset_symbols(Path::new(path), &inputs, bundle, &file)?;
    }
    Ok(())
}

/// The dependency file's record opcodes, measured in llbuild's parser
/// (DependencyInfoParser.cpp): a sequence of opcode bytes with C-string
/// operands, the version record first and once, the file ending at a
/// null byte. A text rule fails the reader — "missing null terminator"
/// — which is what killed a package build at its
/// catalog.
const DEP_VERSION: u8 = 0x00;
const DEP_INPUT: u8 = 0x10;
const DEP_OUTPUT: u8 = 0x40;

/// The dependency file: the listing Swift Build's engine loads after the
/// compile, in the binary format its parser reads. The producer's version
/// rides the first record; the store inside the `--compile` directory is
/// the output; every file of the input catalogs is an input.
fn write_dependency_info(path: &Path, car: &Path, inputs: &[&Path]) -> Result<()> {
    let mut files: Vec<PathBuf> = Vec::new();
    for input in inputs {
        list_files(input, &mut files)?;
    }
    files.sort();
    let mut out: Vec<u8> = Vec::new();
    let mut record = |opcode: u8, operand: &Path| {
        out.push(opcode);
        out.extend_from_slice(operand.as_os_str().as_encoded_bytes());
        out.push(0);
    };
    record(DEP_VERSION, Path::new("actool-xtool-1.0"));
    record(DEP_OUTPUT, car);
    for f in &files {
        record(DEP_INPUT, f);
    }
    std::fs::write(path, out)
        .map_err(|e| Error::msg(format!("cannot write {}: {e}", path.display())))
}

/// Every file under a directory, for the dependency rule.
fn list_files(dir: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
    let entries = std::fs::read_dir(dir)
        .map_err(|e| Error::msg(format!("cannot read {}: {e}", dir.display())))?;
    for entry in entries {
        let path = entry?.path();
        if path.is_dir() {
            list_files(&path, out)?;
        } else {
            out.push(path);
        }
    }
    Ok(())
}

/// Write Xcode's `GeneratedAssetSymbols.swift` at the path the build
/// names: one static member per image of the catalogs. The member's name
/// camel-cases the asset's own name, the image folder's, and a variant
/// suffix folded away; the lookup name keeps the folders marked "provides
/// namespace" in front of the asset's own name and nests the member behind
/// a struct for each - the plain folders organize the catalog and stay out
/// of the name `UIImage(named:)` reads. Colorsets name no member: one app's
/// catalogs carry none, and no code reads one. A catalog with no images
/// still leaves the file: the build lists it as a compile input, and its
/// absence fails the compile.
pub fn write_asset_symbols(
    path: &Path,
    catalogs: &[impl AsRef<Path>],
    bundle: &str,
    store: &Path,
) -> Result<()> {
    let text = swift_asset_symbols(catalogs, bundle);
    let write = |path: &Path| -> Result<()> {
        std::fs::create_dir_all(
            path.parent()
                .ok_or_else(|| Error::msg("the generated symbols have no directory"))?,
        )?;
        std::fs::write(path, &text)
            .map_err(|e| Error::msg(format!("cannot write {}: {e}", path.display())))
    };
    write(path)?;
    // A package's resources build in the bundle target, whose store lands
    // at .../Products/<variant>/<Module>_<Module>.bundle (measured: the
    // chain's actool jobs write there). The code target's compile lists
    // the file in its own DerivedSources, at the sibling layout
    // .../Intermediates.noindex/<Module>.build/<variant>/<Module>-t.build/
    // DerivedSources, the module the bundle product's name before the
    // first underscore - measured on a package's layout, the pattern
    // every SwiftPM resource bundle carries. Its absence fails the
    // compile with "error opening input file".
    if let Some(bundle) = store.parent() {
        // Only a SwiftPM resource bundle names a code target beside it: a
        // project's store rides inside the .app, whose tree names no such
        // target, and no copy belongs there.
        let named_bundle = bundle
            .file_name()
            .is_some_and(|n| n.to_string_lossy().ends_with(".bundle"));
        let module = bundle
            .file_stem()
            .map(|s| {
                s.to_string_lossy()
                    .split('_')
                    .next()
                    .unwrap_or("")
                    .to_owned()
            })
            .unwrap_or_default();
        let variant = bundle.parent().and_then(|p| p.file_name());
        let out = bundle
            .parent()
            .and_then(|p| p.parent())
            .and_then(|p| p.parent());
        if named_bundle && !module.is_empty() {
            if let (Some(variant), Some(out)) = (variant, out) {
                let code = out
                    .join("Intermediates.noindex")
                    .join(format!("{module}.build"))
                    .join(variant)
                    .join(format!("{module}-t.build"))
                    .join("DerivedSources/GeneratedAssetSymbols.swift");
                // The dir is made here: the code target's compile job,
                // which lists the file, stands it only after this store
                // job - measured on the chain, where 16 of 18 packages'
                // dirs are absent when actool runs.
                write(&code)?;
            }
        }
    }
    Ok(())
}

/// The Swift of the generated asset symbols: the UIImage members Xcode
/// writes ungated and the SwiftUI ones gated to where `ImageResource`
/// exists, the image lookup riding the accessors' bundle - `.main` for a
/// target built into an app, `.module` for a package's resources.
pub fn swift_asset_symbols(catalogs: &[impl AsRef<Path>], bundle: &str) -> String {
    let mut images: BTreeMap<(String, String), String> = BTreeMap::new();
    for catalog in catalogs {
        // A namespace folder's type nesting the member, and its name in
        // front of the lookup name. Plain folders organize the catalog
        // and stay out of both.
        let mut stack = vec![(catalog.as_ref().to_path_buf(), Vec::new(), Vec::new())];
        while let Some((dir, types, lookup)) = stack.pop() {
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            let mut dirs: Vec<PathBuf> = entries
                .filter_map(|entry| entry.ok().map(|entry| entry.path()))
                .filter(|entry| entry.is_dir())
                .collect();
            dirs.sort();
            for entry in dirs {
                let name = entry
                    .file_name()
                    .and_then(|name| name.to_str())
                    .unwrap_or_default()
                    .to_owned();
                let stem = name
                    .strip_suffix(".imageset")
                    .or_else(|| name.strip_suffix(".symbolset"));
                if let Some(stem) = stem {
                    let mut path = lookup.clone();
                    path.push(stem.to_owned());
                    images
                        .entry((types.join("."), asset_symbol_name(stem)))
                        .or_insert_with(|| path.join("/"));
                } else if !name.ends_with(".xcassets") {
                    let mut types = types.clone();
                    let mut lookup = lookup.clone();
                    if folder_provides_namespace(&entry) {
                        types.push(namespace_type(&name));
                        lookup.push(name);
                    }
                    stack.push((entry, types, lookup));
                }
            }
        }
    }
    let mut out = String::from("import SwiftUI\nimport UIKit\n\n");
    emit_symbols(
        &mut out,
        "UIImage",
        "",
        &|id, runtime| {
            format!("    static var {id}: UIImage {{ UIImage(named: \"{runtime}\")! }}\n")
        },
        &images,
    );
    out.push('\n');
    emit_symbols(
        &mut out,
        "ImageResource",
        "@available(iOS 17.0, macOS 14.0, tvOS 17.0, watchOS 10.0, visionOS 1.0, *)\n",
        &|id, runtime| {
            format!(
                "    static var {id}: ImageResource {{ \
                 ImageResource(name: \"{runtime}\", bundle: .{bundle}) }}\n"
            )
        },
        &images,
    );
    out
}

/// The last word of an asset's path: a symbol name's directory prefix is
/// part of the lookup, not of the member's name.
fn symbol_leaf(name: &str) -> &str {
    name.rsplit('/').next().unwrap_or(name)
}

/// SF Symbols names the variants of one symbol by a trailing word; Xcode's
/// asset symbols fold the variants onto the symbol's own name, the way
/// `usernames-48-color` names `usernames48`.
fn symbol_variant_leaf(name: &str) -> &str {
    // A symbol's own name may end in the word; only a variant's fold it.
    if split_words(name).len() < 2 {
        return name;
    }
    for suffix in ["-color", "-mono", "-hierarchical", "-palette"] {
        if let Some(base) = name.strip_suffix(suffix) {
            if !base.is_empty() {
                return base;
            }
        }
    }
    name
}

/// The name Xcode gives a namespace folder: its words, each opening with a
/// capital, the way `AppIconPreview` opens a member.
fn namespace_type(name: &str) -> String {
    split_words(name)
        .into_iter()
        .map(|word| {
            let mut letters = word.chars();
            match letters.next() {
                Some(first) => first.to_uppercase().collect::<String>() + letters.as_str(),
                None => String::new(),
            }
        })
        .collect()
}

/// A name split at everything that is not a letter or a digit, a word that
/// repeats the one before it dropped.
fn split_words(name: &str) -> Vec<&str> {
    let mut words: Vec<&str> = Vec::new();
    for word in name.split(|c: char| !c.is_ascii_alphanumeric()) {
        if word.is_empty()
            || words
                .last()
                .is_some_and(|last| last.eq_ignore_ascii_case(word))
        {
            continue;
        }
        words.push(word);
    }
    words
}

/// The Swift identifier Xcode gives an image: its name camel-cased with the
/// leading word lowered. A leading word written all in capitals is lowered
/// whole, the way `PIN_megaphone` names `pinMegaphone` while `NavBarBack`
/// keeps its inner capitals.
pub fn asset_symbol_name(path: &str) -> String {
    let words = split_words(symbol_leaf(path));
    let folded = words.join("-");
    let words = symbol_variant_leaf(&folded);
    let words = split_words(words);
    let mut out = String::new();
    for (index, word) in words.iter().enumerate() {
        let mut letters = word.chars();
        let first = letters.next().unwrap_or('_');
        if index == 0 {
            if word.chars().all(|c| !c.is_lowercase()) {
                out.push_str(&word.to_lowercase());
            } else {
                out.extend(first.to_lowercase());
                out.push_str(letters.as_str());
            }
        } else {
            out.extend(first.to_uppercase());
            out.push_str(letters.as_str());
        }
    }
    if out.is_empty() {
        out.push('_');
    } else if out.starts_with(|c: char| c.is_ascii_digit()) {
        out.insert(0, '_');
    }
    if SWIFT_KEYWORDS.binary_search(&&*out).is_ok() {
        out = format!("`{out}`");
    }
    out
}

/// Write one type's asset symbols: the images at the catalogs' root as
/// members of the type, and the images of a namespaced folder behind a
/// struct named for the folder, the way Xcode spells the member
/// `ImageResource.AppIconPreview.default`.
fn emit_symbols(
    out: &mut String,
    ty: &str,
    availability: &str,
    access: &dyn Fn(&str, &str) -> String,
    images: &BTreeMap<(String, String), String>,
) {
    let members = |ns: &str| -> String {
        images
            .iter()
            .filter(|((path, _), _)| path.as_str() == ns)
            .map(|((_, ident), runtime)| access(ident, runtime))
            .collect()
    };
    // A struct for every namespace folder, nested to the path's depth.
    let mut structs: BTreeSet<(String, String)> = BTreeSet::new();
    for (ns, _) in images.keys() {
        let mut parent = String::new();
        for part in ns.split('.').filter(|part| !part.is_empty()) {
            structs.insert((parent.clone(), part.to_owned()));
            if !parent.is_empty() {
                parent.push('.');
            }
            parent.push_str(part);
        }
    }
    out.push_str(availability);
    out.push_str(&format!("internal extension {ty} {{\n"));
    out.push_str(&members(""));
    for (parent, name) in &structs {
        if parent.is_empty() {
            out.push_str(&format!("    struct {name} {{}}\n"));
        }
    }
    out.push_str("}\n");
    for (parent, name) in &structs {
        if parent.is_empty() {
            continue;
        }
        out.push_str(availability);
        out.push_str(&format!(
            "internal extension {ty}.{parent} {{\n    struct {name} {{}}\n}}\n"
        ));
    }
    let mut paths: BTreeSet<&String> = BTreeSet::new();
    for (ns, _) in images.keys() {
        if !ns.is_empty() {
            paths.insert(ns);
        }
    }
    for ns in paths {
        out.push_str(availability);
        out.push_str(&format!(
            "internal extension {ty}.{ns} {{\n{}}}\n",
            members(ns)
        ));
    }
}

/// Swift's keywords, sorted; a symbol that spells one is written in
/// backticks, the way Xcode writes it.
const SWIFT_KEYWORDS: &[&str] = &[
    "Any",
    "Self",
    "as",
    "break",
    "case",
    "catch",
    "class",
    "continue",
    "convenience",
    "default",
    "defer",
    "deinit",
    "do",
    "else",
    "enum",
    "extension",
    "fallthrough",
    "false",
    "fileprivate",
    "for",
    "func",
    "guard",
    "if",
    "import",
    "in",
    "init",
    "inout",
    "internal",
    "is",
    "let",
    "nil",
    "open",
    "operator",
    "private",
    "protocol",
    "public",
    "repeat",
    "required",
    "rethrows",
    "return",
    "self",
    "static",
    "struct",
    "subscript",
    "super",
    "switch",
    "throw",
    "throws",
    "true",
    "try",
    "var",
    "where",
    "while",
];

/// A catalog folder's "provides namespace" checkbox, read from its
/// `Contents.json`: the flag puts the folder's name in front of the lookup
/// name `UIImage(named:)` reads, where a plain folder only shapes the symbol.
fn folder_provides_namespace(dir: &Path) -> bool {
    let Ok(text) = std::fs::read_to_string(dir.join("Contents.json")) else {
        return false;
    };
    serde_json::from_str::<serde_json::Value>(&text)
        .ok()
        .and_then(|value| value["properties"]["provides-namespace"].as_bool())
        == Some(true)
}

/// The Info.plist fragment: the icon keys, when the build names an app
/// icon the catalog carries.
pub fn write_partial_plist(path: &Path, args: &[String], names: &[String]) -> Result<()> {
    let mut d = Dictionary::new();
    if let Some(icon) = value(args, "--app-icon").filter(|n| names.iter().any(|a| a == *n)) {
        d = icons::plist(icon);
    }
    let file = std::fs::File::create(path)
        .map_err(|e| Error::msg(format!("cannot write {}: {e}", path.display())))?;
    plist::Value::Dictionary(d)
        .to_writer_xml(file)
        .map_err(|e| Error::msg(format!("cannot write {}: {e}", path.display())))
}

/// The bundle's icon keys, for a build that compiles a catalog itself:
/// the named asset, when the catalog carries it.
pub fn icon_keys(d: &mut Dictionary, icon: &str, names: &[String]) {
    if names.iter().any(|a| a == icon) {
        pack::icon_keys(d, icon, icon);
    }
}

fn value<'a>(args: &'a [String], flag: &str) -> Option<&'a str> {
    args.iter()
        .position(|arg| arg == flag)
        .and_then(|index| args.get(index + 1))
        .map(String::as_str)
}

fn copy_str(buf: &mut [u8], at: usize, text: &str) {
    buf[at..at + text.len()].copy_from_slice(text.as_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A PNG's bytes, as compact as a store payload gets.
    const PNG: &[u8] = b"\x89PNG fake";
    use crate::car::Bom;

    fn temp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("xtool-actool-{name}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp");
        dir
    }

    fn icon_catalog(dir: &Path) {
        let set = dir.join("Assets.xcassets").join("AppIcon.appiconset");
        std::fs::create_dir_all(&set).expect("set");
        std::fs::write(
            dir.join("Assets.xcassets").join("Contents.json"),
            r#"{"info":{"author":"xcode","version":1}}"#,
        )
        .expect("json");
        std::fs::write(
            set.join("Contents.json"),
            r#"{"images":[{"filename":"AppIcon.png","idiom":"universal","platform":"ios","size":"1024x1024"}],"info":{"author":"xcode","version":1}}"#,
        )
        .expect("json");
        let mut image = Vec::new();
        let mut encoder = png::Encoder::new(&mut image, 2, 2);
        encoder.set_color(png::ColorType::Rgb);
        encoder
            .write_header()
            .unwrap()
            .write_image_data(&[12, 34, 56, 12, 34, 56, 12, 34, 56, 12, 34, 56])
            .unwrap();
        std::fs::write(set.join("AppIcon.png"), image).expect("png");
    }

    #[test]
    fn every_catalog_of_a_build_compiles_into_one_store() {
        let dir = temp("merge");
        let one = dir.join("A.xcassets");
        let two = dir.join("B.xcassets");
        for (catalog, sets) in [(&one, ["Shared", "First"]), (&two, ["Shared", "Second"])] {
            std::fs::create_dir_all(catalog).expect("catalog");
            std::fs::write(
                catalog.join("Contents.json"),
                r#"{"info":{"author":"xcode","version":1}}"#,
            )
            .expect("json");
            for set in sets {
                let set = catalog.join(format!("{set}.imageset"));
                std::fs::create_dir_all(&set).expect("set");
                std::fs::write(
                    set.join("Contents.json"),
                    r#"{"images":[{"filename":"p.png","idiom":"universal","scale":"1x"}],"info":{"author":"xcode","version":1}}"#,
                )
                .expect("json");
                // The payload's first byte marks the catalog the asset
                // was read from: the merge keeps the first catalog's.
                let marker = if catalog == &one { b'A' } else { b'B' };
                std::fs::write(set.join("p.png"), [marker, b'P', b'N', b'G']).expect("png");
            }
        }
        let out = dir.join("Assets.car");
        run(&[
            "--compile".to_owned(),
            out.display().to_string(),
            one.display().to_string(),
            two.display().to_string(),
        ])
        .expect("both catalogs compile into one store");
        let bytes = std::fs::read(&out).expect("the store");
        let bom = Bom::parse(&bytes).expect("the store reads");
        // Every asset of both catalogs is in the store: no catalog's
        // store overwrote the last.
        let facets: Vec<Vec<u8>> = bom
            .records("FACETKEYS", true)
            .unwrap()
            .into_iter()
            .map(|(k, _)| k.to_vec())
            .collect();
        for name in ["First", "Second", "Shared"] {
            let mut key = name.as_bytes().to_vec();
            key.push(0);
            assert!(facets.contains(&key), "{name} names no facet: {facets:?}");
        }
        // The first catalog's asset wins the shared name: "Shared" is
        // identifier 3 of the sorted names, and its rendition carries
        // catalog A's payload behind the CSIX header.
        let renditions = bom.records("RENDITIONS", true).unwrap();
        let shared = renditions
            .iter()
            .find(|(key, _)| u16::from_le_bytes([key[6], key[7]]) == 3)
            .expect("the shared name's rendition");
        assert!(shared.1.ends_with(b"APNG"), "the first catalog wins");
    }

    #[test]
    fn a_build_that_asks_for_dependency_info_gets_the_records_the_engine_parses() {
        // llbuild's parser (DependencyInfoParser.cpp) reads the file as a
        // sequence of opcode records with C-string operands, the version
        // record standing first and once, the file ending at a null byte.
        // A text rule fails it — "missing null terminator" — measured on
        // a package build's catalog.
        let dir = temp("depinfo");
        icon_catalog(&dir);
        let out = dir.join("thinned");
        std::fs::create_dir(&out).expect("the output dir");
        let deps = dir.join("assetcatalog_dependencies");
        run(&[
            "--compile".to_owned(),
            out.display().to_string(),
            "--export-dependency-info".to_owned(),
            deps.display().to_string(),
            dir.join("Assets.xcassets").display().to_string(),
        ])
        .expect("the compile leaves the dependency file");
        let bytes = std::fs::read(&deps).expect("the dependency file");
        assert_eq!(
            *bytes.last().expect("a non-empty file"),
            0,
            "the file ends at a null byte"
        );
        let mut records: Vec<(u8, String)> = Vec::new();
        let mut at = 0;
        while at < bytes.len() {
            let opcode = bytes[at];
            let start = at + 1;
            let end = start
                + bytes[start..]
                    .iter()
                    .position(|b| *b == 0)
                    .expect("a terminated operand");
            records.push((
                opcode,
                String::from_utf8(bytes[start..end].to_vec()).expect("a path"),
            ));
            at = end + 1;
        }
        assert_eq!(records[0].0, DEP_VERSION, "the version stands first");
        assert!(
            records.iter().skip(1).all(|(op, _)| *op != DEP_VERSION),
            "one version record: {records:?}"
        );
        let car = out.join("Assets.car");
        assert!(
            records
                .iter()
                .any(|(op, v)| *op == DEP_OUTPUT && v == &car.display().to_string()),
            "the store rides an output record: {records:?}"
        );
        for dep in [
            "Assets.xcassets/Contents.json",
            "Assets.xcassets/AppIcon.appiconset/Contents.json",
            "Assets.xcassets/AppIcon.appiconset/AppIcon.png",
        ] {
            assert!(
                records
                    .iter()
                    .any(|(op, v)| *op == DEP_INPUT && v.ends_with(dep)),
                "{dep} rides no input record: {records:?}"
            );
        }
    }

    #[test]
    fn a_compile_that_names_an_existing_directory_writes_the_store_inside_it() {
        // Swift Build's CompileAssetCatalogVariant job pre-creates the
        // thinned output directory and hands it to --compile; the store
        // rides inside it as Assets.car, not over the directory.
        let dir = temp("thinned");
        icon_catalog(&dir);
        let out = dir.join("thinned");
        std::fs::create_dir(&out).expect("the output dir");
        run(&[
            "--compile".to_owned(),
            out.display().to_string(),
            dir.join("Assets.xcassets").display().to_string(),
        ])
        .expect("the store lands inside the directory");
        let bytes = std::fs::read(out.join("Assets.car")).expect("the store");
        Bom::parse(&bytes).expect("the store reads");
    }

    #[test]
    fn a_catalog_compiles_to_a_store_the_reader_parses() {
        let dir = temp("compile");
        icon_catalog(&dir);
        let compiled =
            compile_catalog(&dir.join("Assets.xcassets"), "iphonesimulator", "18.4").expect("car");
        let bom = Bom::parse(&compiled.car).expect("parse");
        assert_eq!(
            bom.var_order,
            [
                "RENDITIONS",
                "FACETKEYS",
                "APPEARANCEKEYS",
                "KEYFORMAT",
                "EXTENDED_METADATA",
                "BITMAPKEYS",
                "CARHEADER"
            ]
        );
        // The asset's name key, its pairs value, identifier 1.
        let facets = bom.records("FACETKEYS", true).unwrap();
        assert_eq!(facets[0].0, b"AppIcon\0");
        assert_eq!(
            facets[0].1,
            [0u16, 0, 3, 1, 85, 2, 217, 17, 1]
                .iter()
                .flat_map(|w| w.to_le_bytes())
                .collect::<Vec<u8>>()
        );
        // The rendition: the slot array's identifier, scale and type slots.
        let rends = bom.records("RENDITIONS", true).unwrap();
        assert_eq!(rends.len(), 1);
        assert_eq!(rends[0].0, rendition_key(0, 1, 1));
        assert_eq!(&rends[0].1[..4], b"CSIX");
        // The header stamp: the measured first bytes.
        assert_eq!(&bom.block("CARHEADER").unwrap().unwrap()[..4], b"RATC");
        let header = car::CarHeader::parse(bom.block("CARHEADER").unwrap().unwrap()).unwrap();
        assert_eq!(header.rendition_count as usize, rends.len());
        assert_eq!(header.schema_version, 2);
        assert_eq!(header.color_space_id, 1);
        assert_eq!(header.key_semantics, 1);
        assert!(header.version_string.starts_with("Xcode 27.1"));
        assert_eq!(bom.block("KEYFORMAT").unwrap().unwrap(), keyformat());
        // The store retiles byte for byte.
        assert_eq!(bom.rebuild(), compiled.car);
        // The BITMAPKEYS list points at the rendition's value slot.
        let bm = bom.bitmap_records("BITMAPKEYS").unwrap();
        assert_eq!(bm.len(), 1);
        let list = &bm[0].1;
        assert_eq!(u32::from_le_bytes(list[0..4].try_into().unwrap()), 1);
    }

    #[test]
    fn the_istc_color_payload_matches_apples_measured_bytes() {
        // The vibrantDividerColor payload, measured from a CoreUI-1007 store.
        let want: Vec<u8> = {
            let mut p = vec![0u8; 260];
            p[..4].copy_from_slice(b"ISTC");
            p[4..8].copy_from_slice(&1u32.to_le_bytes());
            p[36..40].copy_from_slice(&1009u32.to_le_bytes());
            p[40..59].copy_from_slice(b"vibrantDividerColor");
            for (at, v) in [
                (168, 28u32),
                (172, 1),
                (180, 48),
                (184, 1004),
                (188, 8),
                (200, 1006),
                (204, 4),
            ] {
                p[at..at + 4].copy_from_slice(&v.to_le_bytes());
            }
            p[212..216].copy_from_slice(b"RLOC");
            for (at, v) in [(216, 1u32), (220, 4), (224, 4)] {
                p[at..at + 4].copy_from_slice(&v.to_le_bytes());
            }
            p[255] = 0xa0;
            p[256..260].copy_from_slice(&[0x99, 0x99, 0xb9, 0x3f]);
            p
        };
        assert_eq!(istc_color("vibrantDividerColor"), want);
    }

    #[test]
    fn the_partial_plist_names_the_icon() {
        let dir = temp("plist");
        icon_catalog(&dir);
        let compiled =
            compile_catalog(&dir.join("Assets.xcassets"), "iphoneos", "17.0").expect("car");
        let args: Vec<String> = ["--app-icon", "AppIcon"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let out = dir.join("partial.plist");
        write_partial_plist(&out, &args, &compiled.names).expect("plist");
        let v = plist::Value::from_file(&out).expect("read");
        let d = v.as_dictionary().expect("dict");
        let icons = d.get("CFBundleIcons").unwrap().as_dictionary().unwrap();
        let primary = icons
            .get("CFBundlePrimaryIcon")
            .unwrap()
            .as_dictionary()
            .unwrap();
        assert_eq!(
            primary
                .get("CFBundleIconFiles")
                .unwrap()
                .as_array()
                .unwrap()[0]
                .as_string(),
            Some("AppIcon60x60")
        );
        run(&[
            "--compile".into(),
            dir.join("Assets.car").display().to_string(),
            "--app-icon".into(),
            "AppIcon".into(),
            dir.join("Assets.xcassets").display().to_string(),
        ])
        .unwrap();
        for (file, side) in [
            ("AppIcon60x60@2x.png", 120),
            ("AppIcon60x60@3x.png", 180),
            ("AppIcon83.5x83.5@2x~ipad.png", 167),
        ] {
            let mut reader = png::Decoder::new(std::io::BufReader::new(
                std::fs::File::open(dir.join(file)).unwrap(),
            ))
            .read_info()
            .unwrap();
            assert_eq!((reader.info().width, reader.info().height), (side, side));
            let mut pixels = vec![0; reader.output_buffer_size().unwrap()];
            reader.next_frame(&mut pixels).unwrap();
            assert!(pixels.chunks_exact(3).all(|rgb| rgb == [12, 34, 56]));
        }
    }

    #[test]
    fn scales_and_appearances_parse_as_measured() {
        assert_eq!(parse_scale("2x"), 2);
        assert_eq!(parse_scale("3x"), 3);
        assert_eq!(appearance_id("dark-aqua"), 1);
        assert_eq!(appearance_id("light-aqua"), 0);
        assert_eq!(bitmap_key(0, 1, 8180), 0x1ff4_0000);
    }

    /// The layout every measured Xcode-built iOS app store carries, field
    /// by field: every rendition key stands zero in both type slots and
    /// names its asset and scale; every facet carries attributes 1 and 2
    /// with 85 and 217; every bitmap key packs the identifier under the
    /// scale; and every bitmap value is the 56-byte list with word 3 at
    /// 9, five appearance words of all-ones, the scale words 1, 1, 2, 1
    /// and an all-ones tail.
    fn assert_ios_store_layout(bom: &Bom, at: &Path) {
        let rends = bom
            .records("RENDITIONS", true)
            .unwrap_or_else(|e| panic!("{}: {e}", at.display()));
        assert!(!rends.is_empty(), "{} carries no renditions", at.display());
        for (key, _) in &rends {
            let slot = |i: usize| u16::from_le_bytes([key[2 * i], key[2 * i + 1]]);
            assert_eq!(
                (slot(1), slot(2)),
                (0, 0),
                "{}: key {key:02x?}",
                at.display()
            );
            assert_ne!(slot(3), 0, "{}: a key names no asset", at.display());
            assert!(
                (1..=3).contains(&slot(6)),
                "{}: scale {}",
                at.display(),
                slot(6)
            );
        }
        for (name, value) in bom
            .records("FACETKEYS", true)
            .unwrap_or_else(|e| panic!("{}: {e}", at.display()))
        {
            let want: Vec<u8> = [1u16, 85, 2, 217]
                .iter()
                .flat_map(|w| w.to_le_bytes())
                .collect();
            assert_eq!(
                &value[6..14],
                want.as_slice(),
                "{}: facet {}",
                at.display(),
                String::from_utf8_lossy(name)
            );
        }
        for (word, value) in bom
            .bitmap_records("BITMAPKEYS")
            .unwrap_or_else(|e| panic!("{}: {e}", at.display()))
        {
            // The entry's word is read big-endian; the key it packs rides
            // those bytes little-endian, as every measured store has it:
            // the first asset at 1x is the word 0x100, the key 0x10000.
            let key = word.swap_bytes();
            assert!(key >> 30 <= 2, "{}: scale bits of {key:#x}", at.display());
            assert!(
                (key >> 16) & 0x3fff != 0,
                "{}: identifier of {key:#x}",
                at.display()
            );
            let words: Vec<u32> = value
                .chunks_exact(4)
                .map(|w| u32::from_le_bytes(w.try_into().expect("words of four")))
                .collect();
            assert_eq!(words.len(), 14, "{}: bitmap value", at.display());
            assert_eq!(words[3], 9, "{}: the appearance field", at.display());
            assert!(
                words[4..9].iter().all(|w| *w == u32::MAX),
                "{}: the appearance words of {key:#x}",
                at.display()
            );
            assert_eq!(
                &words[9..13],
                &[1u32, 1, 2, 1],
                "{}: the scale words of {key:#x}",
                at.display()
            );
            assert_eq!(
                words[13],
                u32::MAX,
                "{}: the tail of {key:#x}",
                at.display()
            );
        }
    }

    #[test]
    fn the_measured_ios_app_store_layout_is_matched_field_for_field() {
        // The store xtool compiles is checked against the layout first,
        // then the ground truth: the Xcode-built iOS app stores the chain
        // measures against, one path per line in $XTOOL_GT_CARS. The
        // 85-valued type slots a scan of the SDK's stores shows belong to
        // macOS stores; the iOS app stores — the target of these builds —
        // key every asset with zero in both type slots.
        let dir = temp("ioslayout");
        icon_catalog(&dir);
        let compiled =
            compile_catalog(&dir.join("Assets.xcassets"), "iphoneos", "17.0").expect("car");
        let bom = Bom::parse(&compiled.car).expect("the store reads");
        assert_ios_store_layout(&bom, Path::new("xtool's store"));
        let Ok(list) = std::env::var("XTOOL_GT_CARS") else {
            return;
        };
        let mut scanned = 0;
        let text = std::fs::read_to_string(&list).expect("the store list");
        for line in text.lines() {
            if line.trim().is_empty() {
                continue;
            }
            let path = PathBuf::from(line);
            let bytes = std::fs::read(&path).expect("the store");
            let bom = Bom::parse(&bytes).expect("the store reads");
            assert_ios_store_layout(&bom, &path);
            scanned += 1;
        }
        assert!(scanned > 0, "{list} names no store");
    }

    #[test]
    fn asset_symbols_camel_the_asset_path() {
        // One app's own catalogs, and the members its code writes: an asset
        // in a folder folds the folder into the name, dropping a word that
        // repeats, and a leading all-capital word is lowered whole.
        assert_eq!(asset_symbol_name("album-album-tilt"), "albumTilt");
        assert_eq!(asset_symbol_name("visible-visible"), "visible");
        assert_eq!(asset_symbol_name("PIN-megaphone"), "pinMegaphone");
        assert_eq!(asset_symbol_name("NavBarBack"), "navBarBack");
        assert_eq!(asset_symbol_name("avatar-abstract01"), "avatarAbstract01");
        assert_eq!(asset_symbol_name("filter-increment-0"), "filterIncrement0");
        assert_eq!(
            asset_symbol_name("AppIconPreview-bubbles"),
            "appIconPreviewBubbles"
        );
        assert_eq!(
            asset_symbol_name("account-data-report"),
            "accountDataReport"
        );
        // A name spelling a Swift keyword is written in backticks.
        assert_eq!(asset_symbol_name("default-default"), "`default`");
        // A name that opens on a digit cannot open an identifier.
        assert_eq!(asset_symbol_name("2024-party"), "_2024Party");
    }

    #[test]
    fn a_bundle_targets_symbols_reach_the_code_targets_compile() {
        // Measured: Swift Build's actool job runs for
        // the bundle target with its own DerivedSources path (Picker
        // -b), and the code target's compile lists the file in its own
        // (Picker-t). The store's products path names the bundle
        // target; the code dir is named for its prefix.
        let dir = temp("codeside");
        // The layout, measured: every directory of a package's
        // build stands under out/ - the bundle target's store in
        // out/Products, both targets' intermediates under
        // out/Intermediates.noindex.
        let intermediates = dir
            .join("out")
            .join("Intermediates.noindex")
            .join("TLPhotoPicker.build");
        let code = intermediates
            .join("Release-iphoneos-arm64")
            .join("TLPhotoPicker-t.build");
        // The code target's dir stands empty of DerivedSources: the store
        // job runs before its compile job creates the tree, and the copy
        // must land for the compile to read it.
        let bundle = intermediates
            .join("Release-iphoneos-arm64")
            .join("TLPhotoPicker_TLPhotoPicker-b.build");
        std::fs::create_dir_all(bundle.join("DerivedSources")).expect("the bundle target's dir");
        let catalog = dir.join("Assets.xcassets");
        let set = catalog.join("arrow.imageset");
        std::fs::create_dir_all(&set).expect("imageset");
        std::fs::write(
            set.join("Contents.json"),
            r#"{"images":[{"filename":"arrow.png","idiom":"universal","scale":"1x"}],
               "info":{"author":"xcode","version":1}}"#,
        )
        .expect("contents");
        std::fs::write(set.join("arrow.png"), PNG).expect("png");
        let products = dir
            .join("out")
            .join("Products")
            .join("Release-iphoneos-arm64");
        std::fs::create_dir_all(&products).expect("products");
        // Swift Build's job pre-creates the thinned bundle directory and
        // hands it to --compile; the store lands inside it.
        std::fs::create_dir_all(products.join("TLPhotoPicker_TLPhotoPicker.bundle"))
            .expect("the thinned bundle dir");
        run(&[
            "--compile".to_owned(),
            products
                .join("TLPhotoPicker_TLPhotoPicker.bundle")
                .display()
                .to_string(),
            catalog.display().to_string(),
            "--generate-swift-asset-symbols".to_owned(),
            bundle
                .join("DerivedSources/GeneratedAssetSymbols.swift")
                .display()
                .to_string(),
        ])
        .expect("both symbols land");
        let text = std::fs::read_to_string(code.join("DerivedSources/GeneratedAssetSymbols.swift"))
            .expect("the file the code target's compile reads");
        assert!(
            text.contains("static var arrow: UIImage"),
            "the code target's file names no member: {text}"
        );
        assert!(
            text.contains("bundle: .module"),
            "a package's resources ride no .module: {text}"
        );
    }

    #[test]
    fn an_invocation_that_asks_for_the_swift_symbols_leaves_the_file_the_compile_reads() {
        // The chain's wall: Swift Build's job passes the flag and the code
        // target's compile lists the file, so its absence fails the build.
        // A package's store is built under Products: the accessors' bundle
        // is .module, the accessor resource_bundle_accessor.swift defines.
        let dir = temp("symbols");
        let catalog = dir.join("Assets.xcassets");
        let set = catalog.join("arrow.imageset");
        std::fs::create_dir_all(&set).expect("imageset");
        std::fs::write(
            set.join("Contents.json"),
            r#"{"images":[{"filename":"arrow.png","idiom":"universal","scale":"1x"}],
               "info":{"author":"xcode","version":1}}"#,
        )
        .expect("contents");
        std::fs::write(set.join("arrow.png"), PNG).expect("png");
        let symbols = dir
            .join("DerivedSources")
            .join("GeneratedAssetSymbols.swift");
        let out = dir.join("out").join("Products").join("pkg");
        std::fs::create_dir_all(&out).expect("the products dir");
        run(&[
            "--compile".to_owned(),
            out.display().to_string(),
            catalog.display().to_string(),
            "--generate-swift-asset-symbols".to_owned(),
            symbols.display().to_string(),
        ])
        .expect("the symbols land beside the compile");
        let text = std::fs::read_to_string(&symbols).expect("the file the compile reads");
        assert!(
            text.contains("static var arrow: UIImage"),
            "the image names no member: {text}"
        );
        assert!(
            text.contains("bundle: .module"),
            "a package's resources ride no .module: {text}"
        );
    }
}
