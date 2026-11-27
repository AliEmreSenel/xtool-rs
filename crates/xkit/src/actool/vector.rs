//! Vector images an image set carries: a PDF or an SVG, which Xcode renders
//! into bitmaps for the scales the set asks for. A set that names its file
//! once, with no scale, is a single-scale vector: it renders at every scale.
//! Each rendering comes back as PNG bytes, the form the catalog's bitmap
//! renditions are built from.
//!
//! The renderers carry no fonts. An icon's glyphs are outlines, and a PDF
//! whose text relies on a font it does not embed renders without that text.

use std::borrow::Cow;
use std::path::Path;

use super::raster::Format;
use crate::{Error, Result};

/// The scales a single-scale vector renders at.
pub const SCALES: [u16; 3] = [1, 2, 3];

/// Render the vector image `data`, read from `path` as `format`, at `scale`
/// times its size in points, as PNG bytes.
pub fn render_png(path: &Path, data: &[u8], format: Format, scale: u16) -> Result<Vec<u8>> {
    let rendered = match format {
        Format::Pdf => render_pdf(data, f32::from(scale)),
        _ => render_svg(data, f32::from(scale)),
    };
    rendered.map_err(|e| Error::msg(format!("{}: {e}", path.display())))
}

/// A dimension in pixels: the points times the scale, rounded up so the
/// drawing's edge is never cut, and never empty.
fn pixels(points: f32, scale: f32) -> u32 {
    ((points * scale).ceil() as u32).max(1)
}

/// The first page of a PDF, the page an image set's PDF is: its crop box,
/// rotation applied, sets the size in points.
fn render_pdf(data: &[u8], scale: f32) -> std::result::Result<Vec<u8>, String> {
    use hayro::hayro_interpret::InterpreterSettings;
    use hayro::hayro_syntax::Pdf;
    use hayro::vello_cpu::color::palette::css::TRANSPARENT;

    let pdf = Pdf::new(data.to_vec()).map_err(|e| format!("not a readable PDF: {e:?}"))?;
    let page = pdf.pages().first().ok_or("the PDF has no page")?;
    let (width, height) = page.render_dimensions();
    if pixels(width, scale) > u32::from(u16::MAX) || pixels(height, scale) > u32::from(u16::MAX) {
        return Err(format!("a {width}x{height} page is too large to render"));
    }
    let cache = hayro::RenderCache::new();
    let pixmap = hayro::render(
        page,
        &cache,
        &InterpreterSettings::default(),
        &hayro::RenderSettings::default(),
        &hayro::PixmapSettings {
            x_scale: scale,
            y_scale: scale,
            bg_color: TRANSPARENT,
        },
    );
    pixmap
        .into_png()
        .map_err(|e| format!("cannot encode the rendering: {e}"))
}

/// An SVG at its own size: its `width` and `height`, or its view box when
/// it names none.
fn render_svg(data: &[u8], scale: f32) -> std::result::Result<Vec<u8>, String> {
    svg_pixmap(data, scale)?
        .encode_png()
        .map_err(|e| format!("cannot encode the rendering: {e}"))
}

/// An SVG drawn at `scale` times its size in points, as its width, height
/// and unpremultiplied RGBA pixels: the form a drawing composited further
/// is read in, with no PNG between.
pub fn render_svg_rgba(path: &Path, data: &[u8], scale: f32) -> Result<(u32, u32, Vec<u8>)> {
    let pixmap =
        svg_pixmap(data, scale).map_err(|e| Error::msg(format!("{}: {e}", path.display())))?;
    let rgba = pixmap
        .pixels()
        .iter()
        .flat_map(|pixel| {
            let color = pixel.demultiply();
            [color.red(), color.green(), color.blue(), color.alpha()]
        })
        .collect();
    Ok((pixmap.width(), pixmap.height(), rgba))
}

fn svg_pixmap(data: &[u8], scale: f32) -> std::result::Result<resvg::tiny_skia::Pixmap, String> {
    use resvg::{tiny_skia, usvg};

    let text = String::from_utf8_lossy(data);
    let data = if text.contains("color(") {
        Cow::Owned(css_colors_as_srgb(&text).into_bytes())
    } else {
        Cow::Borrowed(data)
    };
    let tree = usvg::Tree::from_data(&data, &usvg::Options::default())
        .map_err(|e| format!("not a readable SVG: {e}"))?;
    let size = tree.size();
    let mut pixmap =
        tiny_skia::Pixmap::new(pixels(size.width(), scale), pixels(size.height(), scale))
            .ok_or_else(|| {
                format!(
                    "a {}x{} drawing is too large to render",
                    size.width(),
                    size.height()
                )
            })?;
    resvg::render(
        &tree,
        tiny_skia::Transform::from_scale(scale, scale),
        &mut pixmap.as_mut(),
    );
    Ok(pixmap)
}

