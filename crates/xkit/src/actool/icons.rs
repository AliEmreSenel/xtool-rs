//! File-based iOS app icons, alongside the compiled catalog.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Cursor;
use std::path::Path;

use plist::{Dictionary, Value};

use super::Asset;
use crate::{Error, Result};

/// The icon keys of an Info.plist: the primary icon, and the alternate
/// icons `UIApplication.setAlternateIconName` can switch the app to, each
/// naming the files [`emit`] writes, and, when the store carries it (in
/// `stored`), its name there: the system draws an icon of the store from
/// its layers.
pub(super) fn plist(
    primary: Option<&str>,
    alternates: &[String],
    stored: &BTreeSet<String>,
) -> Dictionary {
    let files = |icon_name: &str, names: &[String]| {
        let mut icon = Dictionary::new();
        icon.insert(
            "CFBundleIconFiles".into(),
            Value::Array(names.iter().cloned().map(Value::String).collect()),
        );
        if stored.contains(icon_name) {
            icon.insert("CFBundleIconName".into(), Value::String(icon_name.into()));
        }
        Value::Dictionary(icon)
    };
    let icons = |names: &dyn Fn(&str) -> Vec<String>| {
        let mut icons = Dictionary::new();
        if let Some(primary) = primary {
            icons.insert(
                "CFBundlePrimaryIcon".into(),
                files(primary, &names(primary)),
            );
        }
        if !alternates.is_empty() {
            let mut list = Dictionary::new();
            for name in alternates {
                list.insert(name.clone(), files(name, &names(name)));
            }
            icons.insert("CFBundleAlternateIcons".into(), Value::Dictionary(list));
        }
        Value::Dictionary(icons)
    };
    let mut d = Dictionary::new();
    if primary.is_none() && alternates.is_empty() {
        return d;
    }
    d.insert(
        "CFBundleIcons".into(),
        icons(&|name| vec![format!("{name}60x60")]),
    );
    d.insert(
        "CFBundleIcons~ipad".into(),
        icons(&|name| vec![format!("{name}76x76"), format!("{name}83.5x83.5")]),
    );
    d
}

/// The image an icon set's files are drawn from: its largest PNG of the
/// default appearance.
pub(super) fn source(icon: &Asset) -> Option<&[u8]> {
    icon.renditions
        .iter()
        .filter(|r| r.default_appearance)
        .filter_map(|r| r.source_png.as_deref())
        .filter(|p| p.starts_with(b"\x89PNG\r\n\x1a\n") && p.len() >= 24)
        .max_by_key(|p| u32::from_be_bytes(p[16..20].try_into().unwrap()))
}

/// An opaque square image: its side in pixels and its RGB bytes.
pub(super) struct Square {
    pub side: usize,
    pub rgb: Vec<u8>,
}

/// The square PNG an app icon is drawn from, as pixels.
pub(super) fn decode(name: &str, source: &[u8]) -> Result<Square> {
    let mut decoder = png::Decoder::new(Cursor::new(source));
    decoder.set_transformations(png::Transformations::normalize_to_color8());
    let mut reader = decoder
        .read_info()
        .map_err(|e| Error::msg(format!("{name}: app icon PNG: {e}")))?;
    let (w, h) = (reader.info().width as usize, reader.info().height as usize);
    if w == 0 || w != h || w > 4096 {
        return Err(Error::msg(format!(
            "{name}: an app icon must be a square PNG of at most 4096 pixels"
        )));
    }
    let size = reader
        .output_buffer_size()
        .ok_or_else(|| Error::msg(format!("{name}: app icon PNG is too large")))?;
    let mut pixels = vec![0; size];
    let info = reader
        .next_frame(&mut pixels)
        .map_err(|e| Error::msg(format!("{name}: app icon PNG: {e}")))?;
    let channels = info.color_type.samples();
    let rgb = pixels[..info.buffer_size()]
        .chunks_exact(channels)
        .flat_map(|p| match info.color_type {
            png::ColorType::Rgb | png::ColorType::Rgba => [p[0], p[1], p[2]],
            _ => [p[0]; 3],
        })
        .collect();
    Ok(Square { side: w, rgb })
}

/// The icon files' sizes in points, their scales, and whether an iPad
/// reads them.
const FILES: [(&str, usize, bool); 17] = [
    ("20", 2, false),
    ("20", 3, false),
    ("29", 2, false),
    ("29", 3, false),
    ("40", 2, false),
    ("40", 3, false),
    ("60", 2, false),
    ("60", 3, false),
    ("20", 1, true),
    ("20", 2, true),
    ("29", 1, true),
    ("29", 2, true),
    ("40", 1, true),
    ("40", 2, true),
    ("76", 1, true),
    ("76", 2, true),
    ("83.5", 2, true),
];

