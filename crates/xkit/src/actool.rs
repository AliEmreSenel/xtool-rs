//! The asset catalog compiler, from Apple's measured catalog bytes.
//!
//! xcodebuild compiles a target's `Assets.xcassets` into an `Assets.car`:
//! a BOMStore the device's CoreUI reads. This module writes that file from
//! the facts measured in Apple's own catalogs — the `RATC` header stamp,
//! the `tmfk` key-format list, the FACETKEYS name table, the
//! APPEARANCEKEYS appearance ids, the RENDITIONS tree of fixed u16 slot
//! keys, the BITMAPKEYS bitmap index, and the payload stamps — on top of
//! [`crate::car`]'s measured container layout.
//!
//! An iOS store is keyed the way UIKit asks, which is not the way a macOS
//! store is: the key semantics, key format and appearance names below are
//! those of catalogs Xcode 15 and 26 built for iOS. A store keyed as
//! Xcode's own macOS catalogs are, with `NSAppearanceName` appearances,
//! decodes through CoreUI's byte API, but UIKit's lookup finds nothing in
//! it.
//!
//! The rendition key model, measured: KEYFORMAT lists the attribute ids a
//! store keys with (`[7, 13, 12, 15, 16, 9, 24, 17, 1, 2]`); a rendition
//! key is one little-endian u16 per attribute, in that slot order.
//! Attribute 17 is the name identifier, 12 the scale, 15 the idiom, 24
//! the display gamut, 7 the appearance. FACETKEYS
//! maps the asset name to the key's attribute/value pairs, APPEARANCEKEYS maps
//! an appearance's name to its u16 id. BITMAPKEYS maps an asset identifier
//! to masks describing its available attribute values, including scales.
//!
//! Image renditions use CoreUI's 184-byte CSI header (`ISTC` on disk),
//! metadata TLVs and a CELM pixel payload. The encoder's layout is checked
//! against Apple-built catalogs, and CoreUI on an iOS device decodes it.
//! The pixels are LZFSE-compressed in row chunks, as Apple's actool stores
//! them (CELM version 3, compression 4, measured from an Xcode 26 catalog).

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use plist::Dictionary;

use crate::car::{self, Record, StoreBuilder, TreeParams};
use crate::pack;
use crate::{Error, Result};

mod composer;
mod icons;
mod layered;
mod raster;
mod vector;

/// The attribute ids of an iOS store, in slot order, measured from the
/// `KEYFORMAT` block of an Xcode 26 catalog for iOS: appearance,
/// localization, scale, idiom, subtype, dimension 2, display gamut,
/// identifier, element and part.
pub const KEYFORMAT_ATTRS: [u32; 10] = [7, 13, 12, 15, 16, 9, 24, 17, 1, 2];
/// The slot one attribute occupies in a rendition key.
pub fn slot_of(attr: u32) -> usize {
    KEYFORMAT_ATTRS
        .iter()
        .position(|a| *a == attr)
        .unwrap_or(usize::MAX)
}

/// Rendition attributes shared by the facet and rendition keys. Image
/// element/part values are 85/181; named colors use part 217.
pub const ATTR_IDENTIFIER: u32 = 17;
pub const ATTR_SCALE: u32 = 12;
pub const ATTR_APPEARANCE: u32 = 7;
pub const ATTR_IDIOM: u32 = 15;
pub const ATTR_GAMUT: u32 = 24;
pub const TYPE_ATTRS: [(u32, u16); 2] = [(1, 85), (2, 181)];

/// The appearances an iOS store names, with the ids measured from Apple's
/// APPEARANCEKEYS tree, in tree order: the names of UIKit's traits.
pub const APPEARANCES: [(&str, u16); 4] = [
    ("ISAppearanceTintable", 10),
    ("UIAppearanceAny", 0),
    ("UIAppearanceDark", 1),
    ("UIAppearanceLight", 4),
];

/// One rendition: a key's attribute values and its payload bytes.
pub struct Rendition {
    /// The appearance id, or `None` for an appearance the store does not
    /// key (high contrast): such a rendition stays out of the store.
    pub appearance: Option<u16>,
    pub scale: u16,
    /// The display gamut: 0 for sRGB, 1 for Display P3.
    pub gamut: u16,
    pub payload: Vec<u8>,
    /// Original image for standalone app-icon generation.
    pub source_png: Option<Vec<u8>>,
    pub idiom: String,
    pub default_appearance: bool,
}

/// One named asset and its renditions.
pub struct Asset {
    pub name: String,
    pub renditions: Vec<Rendition>,
    /// An app icon set: its renditions are the icon files' source, not an
    /// image the bundle is looked up for.
    pub icon: bool,
}

/// A compiled catalog: the store's bytes and the asset names it carries.
pub struct Compiled {
    pub car: Vec<u8>,
    pub names: Vec<String>,
}

/// A rendition key: the slot array as measured, little-endian u16 per slot.
pub fn rendition_key(
    appearance: u16,
    scale: u16,
    idiom: u16,
    gamut: u16,
    identifier: u16,
) -> Vec<u8> {
    let mut attrs: Vec<(u32, u16)> = TYPE_ATTRS.to_vec();
    attrs.extend([
        (ATTR_APPEARANCE, appearance),
        (ATTR_SCALE, scale),
        (ATTR_IDIOM, idiom),
        (ATTR_GAMUT, gamut),
        (ATTR_IDENTIFIER, identifier),
    ]);
    key_of(&attrs)
}

/// A rendition key from its attributes' values; an attribute the key
/// format does not carry is not in the key.
pub fn key_of(attrs: &[(u32, u16)]) -> Vec<u8> {
    let mut slots = [0u16; KEYFORMAT_ATTRS.len()];
    for (attr, value) in attrs {
        if let Some(slot) = slots.get_mut(slot_of(*attr)) {
            *slot = *value;
        }
    }
    slots.iter().flat_map(|s| s.to_le_bytes()).collect()
}

/// The identifiers a store files names under: Xcode's hash of each name
/// ([`layered::name_identifier`]), and for a name whose hash an earlier
/// name, in byte order, has taken, the next one free.
pub fn identifiers<'a>(names: impl IntoIterator<Item = &'a str>) -> BTreeMap<String, u16> {
    let names: BTreeSet<&str> = names.into_iter().collect();
    let mut taken = BTreeSet::new();
    let mut ids = BTreeMap::new();
    for name in names {
        let mut id = layered::name_identifier(name);
        while id == 0 || !taken.insert(id) {
            id = id.wrapping_add(1);
        }
        ids.insert(name.to_owned(), id);
    }
    ids
}

/// What a store files beyond a catalog's assets: names with the part their
/// facet keys, and renditions keyed by attribute.
#[derive(Default)]
pub struct Extra {
    pub facets: Vec<(String, u16)>,
    pub renditions: Vec<layered::Keyed>,
}

/// The identifier a rendition key carries.
fn key_identifier(key: &[u8]) -> u16 {
    let at = slot_of(ATTR_IDENTIFIER) * 2;
    u16::from_le_bytes([key[at], key[at + 1]])
}

/// CoreUI's id of a Contents.json idiom, for the idioms an iOS device
/// reads; another platform's image stays out of the store.
pub fn idiom_id(idiom: &str) -> Option<u16> {
    match idiom {
        "universal" => Some(0),
        "iphone" => Some(1),
        "ipad" => Some(2),
        "ios-marketing" => Some(6),
        _ => None,
    }
}

/// BITMAPKEYS is keyed by the asset identifier, in BOM's big-endian order.
pub fn bitmap_key(identifier: u16) -> u32 {
    u32::from(identifier)
}