/// The SVG with each CSS `color(display-p3 r g b [/ a])` and
/// `color(srgb ...)` written as the sRGB `rgb()` or `rgba()` it comes
/// nearest to: Signal's art paints in Display P3, which the renderer does
/// not read, and a bitmap rendition is sRGB. Any other `color()` stays.
fn css_colors_as_srgb(svg: &str) -> String {
    let mut out = String::with_capacity(svg.len());
    let mut rest = svg;
    while let Some(start) = rest.find("color(") {
        out.push_str(&rest[..start]);
        let after = &rest[start + "color(".len()..];
        let Some(end) = after.find(')') else {
            out.push_str(&rest[start..]);
            return out;
        };
        match srgb(&after[..end]) {
            Some(color) => out.push_str(&color),
            None => out.push_str(&rest[start..start + "color(".len() + end + 1]),
        }
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    out
}

/// One `color()`'s arguments as an sRGB `rgb()` or `rgba()`.
fn srgb(arguments: &str) -> Option<String> {
    let (channels, alpha) = match arguments.split_once('/') {
        Some((channels, alpha)) => (channels, Some(alpha.trim())),
        None => (arguments, None),
    };
    let mut words = channels.split_whitespace();
    let space = words.next()?;
    let mut values = [0f64; 3];
    for value in &mut values {
        *value = number(words.next()?)?;
    }
    if words.next().is_some() {
        return None;
    }
    let [r, g, b] = match space {
        "srgb" => values,
        "display-p3" => p3_to_srgb(values),
        _ => return None,
    };
    let byte = |c: f64| (c.clamp(0.0, 1.0) * 255.0).round() as u8;
    let (r, g, b) = (byte(r), byte(g), byte(b));
    match alpha {
        Some(alpha) => Some(format!(
            "rgba({r}, {g}, {b}, {})",
            number(alpha)?.clamp(0.0, 1.0)
        )),
        None => Some(format!("rgb({r}, {g}, {b})")),
    }
}

/// A Display P3 color as the sRGB color it comes nearest to, both in their
/// encoded (gamma) form; a color outside sRGB comes back out of `0..=1`.
pub(super) fn p3_to_srgb(p3: [f64; 3]) -> [f64; 3] {
    // Both spaces share sRGB's transfer curve; the primaries differ.
    let decode = |c: f64| {
        if c.abs() <= 0.04045 {
            c / 12.92
        } else {
            c.signum() * ((c.abs() + 0.055) / 1.055).powf(2.4)
        }
    };
    let encode = |c: f64| {
        if c.abs() <= 0.0031308 {
            12.92 * c
        } else {
            c.signum() * (1.055 * c.abs().powf(1.0 / 2.4) - 0.055)
        }
    };
    let [r, g, b] = p3.map(decode);
    // Linear Display P3 to linear sRGB, by way of CIE XYZ (D65).
    [
        1.224_940_2 * r - 0.224_940_2 * g,
        -0.042_056_9 * r + 1.042_056_9 * g,
        -0.019_637_6 * r - 0.078_636_1 * g + 1.098_273_7 * b,
    ]
    .map(encode)
}

/// A CSS number or percentage, as a fraction.
fn number(word: &str) -> Option<f64> {
    match word.strip_suffix('%') {
        Some(percent) => percent.parse::<f64>().ok().map(|p| p / 100.0),
        None => word.parse().ok(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The PNG's width, height and the RGBA of one pixel.
    fn decode(png: &[u8], x: u32, y: u32) -> (u32, u32, [u8; 4]) {
        let mut decoder = png::Decoder::new(std::io::Cursor::new(png));
        decoder.set_transformations(png::Transformations::normalize_to_color8());
        let mut reader = decoder.read_info().unwrap();
        let mut data = vec![0; reader.output_buffer_size().unwrap()];
        let info = reader.next_frame(&mut data).unwrap();
        assert_eq!(info.color_type, png::ColorType::Rgba);
        let at = ((y * info.width + x) * 4) as usize;
        (
            info.width,
            info.height,
            [data[at], data[at + 1], data[at + 2], data[at + 3]],
        )
    }

    /// A one-page PDF of `width` x `height` points with a red square filling
    /// its lower-left quarter, its cross-reference offsets computed.
    fn pdf(width: u32, height: u32) -> Vec<u8> {
        let content = format!("1 0 0 rg 0 0 {} {} re f", width / 2, height / 2);
        let objects = [
            "<< /Type /Catalog /Pages 2 0 R >>".to_owned(),
            "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_owned(),
            format!(
                "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 {width} {height}] /Contents 4 0 R >>"
            ),
            format!(
                "<< /Length {} >>\nstream\n{content}\nendstream",
                content.len()
            ),
        ];
        let mut out = b"%PDF-1.4\n".to_vec();
        let mut offsets = Vec::new();
        for (i, object) in objects.iter().enumerate() {
            offsets.push(out.len());
            out.extend(format!("{} 0 obj\n{object}\nendobj\n", i + 1).bytes());
        }
        let xref = out.len();
        out.extend(format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1).bytes());
        for offset in offsets {
            out.extend(format!("{offset:010} 00000 n \n").bytes());
        }
        out.extend(
            format!(
                "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n",
                objects.len() + 1
            )
            .bytes(),
        );
        out
    }

    #[test]
    fn a_pdf_renders_its_page_at_each_scale() {
        let data = pdf(24, 20);
        for scale in SCALES {
            let png = render_png(Path::new("Back.pdf"), &data, Format::Pdf, scale).unwrap();
            let s = u32::from(scale);
            // The square sits in the lower left: PDF's y axis points up.
            let (width, height, inside) = decode(&png, s, 20 * s - 1 - s);
            assert_eq!((width, height), (24 * s, 20 * s));
            assert_eq!(inside, [255, 0, 0, 255]);
            // The rest of the page stays transparent.
            let (_, _, outside) = decode(&png, 24 * s - 1, 0);
            assert_eq!(outside[3], 0);
        }
    }

    #[test]
    fn an_svg_renders_at_its_size_times_the_scale() {
        let data = br##"<svg xmlns="http://www.w3.org/2000/svg" width="16" height="10" viewBox="0 0 32 20"><rect x="0" y="0" width="16" height="20" fill="#00ff00"/></svg>"##;
        let png = render_png(Path::new("Icon.SVG"), data, Format::Svg, 3).unwrap();
        let (width, height, left) = decode(&png, 2, 15);
        assert_eq!((width, height), (48, 30));
        assert_eq!(left, [0, 255, 0, 255]);
        let (_, _, right) = decode(&png, 40, 15);
        assert_eq!(right[3], 0);
    }

    #[test]
    fn display_p3_colors_paint_as_their_srgb() {
        // Pure P3 red is outside sRGB: it clamps to sRGB red. A P3 grey is
        // the same grey.
        assert_eq!(
            css_colors_as_srgb(
                r#"<path fill="color(display-p3 1 0 0)" stroke="color(display-p3 .5 .5 .5 / 50%)"/>"#
            ),
            r#"<path fill="rgb(255, 0, 0)" stroke="rgba(128, 128, 128, 0.5)"/>"#
        );
        assert_eq!(
            css_colors_as_srgb("fill: color(display-p3 0.2314 0.2706 0.9922);"),
            "fill: rgb(56, 69, 255);"
        );
        assert_eq!(
            css_colors_as_srgb("color(rec2020 1 0 0)"),
            "color(rec2020 1 0 0)"
        );
        let svg = br#"<svg xmlns="http://www.w3.org/2000/svg" width="2" height="2"><rect width="2" height="2" fill="color(display-p3 0 1 0)"/></svg>"#;
        let png = render_png(Path::new("p3.svg"), svg, Format::Svg, 1).unwrap();
        let (_, _, pixel) = decode(&png, 1, 1);
        assert_eq!(pixel, [0, 255, 0, 255]);
    }

    #[test]
    fn a_broken_file_names_itself() {
        let error =
            render_png(Path::new("Set/Broken.pdf"), b"not a pdf", Format::Pdf, 2).unwrap_err();
        assert!(error.to_string().contains("Set/Broken.pdf"), "{error}");
    }
}
