//! What an image set's file is, read from its bytes, and the PNG a bitmap
//! rendition is built from.
//!
//! Xcode reads an image set's files through ImageIO, which goes by what a
//! file holds, not by its name: VLC ships a Photoshop document named
//! `playNextInQueue@2x.png`, and Xcode builds it. The formats here are the
//! ones image sets carry: PNG, JPEG, Photoshop's flattened image, and the
//! vector PDF and SVG, which `vector` renders.

use std::borrow::Cow;
use std::path::Path;

use crate::{Error, Result};

/// The kind of image a file holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    Png,
    Jpeg,
    Psd,
    Pdf,
    Svg,
}

impl Format {
    pub fn is_vector(self) -> bool {
        matches!(self, Format::Pdf | Format::Svg)
    }
}

/// What `data` holds. An SVG is text with no signature of its own: a file
/// that starts like XML and names `<svg`, or that is named `.svg`.
pub fn sniff(path: &Path, data: &[u8]) -> Option<Format> {
    if data.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Some(Format::Png);
    }
    if data.starts_with(&[0xff, 0xd8, 0xff]) {
        return Some(Format::Jpeg);
    }
    if data.starts_with(b"8BPS") {
        return Some(Format::Psd);
    }
    // A PDF's header may follow a few bytes of junk; readers look for it in
    // the first kilobyte.
    if data[..data.len().min(1024)]
        .windows(5)
        .any(|w| w == b"%PDF-")
    {
        return Some(Format::Pdf);
    }
    let text = String::from_utf8_lossy(&data[..data.len().min(4096)]);
    let named_svg = path
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("svg"));
    let trimmed = text.trim_start_matches('\u{feff}').trim_start();
    if named_svg || (trimmed.starts_with('<') && text.contains("<svg")) {
        return Some(Format::Svg);
    }
    None
}

/// The PNG behind a bitmap file: the file itself when it is one, its pixels
/// encoded as one when it is a JPEG or a Photoshop document.
pub fn png<'a>(path: &Path, data: &'a [u8], format: Format) -> Result<Cow<'a, [u8]>> {
    let decoded = match format {
        Format::Png => return Ok(Cow::Borrowed(data)),
        Format::Jpeg => jpeg(data),
        Format::Psd => psd(data),
        Format::Pdf | Format::Svg => Err("a vector image is rendered, not decoded".to_owned()),
    };
    let (width, height, rgba) =
        decoded.map_err(|e| Error::msg(format!("{}: {e}", path.display())))?;
    encode(width, height, &rgba)
        .map(Cow::Owned)
        .map_err(|e| Error::msg(format!("{}: {e}", path.display())))
}

/// RGBA pixels, unpremultiplied, as a PNG.
fn encode(width: u32, height: u32, rgba: &[u8]) -> std::result::Result<Vec<u8>, String> {
    let mut out = Vec::new();
    let mut encoder = png::Encoder::new(&mut out, width, height);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    encoder
        .write_header()
        .and_then(|mut writer| writer.write_image_data(rgba))
        .map_err(|e| format!("cannot encode the image: {e}"))?;
    Ok(out)
}

fn jpeg(data: &[u8]) -> std::result::Result<(u32, u32, Vec<u8>), String> {
    use zune_jpeg::zune_core::colorspace::ColorSpace;
    use zune_jpeg::zune_core::options::DecoderOptions;

    let options = DecoderOptions::default().jpeg_set_out_colorspace(ColorSpace::RGBA);
    let mut decoder = zune_jpeg::JpegDecoder::new_with_options(std::io::Cursor::new(data), options);
    let pixels = decoder
        .decode()
        .map_err(|e| format!("not a readable JPEG: {e:?}"))?;
    let info = decoder.info().ok_or("the JPEG names no size")?;
    Ok((u32::from(info.width), u32::from(info.height), pixels))
}

/// A Photoshop document's flattened image: the composite every document
/// saved with maximized compatibility carries after its layers, in planes
/// of one channel each - red, green, blue and, when the document has
/// transparency, alpha - raw or PackBits-compressed by row.
fn psd(data: &[u8]) -> std::result::Result<(u32, u32, Vec<u8>), String> {
    let be16 = |at: usize| -> std::result::Result<usize, String> {
        data.get(at..at + 2)
            .map(|b| usize::from(u16::from_be_bytes([b[0], b[1]])))
            .ok_or_else(|| "the Photoshop document is cut short".to_owned())
    };
    let be32 = |at: usize| -> std::result::Result<usize, String> {
        data.get(at..at + 4)
            .map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]) as usize)
            .ok_or_else(|| "the Photoshop document is cut short".to_owned())
    };
    if be16(4)? != 1 {
        return Err("only a version 1 Photoshop document is read".to_owned());
    }
    let channels = be16(12)?;
    let height = be32(14)?;
    let width = be32(18)?;
    let depth = be16(22)?;
    let mode = be16(24)?;
    // Grayscale or RGB, eight bits a sample: what an image set's art is.
    let colors = match mode {
        1 => 1,
        3 => 3,
        other => return Err(format!("a Photoshop color mode of {other} is not read")),
    };
    if depth != 8 || channels < colors {
        return Err(format!(
            "a {depth}-bit Photoshop document of {channels} channels is not read"
        ));
    }
    // The color mode data, the image resources, the layers: each a length
    // and its bytes, ahead of the flattened image.
    let mut at = 26;
    for _ in 0..3 {
        at += 4 + be32(at)?;
    }
    let compression = be16(at)?;
    at += 2;
    let plane = width * height;
    let planes = channels.min(colors + 1);
    let mut samples = vec![0u8; plane * planes];
    match compression {
        0 => {
            let raw = data
                .get(at..at + plane * planes)
                .ok_or("the Photoshop document is cut short")?;
            samples.copy_from_slice(raw);
        }
        1 => {
            // Every row of every channel's byte count, then the rows.
            let counts = at;
            let mut row_at = at + 2 * height * channels;
            for row in 0..height * planes {
                let length = be16(counts + 2 * row)?;
                let packed = data
                    .get(row_at..row_at + length)
                    .ok_or("the Photoshop document is cut short")?;
                unpack_bits(packed, &mut samples[row * width..(row + 1) * width])?;
                row_at += length;
            }
        }
        other => return Err(format!("Photoshop compression {other} is not read")),
    }
    let mut rgba = Vec::with_capacity(plane * 4);
    for i in 0..plane {
        let sample = |channel: usize| samples[channel * plane + i];
        let (r, g, b) = if colors == 1 {
            (sample(0), sample(0), sample(0))
        } else {
            (sample(0), sample(1), sample(2))
        };
        let a = if planes > colors { sample(colors) } else { 255 };
        rgba.extend([r, g, b, a]);
    }
    Ok((width as u32, height as u32, rgba))
}

