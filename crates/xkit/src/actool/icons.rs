//! File-based iOS app icons, alongside the compiled catalog.

use std::io::Cursor;
use std::path::Path;

use plist::{Dictionary, Value};

use super::Asset;
use crate::{Error, Result};

pub(super) fn plist(name: &str) -> Dictionary {
    let primary = |files: &[String]| {
        let mut primary = Dictionary::new();
        primary.insert(
            "CFBundleIconFiles".into(),
            Value::Array(files.iter().cloned().map(Value::String).collect()),
        );
        let mut icons = Dictionary::new();
        icons.insert("CFBundlePrimaryIcon".into(), Value::Dictionary(primary));
        Value::Dictionary(icons)
    };
    let mut d = Dictionary::new();
    d.insert("CFBundleIcons".into(), primary(&[format!("{name}60x60")]));
    d.insert(
        "CFBundleIcons~ipad".into(),
        primary(&[format!("{name}76x76"), format!("{name}83.5x83.5")]),
    );
    d
}

pub(super) fn emit(dir: &Path, icon: &Asset) -> Result<()> {
    // App icon sets can include several scale/appearance renditions. Use the
    // largest default-appearance PNG as the source for the installed icons.
    let source = icon
        .renditions
        .iter()
        .filter(|r| r.default_appearance)
        .filter_map(|r| r.source_png.as_deref())
        .filter(|p| p.starts_with(b"\x89PNG\r\n\x1a\n") && p.len() >= 24)
        .max_by_key(|p| u32::from_be_bytes(p[16..20].try_into().unwrap()))
        .ok_or_else(|| Error::msg(format!("{}: app icon needs a PNG image", icon.name)))?;
    let mut decoder = png::Decoder::new(Cursor::new(source));
    decoder.set_transformations(png::Transformations::normalize_to_color8());
    let mut reader = decoder
        .read_info()
        .map_err(|e| Error::msg(format!("app icon PNG: {e}")))?;
    let (w, h) = (reader.info().width as usize, reader.info().height as usize);
    if w == 0 || w != h || w > 4096 {
        return Err(Error::msg(
            "app icon must be a square PNG of at most 4096 pixels",
        ));
    }
    let size = reader
        .output_buffer_size()
        .ok_or_else(|| Error::msg("app icon PNG is too large"))?;
    let mut pixels = vec![0; size];
    let info = reader
        .next_frame(&mut pixels)
        .map_err(|e| Error::msg(format!("app icon PNG: {e}")))?;
    let channels = info.color_type.samples();
    let rgb: Vec<u8> = pixels[..info.buffer_size()]
        .chunks_exact(channels)
        .flat_map(|p| match info.color_type {
            png::ColorType::Rgb | png::ColorType::Rgba => [p[0], p[1], p[2]],
            _ => [p[0]; 3],
        })
        .collect();
    for (points, scale, ipad) in [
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
    ] {
        let side = (points.parse::<f64>().unwrap() * f64::from(scale)) as usize;
        let mut output = vec![0; side * side * 3];
        // Bilinear filtering at pixel centres; output is RGB, as app icons
        // must be opaque. Decoding/encoding belongs to the PNG library.
        for y in 0..side {
            for x in 0..side {
                let sx =
                    ((x as f64 + 0.5) * w as f64 / side as f64 - 0.5).clamp(0., (w - 1) as f64);
                let sy =
                    ((y as f64 + 0.5) * h as f64 / side as f64 - 0.5).clamp(0., (h - 1) as f64);
                let (x0, y0) = (sx.floor() as usize, sy.floor() as usize);
                let (x1, y1) = ((x0 + 1).min(w - 1), (y0 + 1).min(h - 1));
                let (fx, fy) = (sx - x0 as f64, sy - y0 as f64);
                for c in 0..3 {
                    let top = rgb[(y0 * w + x0) * 3 + c] as f64 * (1. - fx)
                        + rgb[(y0 * w + x1) * 3 + c] as f64 * fx;
                    let bottom = rgb[(y1 * w + x0) * 3 + c] as f64 * (1. - fx)
                        + rgb[(y1 * w + x1) * 3 + c] as f64 * fx;
                    output[(y * side + x) * 3 + c] = (top * (1. - fy) + bottom * fy).round() as u8;
                }
            }
        }
        let suffix = if ipad { "~ipad" } else { "" };
        let scale_suffix = if scale == 1 {
            String::new()
        } else {
            format!("@{scale}x")
        };
        let path = dir.join(format!(
            "{}{points}x{points}{scale_suffix}{suffix}.png",
            icon.name
        ));
        let mut encoder = png::Encoder::new(std::fs::File::create(path)?, side as u32, side as u32);
        encoder.set_color(png::ColorType::Rgb);
        encoder.set_depth(png::BitDepth::Eight);
        encoder
            .write_header()
            .and_then(|mut writer| writer.write_image_data(&output))
            .map_err(|e| Error::msg(format!("cannot encode app icon: {e}")))?;
    }
    Ok(())
}