/// Write the icon files of the icon `name` into `dir`, at every size an
/// iPhone and an iPad read. The files are RGB: app icons are opaque.
pub(super) fn emit(dir: &Path, name: &str, icon: &Square) -> Result<()> {
    let side_of =
        |points: &str, scale: usize| (points.parse::<f64>().unwrap() * scale as f64) as usize;
    let largest = FILES
        .iter()
        .map(|(points, scale, _)| side_of(points, *scale))
        .max()
        .unwrap_or(1);
    // Halving first, by averaging each two-by-two block, leaves the same
    // averages a fraction of the work.
    let mut source: Vec<f32> = icon.rgb.iter().copied().map(f32::from).collect();
    let mut from = icon.side;
    while from.is_multiple_of(2) && from / 2 >= largest {
        source = halve(&source, from);
        from /= 2;
    }
    let mut drawn: BTreeMap<usize, Vec<u8>> = BTreeMap::new();
    for (points, scale, ipad) in FILES {
        let side = side_of(points, scale);
        let output = drawn.entry(side).or_insert_with(|| {
            resize(&source, from, side)
                .into_iter()
                .map(|c| c.round().clamp(0.0, 255.0) as u8)
                .collect()
        });
        let suffix = if ipad { "~ipad" } else { "" };
        let scale_suffix = if scale == 1 {
            String::new()
        } else {
            format!("@{scale}x")
        };
        let path = dir.join(format!("{name}{points}x{points}{scale_suffix}{suffix}.png"));
        let mut encoder = png::Encoder::new(std::fs::File::create(path)?, side as u32, side as u32);
        encoder.set_color(png::ColorType::Rgb);
        encoder.set_depth(png::BitDepth::Eight);
        encoder
            .write_header()
            .and_then(|mut writer| writer.write_image_data(output))
            .map_err(|e| Error::msg(format!("{name}: cannot encode app icon: {e}")))?;
    }
    Ok(())
}

/// A square RGB image of even side `from` at half the side, each pixel the
/// average of the two-by-two block it covers.
fn halve(rgb: &[f32], from: usize) -> Vec<f32> {
    let to = from / 2;
    let mut out = vec![0.0; to * to * 3];
    for y in 0..to {
        for x in 0..to {
            for c in 0..3 {
                let at = |dx: usize, dy: usize| rgb[((2 * y + dy) * from + 2 * x + dx) * 3 + c];
                out[(y * to + x) * 3 + c] = (at(0, 0) + at(1, 0) + at(0, 1) + at(1, 1)) / 4.0;
            }
        }
    }
    out
}

/// A square RGB image of side `from` resized to side `to`. Shrinking
/// averages the source pixels each output pixel covers, so the thin lines
/// of a 1024-pixel icon survive at 40; growing filters bilinearly.
fn resize(rgb: &[f32], from: usize, to: usize) -> Vec<f32> {
    // Each output index's source pixels and their weights, along one axis.
    let ratio = from as f64 / to as f64;
    let taps: Vec<Vec<(usize, f32)>> = (0..to)
        .map(|i| {
            if ratio <= 1.0 {
                let at = ((i as f64 + 0.5) * ratio - 0.5).clamp(0.0, (from - 1) as f64);
                let low = at.floor() as usize;
                let high = (low + 1).min(from - 1);
                let f = (at - low as f64) as f32;
                vec![(low, 1.0 - f), (high, f)]
            } else {
                let (start, end) = (i as f64 * ratio, (i as f64 + 1.0) * ratio);
                (start.floor() as usize..(end.ceil() as usize).min(from))
                    .map(|j| {
                        let cover = end.min(j as f64 + 1.0) - start.max(j as f64);
                        (j, (cover / ratio) as f32)
                    })
                    .collect()
            }
        })
        .collect();
    // Rows first, then columns.
    let mut rows = vec![0.0; from * to * 3];
    for y in 0..from {
        for (x, tap) in taps.iter().enumerate() {
            let mut sum = [0.0; 3];
            for &(j, weight) in tap {
                let at = (y * from + j) * 3;
                for c in 0..3 {
                    sum[c] += rgb[at + c] * weight;
                }
            }
            rows[(y * to + x) * 3..][..3].copy_from_slice(&sum);
        }
    }
    let mut out = vec![0.0; to * to * 3];
    for (y, tap) in taps.iter().enumerate() {
        for x in 0..to {
            let mut sum = [0.0; 3];
            for &(j, weight) in tap {
                let at = (j * to + x) * 3;
                for c in 0..3 {
                    sum[c] += rows[at + c] * weight;
                }
            }
            out[(y * to + x) * 3..][..3].copy_from_slice(&sum);
        }
    }
    out
}