/// PackBits: a count byte, then that many literal bytes plus one, or one
/// byte repeated 1 - count times; -128 does nothing.
fn unpack_bits(packed: &[u8], row: &mut [u8]) -> std::result::Result<(), String> {
    let mut i = 0;
    let mut out = 0;
    while i < packed.len() && out < row.len() {
        let count = packed[i] as i8;
        i += 1;
        if count >= 0 {
            let n = count as usize + 1;
            let bytes = packed.get(i..i + n).ok_or("a PackBits run is cut short")?;
            let n = n.min(row.len() - out);
            row[out..out + n].copy_from_slice(&bytes[..n]);
            out += n;
            i += count as usize + 1;
        } else if count != -128 {
            let n = (1 - isize::from(count)) as usize;
            let byte = *packed.get(i).ok_or("a PackBits run is cut short")?;
            let n = n.min(row.len() - out);
            row[out..out + n].fill(byte);
            out += n;
            i += 1;
        }
    }
    if out == row.len() {
        Ok(())
    } else {
        Err("a PackBits row is cut short".to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A 2x1 RGBA Photoshop document, its flattened image compressed: a red
    /// pixel and a half-transparent blue one.
    fn psd_file() -> Vec<u8> {
        let mut d = b"8BPS".to_vec();
        d.extend(1u16.to_be_bytes());
        d.extend([0; 6]);
        d.extend(4u16.to_be_bytes()); // channels
        d.extend(1u32.to_be_bytes()); // height
        d.extend(2u32.to_be_bytes()); // width
        d.extend(8u16.to_be_bytes()); // depth
        d.extend(3u16.to_be_bytes()); // RGB
        for _ in 0..3 {
            d.extend(0u32.to_be_bytes()); // empty sections
        }
        d.extend(1u16.to_be_bytes()); // PackBits
                                      // One row per channel: literal pairs and a repeat.
        let rows: [&[u8]; 4] = [&[1, 255, 0], &[0xff, 0], &[1, 0, 255], &[1, 255, 128]];
        for row in rows {
            d.extend((row.len() as u16).to_be_bytes());
        }
        for row in rows {
            d.extend(row);
        }
        d
    }

    fn pixels(png: &[u8]) -> (u32, u32, Vec<u8>) {
        let mut reader = png::Decoder::new(std::io::Cursor::new(png))
            .read_info()
            .unwrap();
        let mut data = vec![0; reader.output_buffer_size().unwrap()];
        let info = reader.next_frame(&mut data).unwrap();
        (info.width, info.height, data[..info.buffer_size()].to_vec())
    }

    #[test]
    fn a_photoshop_document_reads_as_its_flattened_image() {
        let data = psd_file();
        let path = Path::new("playNextInQueue@2x.png");
        assert_eq!(sniff(path, &data), Some(Format::Psd));
        let png = png(path, &data, Format::Psd).unwrap();
        assert_eq!(pixels(&png), (2, 1, vec![255, 0, 0, 255, 0, 0, 255, 128]));
    }

    #[test]
    fn files_are_known_by_their_bytes() {
        let png_bytes = b"\x89PNG\r\n\x1a\nrest";
        assert_eq!(sniff(Path::new("a.jpg"), png_bytes), Some(Format::Png));
        assert_eq!(sniff(Path::new("a.png"), b"%PDF-1.4\n"), Some(Format::Pdf));
        assert_eq!(
            sniff(Path::new("a.png"), b"<?xml version=\"1.0\"?>\n<svg/>"),
            Some(Format::Svg)
        );
        assert_eq!(sniff(Path::new("a.svg"), b"\n<svg/>"), Some(Format::Svg));
        assert_eq!(
            sniff(Path::new("a.png"), b"\xff\xd8\xff\xe0"),
            Some(Format::Jpeg)
        );
        assert_eq!(sniff(Path::new("a.png"), b"GIF89a"), None);
    }
}