/// The `RATC` header, stamped as measured: version 1007, the CoreUI banner
/// at 0x14, the writer's banner at 148, and the tail fields: schema 2,
/// color space 1, and key semantics 2, the value of every iOS catalog
/// measured (Xcode's macOS catalogs carry 1).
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
    for (at, v) in [(424, 2u32), (428, 1), (432, 2)] {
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
    let deployment_platform = match platform {
        "iphoneos" | "iphonesimulator" => "ios",
        other => other,
    };
    copy_str(&mut m, 516, deployment_platform);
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

/// The ISTC payload of a color rendition, its layout measured from an
/// Xcode 26 catalog: layout 1009, blend and orientation metadata, then an
/// `RLOC` record of the color space's id and the components as doubles.
/// The color space ids, measured with Icon Composer's defaults: 1 sRGB,
/// 2 gray gamma 2.2, 3 Display P3, 4 extended sRGB, 5 extended linear
/// sRGB, 6 extended gray.
pub fn istc_color(name: &str, space: u32, components: &[f64]) -> Vec<u8> {
    let mut p = vec![0u8; 212];
    p[..4].copy_from_slice(b"ISTC");
    p[4..8].copy_from_slice(&1u32.to_le_bytes());
    p[36..40].copy_from_slice(&1009u32.to_le_bytes());
    copy_str(&mut p, 40, name);
    let body = 16 + 8 * components.len() as u32;
    for (at, v) in [
        (168, 28u32),
        (172, 1),
        (176, 0),
        (180, body),
        (184, 1004),
        (188, 8),
        (192, 0),
        (196, 0),
        (200, 1006),
        (204, 4),
        (208, 1),
    ] {
        p[at..at + 4].copy_from_slice(&v.to_le_bytes());
    }
    p.extend(b"RLOC");
    for v in [1, space, components.len() as u32] {
        p.extend(v.to_le_bytes());
    }
    for c in components {
        p.extend(c.to_le_bytes());
    }
    p
}

/// A colorset entry's color: CoreUI's id of its color space and its
/// components, red, green, blue and alpha, or white and alpha. A system
/// color the entry only names has no components here.
fn color_of(item: &serde_json::Value) -> Option<(u32, Vec<f64>)> {
    let color = item.get("color")?;
    let components = color.get("components")?;
    let space = match color.get("color-space").and_then(|v| v.as_str()) {
        Some("gray-gamma-22") => 2,
        Some("display-p3") => 3,
        Some("extended-srgb") => 4,
        Some("extended-linear-srgb") => 5,
        Some("extended-gray") => 6,
        _ => 1,
    };
    let get = |key: &str| components.get(key).and_then(component);
    let alpha = get("alpha").unwrap_or(1.0);
    let values = match get("white") {
        Some(white) => vec![white, alpha],
        None => vec![get("red")?, get("green")?, get("blue")?, alpha],
    };
    Some((space, values))
}

/// One Contents.json color component: a fraction ("0.500"), a byte
/// ("128"), or a hexadecimal byte ("0x80").
fn component(value: &serde_json::Value) -> Option<f64> {
    if let Some(n) = value.as_f64() {
        return Some(n);
    }
    let text = value.as_str()?.trim();
    if let Some(hex) = text.strip_prefix("0x").or_else(|| text.strip_prefix("0X")) {
        return u8::from_str_radix(hex, 16)
            .ok()
            .map(|b| f64::from(b) / 255.0);
    }
    let n: f64 = text.parse().ok()?;
    Some(if text.contains('.') || n <= 1.0 {
        n
    } else {
        n / 255.0
    })
}

/// Encode a PNG as a CoreUI bitmap rendition. Pixels are premultiplied BGRA,
/// stored by [`celm`].
pub fn image_csi(name: &str, scale: u16, source: &[u8]) -> Result<Vec<u8>> {
    let mut decoder = png::Decoder::new(std::io::Cursor::new(source));
    decoder.set_transformations(png::Transformations::normalize_to_color8());
    let mut reader = decoder
        .read_info()
        .map_err(|e| Error::msg(format!("{name}: PNG: {e}")))?;
    let size = reader
        .output_buffer_size()
        .ok_or_else(|| Error::msg(format!("{name}: PNG too large")))?;
    let mut data = vec![0; size];
    let info = reader
        .next_frame(&mut data)
        .map_err(|e| Error::msg(format!("{name}: PNG: {e}")))?;
    let mut pixels = Vec::new();
    for pixel in data[..info.buffer_size()].chunks_exact(info.color_type.samples()) {
        let (r, g, b, a) = match info.color_type {
            png::ColorType::Rgb => (pixel[0], pixel[1], pixel[2], 255),
            png::ColorType::Rgba => (pixel[0], pixel[1], pixel[2], pixel[3]),
            png::ColorType::Grayscale => (pixel[0], pixel[0], pixel[0], 255),
            png::ColorType::GrayscaleAlpha => (pixel[0], pixel[0], pixel[0], pixel[1]),
            png::ColorType::Indexed => {
                return Err(Error::msg(format!("{name}: PNG palette was not expanded")))
            }
        };
        let premultiply = |v: u8| ((u16::from(v) * u16::from(a) + 127) / 255) as u8;
        pixels.extend([premultiply(b), premultiply(g), premultiply(r), a]);
    }
    let payload = celm(&pixels, info.width as usize * 4, info.height as usize)
        .map_err(|e| Error::msg(format!("{name}: cannot compress pixels: {e}")))?;
    let mut p = vec![0; 184];
    p[..4].copy_from_slice(b"ISTC");
    for (offset, value) in [
        (4, 1),
        (12, info.width),
        (16, info.height),
        (20, u32::from(scale) * 100),
        (24, 0x41524742),
        (28, 1),
        (36, 12),
        (168, 68),
        (172, 1),
        (180, payload.len() as u32),
    ] {
        p[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    }
    let name_bytes = name.as_bytes();
    p[40..40 + name_bytes.len().min(127)].copy_from_slice(&name_bytes[..name_bytes.len().min(127)]);
    // Slice count and rectangle; blend mode and opacity; EXIF orientation;
    // source bytes per row: the metadata keys Apple-built renditions carry.
    for value in [
        1001,
        20,
        1,
        0,
        0,
        info.width,
        info.height,
        1004,
        8,
        0,
        1f32.to_bits(),
        1006,
        4,
        1,
        1007,
        4,
        info.width * 4,
    ] {
        p.extend(value.to_le_bytes());
    }
    p.extend(payload);
    Ok(p)
}

/// An app icon's 1024-pixel image (part 220, layout 12), as Xcode files a
/// layered icon's flattening: opaque BGRA in LZFSE row chunks, with an
/// icon image's slice and metrics.
fn icon_image_csi(name: &str, icon: &icons::Square) -> Result<Vec<u8>> {
    let side = icon.side as u32;
    let pixels: Vec<u8> = icon
        .rgb
        .as_chunks::<3>()
        .0
        .iter()
        .flat_map(|p| [p[2], p[1], p[0], 255])
        .collect();
    let payload = celm(&pixels, icon.side * 4, icon.side)
        .map_err(|e| Error::msg(format!("{name}: cannot compress pixels: {e}")))?;
    let mut tlvs = Vec::new();
    let mut tlv = |tag: u32, words: &[u32]| {
        tlvs.extend(tag.to_le_bytes());
        tlvs.extend((words.len() as u32 * 4).to_le_bytes());
        for w in words {
            tlvs.extend(w.to_le_bytes());
        }
    };
    tlv(1001, &[1, 0, 0, side, side]);
    tlv(1003, &[1, 0, 0, 0, 0, side, side]);
    tlv(1004, &[0, 1f32.to_bits()]);
    tlv(1006, &[1]);
    tlv(1007, &[side * 4]);
    let mut p = vec![0; 184];
    p[..4].copy_from_slice(b"ISTC");
    for (offset, value) in [
        (4, 1),
        (12, side),
        (16, side),
        (20, 100),
        (24, 0x41524742),
        (28, 1),
        (36, 12),
        (168, tlvs.len() as u32),
        (172, 1),
        (180, payload.len() as u32),
    ] {
        p[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    }
    copy_str(&mut p, 40, name);
    p.extend(tlvs);
    p.extend(payload);
    Ok(p)
}

/// An app icon's index of its sizes (part 218, layout 1010): `SISM` and
/// its one 1024-pixel image.
pub fn multisized_csi(name: &str) -> Vec<u8> {
    let mut tlvs = Vec::new();
    for (tag, words) in [(1004u32, vec![0u32, 0]), (1006, vec![1])] {
        tlvs.extend(tag.to_le_bytes());
        tlvs.extend((words.len() as u32 * 4).to_le_bytes());
        for w in words {
            tlvs.extend(w.to_le_bytes());
        }
    }
    let mut payload = b"SISM".to_vec();
    for w in [1u32, 1, 1024, 1024, 1] {
        payload.extend(w.to_le_bytes());
    }
    let mut p = vec![0; 184];
    p[..4].copy_from_slice(b"ISTC");
    for (offset, value) in [
        (4, 1u32),
        (36, 1010),
        (168, tlvs.len() as u32),
        (172, 1),
        (180, payload.len() as u32),
    ] {
        p[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    }
    copy_str(&mut p, 40, name);
    p.extend(tlvs);
    p.extend(payload);
    p
}

/// The CELM payload of a bitmap's rows, `row_bytes` each: version 3,
/// compression 4 (LZFSE), then one `KCBC` chunk per run of rows, each its
/// row count and an LZFSE stream of those rows. Apple's actool cuts a
/// third of the height per chunk and leaves the remainder in a last one.
fn celm(pixels: &[u8], row_bytes: usize, height: usize) -> std::io::Result<Vec<u8>> {
    let rows = (height / 3).max(1);
    let chunks: Vec<&[u8]> = pixels.chunks((rows * row_bytes).max(1)).collect();
    let mut p = Vec::with_capacity(16 + pixels.len() / 4);
    p.extend(b"MLEC");
    for value in [3, 4, chunks.len() as u32] {
        p.extend(value.to_le_bytes());
    }
    let mut stream = Vec::new();
    for chunk in chunks {
        stream.clear();
        lzfse_rust::encode_bytes(chunk, &mut stream)?;
        p.extend(b"KCBC");
        for value in [
            0,
            0,
            (chunk.len() / row_bytes.max(1)) as u32,
            stream.len() as u32,
        ] {
            p.extend(value.to_le_bytes());
        }
        p.extend(&stream);
    }
    Ok(p)
}

/// One attribute bitmap per key-format token. Each set bit indicates an
/// available value, allowing CoreUI to select scale/appearance fallbacks.
fn bitmap_list(keys: &[&[u8]]) -> Vec<u8> {
    let mut data = Vec::new();
    for word in [
        1,
        0,
        4 * (KEYFORMAT_ATTRS.len() as u32 + 1),
        KEYFORMAT_ATTRS.len() as u32,
    ] {
        data.extend(word.to_le_bytes());
    }
    for (slot, token) in KEYFORMAT_ATTRS.iter().enumerate() {
        let mut mask = 0u32;
        for key in keys {
            let value = u16::from_le_bytes([key[slot * 2], key[slot * 2 + 1]]);
            mask |= 1u32.checked_shl(u32::from(value)).unwrap_or(u32::MAX);
        }
        // Appearance fallback is resolved by CoreUI, rather than rejected by
        // this prefilter when only a default appearance is authored; the
        // name and type slots are open, as measured.
        if matches!(token, 1 | 2 | 7 | 17) {
            mask = u32::MAX;
        }
        data.extend(mask.to_le_bytes());
    }
    data
}

/// The FACETKEYS value: the key's attribute/value pairs, little-endian,
/// under the measured two-word header.
pub fn facet_value(part: u16, identifier: u16) -> Vec<u8> {
    let pairs: Vec<(u32, u16)> = vec![(1, 85), (2, part), (ATTR_IDENTIFIER, identifier)];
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

/// Build a store from compiled assets and what else it files: every tree,
/// slot and stamp, in the slot and name order measured from Apple's
/// catalogs. `ids` names every asset's and extra facet's identifier.
pub fn build_store(
    assets: &[Asset],
    extra: &Extra,
    ids: &BTreeMap<String, u16>,
    platform: &str,
    min_os: &str,
) -> Result<Vec<u8>> {
    if assets.is_empty() && extra.renditions.is_empty() {
        return Err(Error::msg("an asset catalog carries no assets"));
    }
    let id_of = |name: &str| -> u16 { ids.get(name).copied().unwrap_or(0) };
    // Every facet and the part its key names: an image's 181, a colour's
    // 217, and what the extra facets say.
    let mut parts: BTreeMap<&str, u16> = BTreeMap::new();
    for asset in assets {
        let color = asset
            .renditions
            .first()
            .is_some_and(|r| r.source_png.is_none());
        parts
            .entry(asset.name.as_str())
            .or_insert(if color { 217 } else { 181 });
    }
    for (name, part) in &extra.facets {
        parts.entry(name.as_str()).or_insert(*part);
    }

    // RENDITIONS: every rendition, keyed and sorted by its key bytes. A
    // key names one rendition: of the images one key would name - an app
    // icon's sizes, which only the icon files tell apart - the largest
    // stays.
    let mut renditions: Vec<(Vec<u8>, Vec<u8>, u64)> = Vec::new();
    for asset in assets {
        let id = id_of(&asset.name);
        for r in &asset.renditions {
            let (Some(appearance), Some(idiom)) = (r.appearance, idiom_id(&r.idiom)) else {
                continue;
            };
            let mut key = rendition_key(appearance, r.scale, idiom, r.gamut, id);
            if r.source_png.is_none() {
                let at = slot_of(2) * 2;
                key[at..at + 2].copy_from_slice(&217u16.to_le_bytes());
            }
            let area = r
                .source_png
                .as_deref()
                .filter(|png| png.len() >= 24)
                .map(|png| {
                    let side = |at: usize| {
                        u64::from(u32::from_be_bytes(png[at..at + 4].try_into().unwrap()))
                    };
                    side(16) * side(20)
                })
                .unwrap_or(0);
            renditions.push((key, r.payload.clone(), area));
        }
    }
    for r in &extra.renditions {
        renditions.push((key_of(&r.attrs), r.payload.clone(), u64::MAX));
    }
    renditions.sort_by(|a, b| a.0.cmp(&b.0).then(b.2.cmp(&a.2)));
    renditions.dedup_by(|later, kept| later.0 == kept.0);
    let renditions: Vec<(Vec<u8>, Vec<u8>)> = renditions
        .into_iter()
        .map(|(key, payload, _)| (key, payload))
        .collect();

    let mut sb = StoreBuilder::new();
    let mut header = car_header();
    header[16..20].copy_from_slice(&(renditions.len() as u32).to_le_bytes());
    sb.add(&header);
    let rend: Vec<Record> = renditions.iter().map(|(k, v)| Record(k, v)).collect();
    let rend_params = TreeParams {
        node_size: 4096,
        flags: 0,
        key_len: (KEYFORMAT_ATTRS.len() * 2) as i32,
    };
    car::add_tree(&mut sb, "RENDITIONS", rend_params, &rend)?;

    // FACETKEYS uses variable-length names without a trailing NUL.
    let facets: Vec<(Vec<u8>, Vec<u8>)> = parts
        .iter()
        .map(|(name, part)| (name.as_bytes().to_vec(), facet_value(*part, id_of(name))))
        .collect();
    let facet_refs: Vec<Record> = facets.iter().map(|(k, v)| Record(k, v)).collect();
    car::add_tree(
        &mut sb,
        "FACETKEYS",
        TreeParams {
            node_size: 4096,
            flags: 0,
            key_len: -1,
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
    // One index entry per facet, including all of its scale/appearance values.
    let mut bitmaps = Vec::new();
    for name in parts.keys() {
        let id = id_of(name);
        let keys: Vec<_> = renditions
            .iter()
            .filter(|(key, _)| key_identifier(key) == id)
            .map(|(key, _)| key.as_slice())
            .collect();
        bitmaps.push((bitmap_key(id), bitmap_list(&keys)));
    }
    bitmaps.sort_by_key(|(key, _)| *key);
    let bm_keys: Vec<[u8; 4]> = bitmaps.iter().map(|(k, _)| k.to_be_bytes()).collect();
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
    walk_group(dir, "")
}

fn walk_group(dir: &Path, namespace: &str) -> Result<Vec<Asset>> {
    let mut assets = Vec::new();
    let entries = std::fs::read_dir(dir)
        .map_err(|e| Error::msg(format!("cannot read {}: {e}", dir.display())))?;
    let mut dirs: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    dirs.sort();
    for dir in dirs {
        if !matches!(
            dir.extension().and_then(|e| e.to_str()),
            Some("appiconset" | "colorset" | "imageset")
        ) {
            let child_namespace = if folder_provides_namespace(&dir) {
                let name = dir.file_name().unwrap_or_default().to_string_lossy();
                if namespace.is_empty() {
                    name.into_owned()
                } else {
                    format!("{namespace}/{name}")
                }
            } else {
                namespace.to_owned()
            };
            assets.extend(walk_group(&dir, &child_namespace)?);
            continue;
        }
        let name = dir
            .file_stem()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        let name = if namespace.is_empty() {
            name
        } else {
            format!("{namespace}/{name}")
        };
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
            let appearances = item.get("appearances").and_then(|v| v.as_array());
            let default_appearance = appearances.is_none_or(Vec::is_empty);
            let appearance = appearance_of(appearances.map(Vec::as_slice).unwrap_or_default());
            let gamut = match item.get("display-gamut").and_then(|v| v.as_str()) {
                Some("display-P3") => 1,
                _ => 0,
            };
            let declared_scale = item.get("scale").and_then(|v| v.as_str()).map(parse_scale);
            let idiom = item
                .get("idiom")
                .and_then(|v| v.as_str())
                .unwrap_or("universal")
                .to_owned();
            // Each bitmap the entry gives the set: its scale, its rendition
            // payload, and the PNG it was built from.
            let mut images: Vec<(u16, Vec<u8>, Option<Vec<u8>>)> = Vec::new();
            if is_color {
                // A system color the entry names by reference has no
                // components to store.
                let Some((space, components)) = color_of(&item) else {
                    continue;
                };
                images.push((
                    declared_scale.unwrap_or(1),
                    istc_color(&name, space, &components),
                    None,
                ));
            } else {
                let Some(file) = item.get("filename").and_then(|v| v.as_str()) else {
                    continue;
                };
                let path = dir.join(file);
                let data = std::fs::read(&path).map_err(|error| {
                    Error::msg(format!("cannot read asset {}: {error}", path.display()))
                })?;
                // What the file holds decides how it is read, the way
                // ImageIO reads it for Xcode: not its name.
                let format = raster::sniff(&path, &data).ok_or_else(|| {
                    Error::msg(format!(
                        "{}: not an image xtool reads (PNG, JPEG, Photoshop, PDF or SVG)",
                        path.display()
                    ))
                })?;
                if format.is_vector() {
                    // A PDF or an SVG renders at the scale its entry names,
                    // and an entry that names none at every scale: Xcode's
                    // single-scale vector image.
                    let scales = declared_scale
                        .map(|scale| vec![scale])
                        .unwrap_or_else(|| vector::SCALES.to_vec());
                    for scale in scales {
                        let png = vector::render_png(&path, &data, format, scale)?;
                        images.push((scale, image_csi(&name, scale, &png)?, Some(png)));
                    }
                } else {
                    let scale = declared_scale.unwrap_or(1);
                    let png = raster::png(&path, &data, format)?.into_owned();
                    images.push((scale, image_csi(&name, scale, &png)?, Some(png)));
                }
            }
            for (scale, payload, source_png) in images {
                renditions.push(Rendition {
                    appearance,
                    scale,
                    gamut,
                    payload,
                    source_png,
                    default_appearance,
                    idiom: idiom.clone(),
                });
            }
        }
        if !renditions.is_empty() {
            let icon = dir.extension().is_some_and(|e| e == "appiconset");
            assets.push(Asset {
                name,
                renditions,
                icon,
            });
        }
    }
    Ok(assets)
}

/// The appearance id a Contents.json entry's `appearances` key it with:
/// the default with none, a luminosity's measured id, and `None` for a
/// trait the store does not key, such as high contrast.
pub fn appearance_of(appearances: &[serde_json::Value]) -> Option<u16> {
    let mut id = 0;
    for entry in appearances {
        let name = match (
            entry.get("appearance").and_then(|v| v.as_str()),
            entry.get("value").and_then(|v| v.as_str()),
        ) {
            (Some("luminosity"), Some("any")) => "UIAppearanceAny",
            (Some("luminosity"), Some("dark")) => "UIAppearanceDark",
            (Some("luminosity"), Some("light")) => "UIAppearanceLight",
            _ => return None,
        };
        id = APPEARANCES.iter().find(|(n, _)| *n == name)?.1;
    }
    Some(id)
}

/// A Contents.json scale: "2x" is 2; a missing scale is 1.
pub fn parse_scale(scale: &str) -> u16 {
    scale.trim_end_matches('x').parse().unwrap_or(1)
}

/// Compile a catalog directory into a store.
pub fn compile_catalog(dir: &Path, platform: &str, min_os: &str) -> Result<Compiled> {
    let assets = walk(dir)?;
    let ids = identifiers(assets.iter().map(|a| a.name.as_str()));
    let car = build_store(&assets, &Extra::default(), &ids, platform, min_os)?;
    let names = assets.iter().map(|a| a.name.clone()).collect();
    Ok(Compiled { car, names })
}

/// Answer an `actool` invocation: compile the named catalogs into the
/// `--compile` store, draw the app icons it names, and write the Info.plist
/// fragment the build merges.
pub fn run(args: &[String]) -> Result<()> {
    let out = value(args, "--compile").ok_or_else(|| Error::msg("actool needs --compile"))?;
    let inputs: Vec<&Path> = args
        .iter()
        .map(Path::new)
        .filter(|a| {
            a.extension().is_some_and(|e| e == "xcassets")
                || (a.extension().is_some_and(|e| e == "icon") && a.is_dir())
        })
        .collect();
    let (catalogs, composed): (Vec<&Path>, Vec<&Path>) = inputs
        .iter()
        .partition(|input| input.extension().is_some_and(|e| e == "xcassets"));
    if inputs.is_empty() {
        return Err(Error::msg("actool needs an .xcassets or .icon input"));
    }
    let platform = value(args, "--platform").unwrap_or("iphoneos");
    let min_os = value(args, "--minimum-deployment-target").unwrap_or("17.0");
    // A build's catalogs merge into one store: the first catalog's asset
    // wins a name a later catalog carries too, the priority order Apple's
    // actool reads its --compile inputs in. Compiling each catalog to its
    // own store and keeping the last would leave the earlier assets' code
    // reading names the store lost.
    let mut assets: Vec<Asset> = Vec::new();
    for input in &catalogs {
        for asset in walk(input)? {
            if !assets.iter().any(|a| a.name == asset.name) {
                assets.push(asset);
            }
        }
    }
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
    let bundle = file.parent().unwrap_or(Path::new("."));

    // The app icons: an icon set of a catalog, or an Icon Composer icon,
    // named for its folder. A catalog's set wins a name both carry: its
    // images are drawn flat already, where the icon's are a flattening.
    let mut available: BTreeMap<String, Option<&Path>> = composed
        .iter()
        .map(|icon| {
            let name = icon.file_stem().unwrap_or_default().to_string_lossy();
            (name.into_owned(), Some(*icon))
        })
        .collect();
    for asset in assets.iter().filter(|a| a.icon) {
        available.insert(asset.name.clone(), None);
    }
    let primary = value(args, "--app-icon").filter(|name| available.contains_key(*name));
    let mut alternates = flag_values(args, "--alternate-app-icon");
    if args.iter().any(|a| a == "--include-all-app-icons") {
        alternates.extend(available.keys().cloned());
    }
    alternates.retain(|name| Some(name.as_str()) != primary && available.contains_key(name));
    alternates.sort();
    alternates.dedup();
    let wanted: Vec<String> = primary
        .map(str::to_owned)
        .into_iter()
        .chain(alternates.iter().cloned())
        .collect();

    // Every icon is drawn flat into the files its keys name, for systems
    // before iOS 26 and the places that show a picture.
    let mut squares: BTreeMap<String, icons::Square> = BTreeMap::new();
    for name in &wanted {
        let square = match available[name] {
            Some(icon) => composer::render(icon)?,
            None => {
                let asset = assets.iter().find(|a| a.icon && &a.name == name);
                let source = asset
                    .and_then(icons::source)
                    .ok_or_else(|| Error::msg(format!("{name}: app icon needs a PNG image")))?;
                icons::decode(name, source)?
            }
        };
        icons::emit(bundle, name, &square)?;
        squares.insert(name.clone(), square);
    }

    // An Icon Composer icon is compiled into the store too, as Xcode 26
    // compiles it: iOS 26 draws the icon, its glass and its dark and tinted
    // looks from these renditions. One that cannot be read is drawn into
    // its files alone.
    let mut documents: Vec<(String, layered::Document)> = Vec::new();
    for name in &wanted {
        if let Some(Some(path)) = available.get(name) {
            match layered::Document::read(path, name) {
                Ok(document) => documents.push((name.clone(), document)),
                Err(e) => eprintln!("warning: {name}: {e}; the icon is drawn into its files only"),
            }
        }
    }
    let mut extra = Extra::default();
    for (_, document) in &documents {
        extra.facets.extend(document.facets());
    }
    let ids = identifiers(
        assets
            .iter()
            .map(|a| a.name.as_str())
            .chain(extra.facets.iter().map(|(name, _)| name.as_str())),
    );
    let mut named: BTreeSet<String> = BTreeSet::new();
    for (name, document) in &documents {
        let id = |n: &str| ids.get(n).copied().unwrap_or(0);
        match document.renditions(&id) {
            Ok(renditions) => extra.renditions.extend(renditions),
            Err(e) => {
                eprintln!("warning: {name}: {e}; the icon is drawn into its files only");
                continue;
            }
        }
        let icon_id = id(name);
        let image = icon_image_csi(
            &format!("{name}1024x1024_UIAppearanceAny_00000000-0000-0000-0000-000000000000-0-0000000000000000.png"),
            &squares[name],
        )?;
        // Per idiom, the index of the icon's sizes and its one image.
        for idiom in [1u16, 2] {
            extra.renditions.push(layered::Keyed {
                attrs: vec![
                    (ATTR_SCALE, 1),
                    (ATTR_IDIOM, idiom),
                    (ATTR_IDENTIFIER, icon_id),
                    (1, 85),
                    (2, layered::PART_MULTISIZED_IMAGE),
                ],
                payload: multisized_csi(name),
            });
            extra.renditions.push(layered::Keyed {
                attrs: vec![
                    (ATTR_SCALE, 1),
                    (ATTR_IDIOM, idiom),
                    (9, 1),
                    (ATTR_IDENTIFIER, icon_id),
                    (1, 85),
                    (2, layered::PART_ICON_IMAGE),
                ],
                payload: image.clone(),
            });
        }
        named.insert(name.clone());
    }

    if !assets.is_empty() || !extra.renditions.is_empty() {
        let car = build_store(&assets, &extra, &ids, platform, min_os)?;
        std::fs::write(&file, &car)
            .map_err(|e| Error::msg(format!("cannot write {}: {e}", file.display())))?;
    }
    // `XTOOL_ACTOOL_LOOSE_IMAGES=0` leaves the images to the store alone,
    // the way Xcode's bundle carries them: what checks UIKit finds them
    // there.
    if std::env::var_os("XTOOL_ACTOOL_LOOSE_IMAGES").is_none_or(|v| v != "0") {
        emit_bundle_images(bundle, &assets)?;
    }
    if let Some(path) = value(args, "--output-partial-info-plist") {
        write_partial_plist(Path::new(path), primary, &alternates, &named)?;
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
        let backwards = args
            .iter()
            .any(|arg| arg == "--generate-asset-symbol-backwards-deployment-support")
            || needs_backwards_symbols(min_os);
        write_asset_symbols(Path::new(path), &catalogs, bundle, &file, backwards)?;
    }
    Ok(())
}

/// Publish PNGs under their runtime names as well as writing the catalog.
/// UIKit and SpriteKit support these bundle lookups directly. CoreUI's file
/// lookup still differs from its byte API for our catalog; these files provide
/// the working image path until that interoperability issue is resolved.
fn emit_bundle_images(dir: &Path, assets: &[Asset]) -> Result<()> {
    let mut written = BTreeSet::new();
    for asset in assets {
        if asset.icon {
            continue;
        }
        if !Path::new(&asset.name)
            .components()
            .all(|c| matches!(c, std::path::Component::Normal(_)))
        {
            return Err(Error::msg(format!("invalid asset name: {}", asset.name)));
        }
        for rendition in &asset.renditions {
            let Some(source) = &rendition.source_png else {
                continue;
            };
            if !rendition.default_appearance {
                continue;
            }
            let idiom = match rendition.idiom.as_str() {
                "universal" => "",
                "iphone" => "~iphone",
                "ipad" => "~ipad",
                _ => continue,
            };
            let scale = match rendition.scale {
                1 => String::new(),
                n => format!("@{n}x"),
            };
            let path = dir.join(format!("{}{scale}{idiom}.png", asset.name));
            if written.insert(path.clone()) {
                std::fs::create_dir_all(path.parent().unwrap_or(dir))?;
                std::fs::write(path, source)?;
            }
        }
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
    backwards: bool,
) -> Result<()> {
    let text = swift_asset_symbols(catalogs, bundle, backwards);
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

/// Whether a target that deploys to `version` needs the asset symbols'
/// backwards deployment support: `ImageResource` and the initializers that
/// take one arrived in iOS 17.
pub fn needs_backwards_symbols(version: &str) -> bool {
    version
        .split('.')
        .next()
        .and_then(|major| major.trim().parse::<u32>().ok())
        .is_some_and(|major| major < 17)
}

/// Xcode's "Backwards Deployment Support" for asset symbols: an
/// `ImageResource` of the module's own, which the generated members are
/// of, and the `UIImage` and SwiftUI `Image` initializers that take it.
/// A target that deploys before iOS 17 reads `UIImage(resource: .name)`
/// and `Image(.name)` through these: the SDK's own arrive in iOS 17.
const BACKWARDS_SUPPORT: &str = r#"
// MARK: - Backwards Deployment Support -

/// An asset catalog image resource, for a deployment before the SDK's.
struct ImageResource: Swift.Hashable, Swift.Sendable {
    /// The asset catalog image's name.
    fileprivate let name: Swift.String

    /// The bundle whose asset catalog holds the image.
    fileprivate let bundle: Foundation.Bundle

    init(name: Swift.String, bundle: Foundation.Bundle) {
        self.name = name
        self.bundle = bundle
    }
}

extension UIKit.UIImage {
    /// Initialize a `UIImage` with an image resource.
    convenience init(resource: ImageResource) {
        self.init(named: resource.name, in: resource.bundle, compatibleWith: nil)!
    }
}

@available(iOS 13.0, macOS 10.15, tvOS 13.0, watchOS 6.0, *)
extension SwiftUI.Image {
    /// Initialize an `Image` with an image resource.
    init(_ resource: ImageResource) {
        self.init(resource.name, bundle: resource.bundle)
    }
}
"#;

/// The Swift of the generated asset symbols: the UIImage members Xcode
/// writes ungated and the SwiftUI ones gated to where `ImageResource`
/// exists, the image lookup riding the accessors' bundle - `.main` for a
/// target built into an app, `.module` for a package's resources. With
/// `backwards`, the members are of the module's own `ImageResource`,
/// which [`BACKWARDS_SUPPORT`] declares, and are not gated.
pub fn swift_asset_symbols(catalogs: &[impl AsRef<Path>], bundle: &str, backwards: bool) -> String {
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
    let mut out = String::from("import Foundation\nimport SwiftUI\nimport UIKit\n\n");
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
        if backwards {
            ""
        } else {
            "@available(iOS 17.0, macOS 14.0, tvOS 17.0, watchOS 10.0, visionOS 1.0, *)\n"
        },
        &|id, runtime| {
            format!(
                "    static var {id}: ImageResource {{ \
                 ImageResource(name: \"{runtime}\", bundle: .{bundle}) }}\n"
            )
        },
        &images,
    );
    if backwards {
        out.push_str(BACKWARDS_SUPPORT);
    }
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

/// The Info.plist fragment: the keys of the app icons the build drew.
pub fn write_partial_plist(
    path: &Path,
    primary: Option<&str>,
    alternates: &[String],
    stored: &BTreeSet<String>,
) -> Result<()> {
    let d = icons::plist(primary, alternates, stored);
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

/// Every value a repeated flag is given.
fn flag_values(args: &[String], flag: &str) -> Vec<String> {
    args.windows(2)
        .filter(|pair| pair[0] == flag)
        .map(|pair| pair[1].clone())
        .collect()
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

    fn test_png(marker: u8) -> Vec<u8> {
        let mut image = Vec::new();
        let mut encoder = png::Encoder::new(&mut image, 1, 1);
        encoder.set_color(png::ColorType::Rgb);
        encoder
            .write_header()
            .unwrap()
            .write_image_data(&[marker, 0, 0])
            .unwrap();
        image
    }
    use crate::car::Bom;

    fn temp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("xtool-actool-{name}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp");
        dir
    }

    /// A vector image set renders into bitmaps: a single-scale PDF at every
    /// scale, an SVG entry that names a scale at that one, and the result
    /// compiles into a store like any PNG set.
    #[test]
    fn vector_image_sets_render_into_bitmaps_at_their_scales() {
        let dir = temp("vector");
        let catalog = dir.join("Images.xcassets");
        let back = catalog.join("NavBarBack.imageset");
        let icon = catalog.join("Icon.imageset");
        std::fs::create_dir_all(&back).unwrap();
        std::fs::create_dir_all(&icon).unwrap();
        std::fs::write(
            back.join("Contents.json"),
            r#"{"images":[{"filename":"Back.pdf","idiom":"universal"}],"properties":{"template-rendering-intent":"template"}}"#,
        )
        .unwrap();
        // The smallest page a PDF can be: one object chain, offsets unchecked
        // by a reader that rebuilds a broken cross-reference table.
        std::fs::write(
            back.join("Back.pdf"),
            "%PDF-1.4\n1 0 obj << /Type /Catalog /Pages 2 0 R >> endobj\n2 0 obj << /Type /Pages /Kids [3 0 R] /Count 1 >> endobj\n3 0 obj << /Type /Page /Parent 2 0 R /MediaBox [0 0 12 10] >> endobj\ntrailer << /Root 1 0 R >>\n%%EOF\n",
        )
        .unwrap();
        std::fs::write(
            icon.join("Contents.json"),
            r#"{"images":[{"filename":"icon.svg","idiom":"universal","scale":"2x"}]}"#,
        )
        .unwrap();
        std::fs::write(
            icon.join("icon.svg"),
            r#"<svg xmlns="http://www.w3.org/2000/svg" width="8" height="8"/>"#,
        )
        .unwrap();
        let assets = walk(&catalog).unwrap();
        let scales = |name: &str| -> Vec<u16> {
            assets
                .iter()
                .find(|a| a.name == name)
                .unwrap()
                .renditions
                .iter()
                .map(|r| r.scale)
                .collect()
        };
        assert_eq!(scales("NavBarBack"), [1, 2, 3]);
        assert_eq!(scales("Icon"), [2]);
        let back = assets.iter().find(|a| a.name == "NavBarBack").unwrap();
        // The 3x bitmap is the page's 12x10 points, three times over.
        let csi = &back.renditions[2].payload;
        assert_eq!(u32::from_le_bytes(csi[12..16].try_into().unwrap()), 36);
        assert_eq!(u32::from_le_bytes(csi[16..20].try_into().unwrap()), 30);
        let ids = identifiers(assets.iter().map(|a| a.name.as_str()));
        assert!(build_store(&assets, &Extra::default(), &ids, "iphoneos", "15.0").is_ok());
        let _ = std::fs::remove_dir_all(&dir);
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
                std::fs::write(set.join("p.png"), test_png(marker)).expect("png");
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
            let key = name.as_bytes().to_vec();
            assert!(facets.contains(&key), "{name} names no facet: {facets:?}");
        }
        // The first catalog's asset wins the shared name: "Shared" is
        // identifier 3 of the sorted names, and its rendition carries
        // catalog A's red pixel value in its native CSI payload.
        let renditions = bom.records("RENDITIONS", true).unwrap();
        let shared = renditions
            .iter()
            .find(|(key, _)| key_identifier(key) == layered::name_identifier("Shared"))
            .expect("the shared name's rendition");
        assert!(
            csi_pixels(shared.1).ends_with(&[0, 0, b'A', 255]),
            "the first catalog wins"
        );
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
        assert_eq!(facets[0].0, b"AppIcon");
        assert_eq!(
            facets[0].1,
            [
                0u16,
                0,
                3,
                1,
                85,
                2,
                181,
                17,
                layered::name_identifier("AppIcon")
            ]
            .iter()
            .flat_map(|w| w.to_le_bytes())
            .collect::<Vec<u8>>()
        );
        // The rendition: the slot array's identifier, scale and type slots.
        let rends = bom.records("RENDITIONS", true).unwrap();
        assert_eq!(rends.len(), 1);
        assert_eq!(
            rends[0].0,
            rendition_key(0, 1, 0, 0, layered::name_identifier("AppIcon"))
        );
        assert_eq!(&rends[0].1[..4], b"ISTC");
        // The header stamp: the measured first bytes.
        assert_eq!(&bom.block("CARHEADER").unwrap().unwrap()[..4], b"RATC");
        let header = car::CarHeader::parse(bom.block("CARHEADER").unwrap().unwrap()).unwrap();
        assert_eq!(header.rendition_count as usize, rends.len());
        assert_eq!(header.schema_version, 2);
        assert_eq!(header.color_space_id, 1);
        assert_eq!(header.key_semantics, 2);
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
        // Two color renditions of an Xcode 26 catalog for iOS, byte for byte:
        // a Display P3 color and an extended gray.
        let measured = |name: &str, tail: &str| {
            let mut p = vec![0u8; 168];
            p[..4].copy_from_slice(b"ISTC");
            p[4..8].copy_from_slice(&1u32.to_le_bytes());
            p[36..40].copy_from_slice(&1009u32.to_le_bytes());
            p[40..40 + name.len()].copy_from_slice(name.as_bytes());
            p.extend(hex::decode(tail).unwrap());
            p
        };
        let narrow = |v: f32| f64::from(v);
        assert_eq!(
            istc_color(
                "AppIcon_Assets/Color-3",
                3,
                &[narrow(0.651), narrow(0.242), narrow(0.441), 1.0]
            ),
            measured(
                "AppIcon_Assets/Color-3",
                "1c000000010000000000000030000000ec030000080000000000000000000000ee0300000400000001000000524c4f4301000000030000000400000000000000fed4e43f00000020dbf9ce3f000000205839dc3f000000000000f03f"
            )
        );
        assert_eq!(
            istc_color("AppIcon_Assets/Color-1", 6, &[1.0, 1.0]),
            measured(
                "AppIcon_Assets/Color-1",
                "1c000000010000000000000020000000ec030000080000000000000000000000ee0300000400000001000000524c4f43010000000600000002000000000000000000f03f000000000000f03f"
            )
        );
    }

    #[test]
    fn a_colorset_entry_reads_its_space_and_components() {
        let entry = |json: &str| color_of(&serde_json::from_str(json).unwrap());
        assert_eq!(
            entry(
                r#"{"color":{"color-space":"display-p3","components":{"red":"0x33","green":"0.500","blue":"255","alpha":"1.000"}},"idiom":"universal"}"#
            ),
            Some((3, vec![0.2, 0.5, 1.0, 1.0]))
        );
        assert_eq!(
            entry(
                r#"{"color":{"color-space":"gray-gamma-22","components":{"white":"0.25","alpha":"0.5"}}}"#
            ),
            Some((2, vec![0.25, 0.5]))
        );
        assert_eq!(
            entry(r#"{"color":{"platform":"ios","reference":"systemBlueColor"}}"#),
            None
        );
    }

    #[test]
    fn the_partial_plist_names_the_icon() {
        let dir = temp("plist");
        icon_catalog(&dir);
        let compiled =
            compile_catalog(&dir.join("Assets.xcassets"), "iphoneos", "17.0").expect("car");
        assert_eq!(compiled.names, ["AppIcon"]);
        let out = dir.join("partial.plist");
        write_partial_plist(&out, Some("AppIcon"), &[], &BTreeSet::new()).expect("plist");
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
            assert!(pixels
                .as_chunks::<3>()
                .0
                .iter()
                .all(|rgb| *rgb == [12, 34, 56]));
        }
    }

    /// The RGB of one pixel of a PNG the icon files hold.
    fn icon_pixel(path: &Path, x: usize, y: usize) -> [u8; 3] {
        let mut reader =
            png::Decoder::new(std::io::BufReader::new(std::fs::File::open(path).unwrap()))
                .read_info()
                .unwrap();
        let mut pixels = vec![0; reader.output_buffer_size().unwrap()];
        let info = reader.next_frame(&mut pixels).unwrap();
        assert_eq!(info.color_type, png::ColorType::Rgb);
        let at = (y * info.width as usize + x) * 3;
        [pixels[at], pixels[at + 1], pixels[at + 2]]
    }

    /// An Icon Composer icon's icon files name it in the plist's keys, its
    /// layers drawn over its background: its layer's fill paints the art.
    #[test]
    fn a_group_scales_and_moves_its_layers_about_the_centre() {
        let dir = tempfile::tempdir().unwrap();
        let icon = dir.path().join("Scaled.icon");
        std::fs::create_dir_all(icon.join("Assets")).unwrap();
        std::fs::write(
            icon.join("Assets/square.svg"),
            r##"<svg width="256" height="256" xmlns="http://www.w3.org/2000/svg"><rect width="256" height="256" fill="#00f"/></svg>"##,
        )
        .unwrap();
        // A 256-point square the layer scales by 1.5 and moves 20 points
        // down, in a group that doubles both and moves it 100 points right:
        // 768 points wide, its centre at (612, 552), its corner at (228, 168).
        std::fs::write(
            icon.join("icon.json"),
            r#"{
              "fill": {"solid": "srgb:1.00000,0.00000,0.00000,1.00000"},
              "groups": [{
                "position": {"scale": 2, "translation-in-points": [100, 0]},
                "layers": [{"image-name": "square.svg", "name": "square",
                  "position": {"scale": 1.5, "translation-in-points": [0, 20]}}]
              }]
            }"#,
        )
        .unwrap();
        let square = composer::render(&icon).unwrap();
        let at = |x: usize, y: usize| {
            let i = (y * square.side + x) * 3;
            [square.rgb[i], square.rgb[i + 1], square.rgb[i + 2]]
        };
        assert_eq!(at(612, 552), [0, 0, 255]);
        assert_eq!(at(232, 172), [0, 0, 255], "the square's top left corner");
        assert_eq!(at(222, 300), [255, 0, 0], "left of the square");
        assert_eq!(at(612, 162), [255, 0, 0], "above the square");
    }

    #[test]
    fn an_icon_composer_icon_flattens_into_the_files_its_keys_name() {
        let dir = tempfile::tempdir().unwrap();
        let brand = dir.path().join("Brand.icon");
        std::fs::create_dir_all(brand.join("Assets")).unwrap();
        // A 512-point square in the middle of the 1024-point canvas, white
        // art the layer paints blue, over a red background. The hidden
        // group's image is never read.
        std::fs::write(
            brand.join("Assets/square.svg"),
            r##"<svg width="512" height="512" xmlns="http://www.w3.org/2000/svg"><rect width="512" height="512" fill="#fff"/></svg>"##,
        )
        .unwrap();
        std::fs::write(
            brand.join("icon.json"),
            r#"{
              "fill": {"solid": "srgb:1.00000,0.00000,0.00000,1.00000"},
              "groups": [
                {"layers": [{"image-name": "square.svg", "name": "square",
                  "fill-specializations": [
                    {"value": {"solid": "srgb:0.00000,0.00000,1.00000,1.00000"}},
                    {"appearance": "dark", "value": "none"}]}]},
                {"hidden": true, "layers": [{"image-name": "missing.png", "name": "gone"}]}
              ],
              "supported-platforms": {"squares": ["iOS"]}
            }"#,
        )
        .unwrap();
        let other = dir.path().join("Other.icon");
        std::fs::create_dir_all(&other).unwrap();
        std::fs::write(
            other.join("icon.json"),
            r#"{"fill": {"solid": "gray:0.00000,1.00000"}, "groups": []}"#,
        )
        .unwrap();
        let out = dir.path().join("out");
        std::fs::create_dir_all(&out).unwrap();
        let plist = dir.path().join("partial.plist");
        run(&[
            "--compile".into(),
            out.display().to_string(),
            "--app-icon".into(),
            "Brand".into(),
            "--alternate-app-icon".into(),
            "Other".into(),
            "--output-partial-info-plist".into(),
            plist.display().to_string(),
            brand.display().to_string(),
            other.display().to_string(),
        ])
        .unwrap();
        // The icons are compiled into the store as well: per appearance a
        // stack, and for Brand a group of its one layer.
        let store = std::fs::read(out.join("Assets.car")).unwrap();
        let bom = Bom::parse(&store).unwrap();
        let facets: Vec<String> = bom
            .records("FACETKEYS", true)
            .unwrap()
            .iter()
            .map(|(k, _)| String::from_utf8_lossy(k).into_owned())
            .collect();
        for name in ["Brand", "Brand/Group", "Brand_Assets/square", "Other"] {
            assert!(facets.iter().any(|f| f == name), "{name} in {facets:?}");
        }
        let stacks = bom
            .records("RENDITIONS", true)
            .unwrap()
            .iter()
            .filter(|(k, _)| {
                let at = slot_of(2) * 2;
                u16::from_le_bytes([k[at], k[at + 1]]) == layered::PART_ICON_STACK
            })
            .count();
        assert_eq!(stacks, 6, "light, dark and tinted, for each icon");
        let brand_file = out.join("Brand60x60@2x.png");
        assert_eq!(icon_pixel(&brand_file, 60, 60), [0, 0, 255]);
        assert_eq!(icon_pixel(&brand_file, 10, 10), [255, 0, 0]);
        assert_eq!(
            icon_pixel(&out.join("Other83.5x83.5@2x~ipad.png"), 80, 80),
            [0, 0, 0]
        );

        let keys = plist::Value::from_file(&plist).unwrap();
        let files = |icons: &str, path: &[&str]| -> Vec<String> {
            let mut value = keys.as_dictionary().unwrap().get(icons).unwrap();
            for key in path {
                value = value.as_dictionary().unwrap().get(key).unwrap();
            }
            value
                .as_dictionary()
                .unwrap()
                .get("CFBundleIconFiles")
                .unwrap()
                .as_array()
                .unwrap()
                .iter()
                .map(|v| v.as_string().unwrap().to_owned())
                .collect()
        };
        assert_eq!(
            files("CFBundleIcons", &["CFBundlePrimaryIcon"]),
            ["Brand60x60"]
        );
        assert_eq!(
            files("CFBundleIcons", &["CFBundleAlternateIcons", "Other"]),
            ["Other60x60"]
        );
        let icon_name = |path: &[&str]| {
            let mut value = keys.as_dictionary().unwrap().get("CFBundleIcons").unwrap();
            for key in path {
                value = value.as_dictionary().unwrap().get(key).unwrap();
            }
            value
                .as_dictionary()
                .unwrap()
                .get("CFBundleIconName")
                .and_then(plist::Value::as_string)
                .map(str::to_owned)
        };
        assert_eq!(
            icon_name(&["CFBundlePrimaryIcon"]).as_deref(),
            Some("Brand")
        );
        assert_eq!(
            icon_name(&["CFBundleAlternateIcons", "Other"]).as_deref(),
            Some("Other")
        );
        assert_eq!(
            files("CFBundleIcons~ipad", &["CFBundleAlternateIcons", "Other"]),
            ["Other76x76", "Other83.5x83.5"]
        );
    }

    /// A build that includes every app icon keys each one as an alternate,
    /// and a catalog's icon set wins the name of an Icon Composer icon.
    #[test]
    fn including_every_app_icon_keys_the_catalogs_and_the_composed_ones() {
        let dir = tempfile::tempdir().unwrap();
        icon_catalog(dir.path());
        for name in ["AppIcon", "Extra"] {
            let icon = dir.path().join(format!("{name}.icon"));
            std::fs::create_dir_all(&icon).unwrap();
            std::fs::write(
                icon.join("icon.json"),
                r#"{"fill": {"solid": "srgb:0.00000,1.00000,0.00000,1.00000"}}"#,
            )
            .unwrap();
        }
        let plist = dir.path().join("partial.plist");
        run(&[
            "--compile".into(),
            dir.path().join("Assets.car").display().to_string(),
            "--app-icon".into(),
            "AppIcon".into(),
            "--include-all-app-icons".into(),
            "--output-partial-info-plist".into(),
            plist.display().to_string(),
            dir.path().join("Assets.xcassets").display().to_string(),
            dir.path().join("AppIcon.icon").display().to_string(),
            dir.path().join("Extra.icon").display().to_string(),
        ])
        .unwrap();
        assert!(dir.path().join("Assets.car").exists());
        assert_eq!(
            icon_pixel(&dir.path().join("AppIcon60x60@3x.png"), 90, 90),
            [12, 34, 56]
        );
        assert_eq!(
            icon_pixel(&dir.path().join("Extra60x60@3x.png"), 90, 90),
            [0, 255, 0]
        );
        let keys = plist::Value::from_file(&plist).unwrap();
        let alternates: Vec<&String> = keys
            .as_dictionary()
            .unwrap()
            .get("CFBundleIcons")
            .and_then(|v| v.as_dictionary())
            .and_then(|d| d.get("CFBundleAlternateIcons"))
            .and_then(|v| v.as_dictionary())
            .unwrap()
            .keys()
            .collect();
        assert_eq!(alternates, ["Extra"]);
    }

    #[test]
    fn scales_and_appearances_parse_as_measured() {
        assert_eq!(parse_scale("2x"), 2);
        assert_eq!(parse_scale("3x"), 3);
        let traits = |json: &str| appearance_of(&serde_json::from_str::<Vec<_>>(json).unwrap());
        assert_eq!(traits("[]"), Some(0));
        assert_eq!(
            traits(r#"[{"appearance":"luminosity","value":"dark"}]"#),
            Some(1)
        );
        assert_eq!(
            traits(r#"[{"appearance":"luminosity","value":"light"}]"#),
            Some(4)
        );
        assert_eq!(
            traits(r#"[{"appearance":"contrast","value":"high"}]"#),
            None
        );
        assert_eq!(idiom_id("ipad"), Some(2));
        assert_eq!(idiom_id("watch"), None);
        assert_eq!(bitmap_key(8180), 8180);
    }

    #[test]
    fn image_csi_carries_native_metadata_and_premultiplied_pixels() {
        let mut source = Vec::new();
        let mut encoder = png::Encoder::new(&mut source, 2, 1);
        encoder.set_color(png::ColorType::Rgba);
        encoder
            .write_header()
            .unwrap()
            .write_image_data(&[200, 100, 50, 128, 9, 8, 7, 0])
            .unwrap();
        let data = image_csi("probe", 2, &source).unwrap();
        assert_eq!(&data[..4], b"ISTC");
        let header = car::CsiHeader::parse(&data).unwrap();
        assert_eq!((header.width, header.height, header.scale), (2, 1, 200));
        assert_eq!(
            (header.name.as_str(), header.pixel_format.as_str()),
            ("probe", "ARGB")
        );
        assert_eq!(header.layout, 12);
        assert_eq!(
            header.rend_len as usize,
            data.len() - 184 - header.tlv_length as usize
        );
        let metadata = car::tlvs(&data, 184, 184 + header.tlv_length as usize).unwrap();
        assert_eq!(
            metadata.iter().map(|v| v.tag).collect::<Vec<_>>(),
            [1001, 1004, 1006, 1007]
        );
        let payload = &data[184 + header.tlv_length as usize..];
        assert_eq!(
            unpack_celm(payload, 8),
            [vec![25, 50, 100, 128, 0, 0, 0, 0]]
        );
        assert!(image_csi("broken", 1, b"not a PNG")
            .unwrap_err()
            .to_string()
            .contains("broken"));
    }

    /// A CELM payload's chunks, decompressed, checking each chunk's row
    /// count against its bytes.
    fn unpack_celm(payload: &[u8], row_bytes: usize) -> Vec<Vec<u8>> {
        let word = |at: usize| u32::from_le_bytes(payload[at..at + 4].try_into().unwrap());
        assert_eq!((&payload[..4], word(4), word(8)), (&b"MLEC"[..], 3, 4));
        let mut at = 16;
        let mut chunks = Vec::new();
        for _ in 0..word(12) {
            assert_eq!(&payload[at..at + 4], b"KCBC");
            assert_eq!((word(at + 4), word(at + 8)), (0, 0));
            let (rows, len) = (word(at + 12) as usize, word(at + 16) as usize);
            let mut rows_bytes = Vec::new();
            lzfse_rust::decode_bytes(&payload[at + 20..at + 20 + len], &mut rows_bytes).unwrap();
            assert_eq!(rows_bytes.len(), rows * row_bytes);
            chunks.push(rows_bytes);
            at += 20 + len;
        }
        assert_eq!(at, payload.len());
        chunks
    }

    /// A bitmap rendition's premultiplied BGRA pixels.
    fn csi_pixels(csi: &[u8]) -> Vec<u8> {
        let header = car::CsiHeader::parse(csi).unwrap();
        let payload = &csi[184 + header.tlv_length as usize..];
        unpack_celm(payload, header.width as usize * 4).concat()
    }

    #[test]
    fn a_bitmap_compresses_in_chunks_of_a_third_of_its_rows() {
        let pixels: Vec<u8> = (0..7 * 12).map(|i| (i * 7 % 256) as u8).collect();
        let payload = celm(&pixels, 12, 7).unwrap();
        let chunks = unpack_celm(&payload, 12);
        assert_eq!(
            chunks.iter().map(|c| c.len() / 12).collect::<Vec<_>>(),
            [2, 2, 2, 1]
        );
        assert_eq!(chunks.concat(), pixels);
        let one_row = celm(&pixels[..12], 12, 1).unwrap();
        assert_eq!(unpack_celm(&one_row, 12), [pixels[..12].to_vec()]);
    }

    #[test]
    fn catalog_groups_keep_namespace_names_and_bitmap_scale_masks() {
        let dir = tempfile::tempdir().unwrap();
        let catalog = dir.path().join("Assets.xcassets");
        for (folder, namespace) in [("Plain", false), ("Names", true)] {
            let group = catalog.join(folder);
            std::fs::create_dir_all(&group).unwrap();
            std::fs::write(
                group.join("Contents.json"),
                format!(r#"{{"properties":{{"provides-namespace":{namespace}}}}}"#),
            )
            .unwrap();
            let set = group.join("hero.imageset");
            std::fs::create_dir_all(&set).unwrap();
            std::fs::write(set.join("Contents.json"), r#"{"images":[{"filename":"p.png","scale":"1x"},{"filename":"p.png","scale":"2x"}]}"#).unwrap();
            std::fs::write(set.join("p.png"), test_png(45)).unwrap();
        }
        let compiled = compile_catalog(&catalog, "iphoneos", "17.0").unwrap();
        assert_eq!(compiled.names, ["Names/hero", "hero"]);
        let bom = Bom::parse(&compiled.car).unwrap();
        assert_eq!(bom.tree("FACETKEYS").unwrap().unwrap().key_len, -1);
        for (name, value) in bom.records("FACETKEYS", true).unwrap() {
            assert!(!name.ends_with(&[0]));
            let facet = car::KeyToken::parse(value).unwrap();
            assert!(facet.attrs.contains(&(1, 85)) && facet.attrs.contains(&(2, 181)));
        }
        for (word, list) in bom.bitmap_records("BITMAPKEYS").unwrap() {
            let expected_id = word as u16;
            assert_eq!(u32::from_le_bytes(list[..4].try_into().unwrap()), 1);
            assert!([
                layered::name_identifier("Names/hero"),
                layered::name_identifier("hero")
            ]
            .contains(&expected_id));
            // Apple's iOS header: 44 bytes of masks, one per key attribute.
            assert_eq!(u32::from_le_bytes(list[8..12].try_into().unwrap()), 44);
            assert_eq!(u32::from_le_bytes(list[12..16].try_into().unwrap()), 10);
            let appearance = 16 + slot_of(7) * 4;
            assert_eq!(
                u32::from_le_bytes(list[appearance..appearance + 4].try_into().unwrap()),
                u32::MAX
            );
            let at = 16 + slot_of(12) * 4;
            assert_eq!(u32::from_le_bytes(list[at..at + 4].try_into().unwrap()), 6);
        }
        let output = dir.path().join("bundle");
        std::fs::create_dir(&output).unwrap();
        run(&[
            "--compile".into(),
            output.display().to_string(),
            catalog.display().to_string(),
        ])
        .unwrap();
        for name in [
            "hero.png",
            "hero@2x.png",
            "Names/hero.png",
            "Names/hero@2x.png",
        ] {
            assert_eq!(std::fs::read(output.join(name)).unwrap(), test_png(45));
        }
    }

    #[test]
    fn bundle_images_keep_device_suffixes_and_skip_icons_and_appearance_variants() {
        let dir = tempfile::tempdir().unwrap();
        let set = dir.path().join("Assets.xcassets/hero.imageset");
        std::fs::create_dir_all(&set).unwrap();
        std::fs::write(
            set.join("Contents.json"),
            r#"{"images":[
          {"filename":"iphone.png","idiom":"iphone","scale":"2x"},
          {"filename":"ipad.png","idiom":"ipad","scale":"2x"},
          {"filename":"dark.png","idiom":"iphone","scale":"2x","appearances":[{"appearance":"luminosity","value":"dark"}]}
        ]}"#,
        )
        .unwrap();
        for (file, marker) in [("iphone.png", 20), ("ipad.png", 30), ("dark.png", 40)] {
            std::fs::write(set.join(file), test_png(marker)).unwrap();
        }
        let mut assets = walk(set.parent().unwrap()).unwrap();
        let out = dir.path().join("out");
        emit_bundle_images(&out, &assets).unwrap();
        assert_eq!(
            std::fs::read(out.join("hero@2x~iphone.png")).unwrap(),
            test_png(20)
        );
        assert_eq!(
            std::fs::read(out.join("hero@2x~ipad.png")).unwrap(),
            test_png(30)
        );
        assert!(!out.join("hero.png").exists());
        // An app icon set's images are the icon files' source alone.
        assets[0].icon = true;
        emit_bundle_images(&dir.path().join("icons"), &assets).unwrap();
        assert!(!dir.path().join("icons").exists());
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
            .join("Picker.build");
        let code = intermediates
            .join("Release-iphoneos-arm64")
            .join("Picker-t.build");
        // The code target's dir stands empty of DerivedSources: the store
        // job runs before its compile job creates the tree, and the copy
        // must land for the compile to read it.
        let bundle = intermediates
            .join("Release-iphoneos-arm64")
            .join("Picker_Picker-b.build");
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
        std::fs::write(set.join("arrow.png"), test_png(0)).expect("png");
        let products = dir
            .join("out")
            .join("Products")
            .join("Release-iphoneos-arm64");
        std::fs::create_dir_all(&products).expect("products");
        // Swift Build's job pre-creates the thinned bundle directory and
        // hands it to --compile; the store lands inside it.
        std::fs::create_dir_all(products.join("Picker_Picker.bundle"))
            .expect("the thinned bundle dir");
        run(&[
            "--compile".to_owned(),
            products.join("Picker_Picker.bundle").display().to_string(),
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

    /// Signal deploys to iOS 15 and reads `UIImage(resource: .visible)`:
    /// the members are of the module's own `ImageResource` there, ungated,
    /// and the file declares the initializers that take one.
    #[test]
    fn a_target_before_ios_17_takes_the_backwards_deployment_support() {
        assert!(needs_backwards_symbols("15.0"));
        assert!(needs_backwards_symbols("16"));
        assert!(!needs_backwards_symbols("17.0"));
        assert!(!needs_backwards_symbols("27.1"));
        let dir = tempfile::tempdir().unwrap();
        let catalog = dir.path().join("Assets.xcassets");
        std::fs::create_dir_all(catalog.join("visible.imageset")).unwrap();
        let backwards = swift_asset_symbols(std::slice::from_ref(&catalog), "main", true);
        assert!(backwards.contains("struct ImageResource: Swift.Hashable, Swift.Sendable {"));
        assert!(backwards.contains("convenience init(resource: ImageResource) {"));
        assert!(!backwards.contains("@available(iOS 17.0"), "{backwards}");
        assert!(backwards.contains(
            "static var visible: ImageResource { ImageResource(name: \"visible\", bundle: .main) }"
        ));
        let current = swift_asset_symbols(&[catalog], "main", false);
        assert!(!current.contains("struct ImageResource"));
        assert!(current.contains("@available(iOS 17.0"));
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
        std::fs::write(set.join("arrow.png"), test_png(0)).expect("png");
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
