//! Icon Composer icons: the `.icon` folders Xcode 26 builds app icons from.
//!
//! An icon's `icon.json` stacks groups of layers over a background fill.
//! Each layer is an image in the folder's `Assets`, with its own fill,
//! opacity, blend mode and position, and any of these may be specialized
//! by appearance (dark, tinted). iOS 26 draws the stack itself, in its
//! glass, from the store Apple's actool writes; the icon files an
//! Info.plist's `CFBundleIconFiles` names are a flattened rendering of it.
//!
//! This module draws that rendering, for the default appearance: the
//! background, then each group's layers from the back, composited as the
//! file says. A group places its layers as a layer places its art: scaled
//! about the canvas centre, then moved.
//!
//! The glass is the system's effect, drawn live from the stack; a flat
//! file can only suggest it. A group whose layers are glass is drawn here
//! with an approximation of it: its shadow, the backdrop frosted behind it
//! by its blur material, its translucency letting that backdrop through,
//! and a specular rim where its edges face the light. The amounts are
//! chosen to look alike, not measured from Apple's renderer.
//!
//! In `icon.json` the first group is the frontmost, as is the first layer
//! of a group. A position's translation and a gradient's orientation are
//! read with `y` growing downwards, as image coordinates go.

use std::collections::HashMap;
use std::path::Path;

use serde_json::Value;

use super::icons::Square;
use super::{raster, vector};
use crate::{Error, Result};

/// The side of an iOS icon's canvas, in points; the rendering draws one
/// pixel a point.
pub const SIDE: usize = 1024;

/// A pixel: red, green, blue and alpha, the colors premultiplied by alpha.
type Pixel = [f32; 4];

/// The icon `dir` holds, flattened into an opaque square of [`SIDE`]
/// pixels.
pub(super) fn render(dir: &Path) -> Result<Square> {
    let manifest = dir.join("icon.json");
    let text = std::fs::read_to_string(&manifest)
        .map_err(|e| Error::msg(format!("cannot read {}: {e}", manifest.display())))?;
    let doc: Value = serde_json::from_str(&text)
        .map_err(|e| Error::msg(format!("{} is not JSON: {e}", manifest.display())))?;
    let p3_svg = doc
        .get("color-space-for-untagged-svg-colors")
        .and_then(Value::as_str)
        == Some("display-p3");

    let mut canvas = vec![[0.0; 4]; SIDE * SIDE];
    match specialized(&doc, "fill").map(paint) {
        // An icon that names no background takes the system's light one.
        None | Some(Paint::Automatic) => canvas.fill([1.0; 4]),
        Some(Paint::Clear) => {}
        Some(paint) => fill(&mut canvas, SIDE, SIDE, |x, y| paint.at(x, y)),
    }
    let groups = doc.get("groups").and_then(Value::as_array);
    for group in groups.into_iter().flatten().rev() {
        if flag(group, "hidden") {
            continue;
        }
        let mut layer_stack = vec![[0.0; 4]; SIDE * SIDE];
        let layers = group.get("layers").and_then(Value::as_array);
        let place = Placement::of(group);
        let mut glass = false;
        for layer in layers.into_iter().flatten().rev() {
            if !flag(layer, "hidden") {
                draw_layer(dir, p3_svg, layer, &place, &mut layer_stack)?;
                glass |= flag(layer, "glass");
            }
        }
        let opacity = number(group, "opacity").unwrap_or(1.0);
        let mode = blend_mode(group);
        shadow(group, &layer_stack, opacity, &mut canvas);
        if glass {
            frost(group, &layer_stack, opacity, &mut canvas);
            translucency(group, &mut layer_stack);
            if specialized(group, "specular")
                .and_then(Value::as_bool)
                .unwrap_or(true)
            {
                specular(&mut layer_stack);
            }
        }
        for (into, from) in canvas.iter_mut().zip(&layer_stack) {
            composite(into, from.map(|c| c * opacity), mode);
        }
    }

    // An app icon is opaque: what the stack leaves clear shows white.
    let mut rgb = Vec::with_capacity(SIDE * SIDE * 3);
    for pixel in &canvas {
        let mut over_white = [1.0; 4];
        composite(&mut over_white, *pixel, Blend::Normal);
        rgb.extend(over_white[..3].iter().map(|c| byte(*c)));
    }
    Ok(Square { side: SIDE, rgb })
}

/// Where a group puts its layers: scaled about the canvas centre, then
/// moved, in points.
struct Placement {
    scale: f32,
    translation: (f32, f32),
}

impl Placement {
    fn of(object: &Value) -> Self {
        let position = specialized(object, "position");
        let scale = position
            .and_then(|p| p.get("scale"))
            .and_then(Value::as_f64)
            .unwrap_or(1.0) as f32;
        let translation = position
            .and_then(|p| p.get("translation-in-points"))
            .and_then(Value::as_array);
        let offset = |axis: usize| {
            translation
                .and_then(|t| t.get(axis))
                .and_then(Value::as_f64)
                .unwrap_or(0.0) as f32
        };
        Placement {
            scale,
            translation: (offset(0), offset(1)),
        }
    }
}

/// Draw one layer onto its group's stack.
fn draw_layer(
    dir: &Path,
    p3_svg: bool,
    layer: &Value,
    group: &Placement,
    stack: &mut [Pixel],
) -> Result<()> {
    let Some(name) = layer.get("image-name").and_then(Value::as_str) else {
        return Ok(());
    };
    let path = dir.join("Assets").join(name);
    let data = std::fs::read(&path)
        .map_err(|e| Error::msg(format!("cannot read icon layer {}: {e}", path.display())))?;
    let format = raster::sniff(&path, &data).ok_or_else(|| {
        Error::msg(format!(
            "{}: not an image xtool reads (PNG, JPEG, Photoshop, PDF or SVG)",
            path.display()
        ))
    })?;
    // A vector draws at its size in points; a bitmap is a point a pixel
    // unless its name says it is drawn at 2x or 3x.
    let (width, height, mut rgba, density) = match format {
        raster::Format::Svg => {
            let (width, height, rgba) = vector::render_svg_rgba(&path, &data, 1.0)?;
            (width, height, rgba, 1.0)
        }
        raster::Format::Pdf => {
            let png = vector::render_png(&path, &data, format, 1)?;
            let (width, height, rgba) = decode(&path, &png)?;
            (width, height, rgba, 1.0)
        }
        _ => {
            let stem = Path::new(name).file_stem().unwrap_or_default();
            let stem = stem.to_string_lossy();
            let density = if stem.ends_with("@3x") {
                3.0
            } else if stem.ends_with("@2x") {
                2.0
            } else {
                1.0
            };
            let png = raster::png(&path, &data, format)?;
            let (width, height, rgba) = decode(&path, &png)?;
            (width, height, rgba, density)
        }
    };
    let (width, height) = (width as usize, height as usize);
    // The art's untagged colors are Display P3 when the icon says so; a
    // drawing that tags its colors has had them made sRGB already. Art
    // holds few colors: each is converted once.
    if format == raster::Format::Svg && p3_svg && !String::from_utf8_lossy(&data).contains("color(")
    {
        let mut converted: HashMap<[u8; 3], [u8; 3]> = HashMap::new();
        for pixel in rgba.as_chunks_mut::<4>().0.iter_mut().filter(|p| p[3] > 0) {
            let p3 = [pixel[0], pixel[1], pixel[2]];
            let srgb = *converted.entry(p3).or_insert_with(|| {
                vector::p3_to_srgb(p3.map(|c| f64::from(c) / 255.0)).map(|c| byte(c as f32))
            });
            pixel[..3].copy_from_slice(&srgb);
        }
    }
    let unit = |v: u8| f32::from(v) / 255.0;
    let mut pixels: Vec<[f32; 4]> = rgba
        .as_chunks::<4>()
        .0
        .iter()
        .map(|p| [unit(p[0]), unit(p[1]), unit(p[2]), unit(p[3])])
        .collect();
    // A layer's own fill paints over its art, the art's alpha its mask.
    if let Some(paint) = specialized(layer, "fill").map(paint) {
        if !matches!(paint, Paint::Automatic | Paint::Clear) {
            for (index, pixel) in pixels.iter_mut().enumerate() {
                let x = ((index % width) as f32 + 0.5) / width as f32;
                let y = ((index / width) as f32 + 0.5) / height as f32;
                let color = paint.at(x, y);
                *pixel = [color[0], color[1], color[2], pixel[3] * color[3]];
            }
        }
    }
    let opacity = number(layer, "opacity").unwrap_or(1.0);
    let premultiplied: Vec<Pixel> = pixels
        .iter()
        .map(|p| {
            let a = p[3] * opacity;
            [p[0] * a, p[1] * a, p[2] * a, a]
        })
        .collect();

    // Where the layer lands: centred on the canvas, scaled, then moved,
    // within its group; the group then scales and moves the lot about the
    // canvas centre.
    let own = Placement::of(layer);
    let scale = own.scale * group.scale;
    let placed_width = width as f32 / density * scale;
    let placed_height = height as f32 / density * scale;
    if placed_width <= 0.0 || placed_height <= 0.0 {
        return Ok(());
    }
    let centre = (
        SIDE as f32 / 2.0 + own.translation.0 * group.scale + group.translation.0,
        SIDE as f32 / 2.0 + own.translation.1 * group.scale + group.translation.1,
    );
    let left = centre.0 - placed_width / 2.0;
    let top = centre.1 - placed_height / 2.0;
    let mode = blend_mode(layer);
    let columns =
        (left.floor().max(0.0) as usize)..((left + placed_width).ceil().min(SIDE as f32) as usize);
    let rows =
        (top.floor().max(0.0) as usize)..((top + placed_height).ceil().min(SIDE as f32) as usize);
    // Art the size of its place, on whole pixels, is copied as it is.
    let aligned = placed_width == width as f32
        && placed_height == height as f32
        && left.fract() == 0.0
        && top.fract() == 0.0;
    for y in rows {
        let source_y = (y as f32 + 0.5 - top) / placed_height * height as f32 - 0.5;
        for x in columns.clone() {
            let sample = if aligned {
                premultiplied[(y as f32 - top) as usize * width + (x as f32 - left) as usize]
            } else {
                let source_x = (x as f32 + 0.5 - left) / placed_width * width as f32 - 0.5;
                bilinear(&premultiplied, width, height, source_x, source_y)
            };
            composite(&mut stack[y * SIDE + x], sample, mode);
        }
    }
    Ok(())
}

/// The image at a point between pixel centres, clear beyond its edges.
fn bilinear(pixels: &[Pixel], width: usize, height: usize, x: f32, y: f32) -> Pixel {
    let at = |column: isize, row: isize| -> Pixel {
        if column < 0 || row < 0 || column >= width as isize || row >= height as isize {
            [0.0; 4]
        } else {
            pixels[row as usize * width + column as usize]
        }
    };
    let (x0, y0) = (x.floor(), y.floor());
    let (fx, fy) = (x - x0, y - y0);
    let (column, row) = (x0 as isize, y0 as isize);
    let (a, b, c, d) = (
        at(column, row),
        at(column + 1, row),
        at(column, row + 1),
        at(column + 1, row + 1),
    );
    std::array::from_fn(|i| {
        let top = a[i] * (1.0 - fx) + b[i] * fx;
        let bottom = c[i] * (1.0 - fx) + d[i] * fx;
        top * (1.0 - fy) + bottom * fy
    })
}

/// A group's shadow, drawn on the canvas under it: `neutral` a soft dark
/// shadow, `layer-color` one in the group's own colors, darkened.
fn shadow(group: &Value, stack: &[Pixel], opacity: f32, canvas: &mut [Pixel]) {
    let Some(shadow) = specialized(group, "shadow") else {
        return;
    };
    let kind = shadow.get("kind").and_then(Value::as_str).unwrap_or("none");
    if kind == "none" {
        return;
    }
    let strength = shadow
        .get("opacity")
        .and_then(Value::as_f64)
        .unwrap_or(1.0)
        .clamp(0.0, 1.0) as f32
        * opacity
        * 0.35;
    // Dropped a little, and soft.
    let drop = 12;
    let blurred = blur(stack, 24);
    for y in drop..SIDE {
        for x in 0..SIDE {
            let from = blurred[(y - drop) * SIDE + x];
            let a = from[3] * strength;
            if a <= 0.0 {
                continue;
            }
            let color = if kind == "layer-color" && from[3] > 0.0 {
                [0, 1, 2].map(|c| from[c] / from[3] * 0.4)
            } else {
                [0.0; 3]
            };
            composite(
                &mut canvas[y * SIDE + x],
                [color[0] * a, color[1] * a, color[2] * a, a],
                Blend::Normal,
            );
        }
    }
}

/// Glass frosts what is behind it: the backdrop under the group's shapes
/// is blurred by the group's blur material.
fn frost(group: &Value, stack: &[Pixel], opacity: f32, canvas: &mut [Pixel]) {
    let amount = number(group, "blur-material").unwrap_or(0.5);
    let radius = (amount * 48.0).round() as usize;
    if radius == 0 {
        return;
    }
    let blurred = blur(canvas, radius);
    for ((pixel, frosted), shape) in canvas.iter_mut().zip(&blurred).zip(stack) {
        let t = (shape[3] * opacity).clamp(0.0, 1.0);
        if t > 0.0 {
            *pixel = std::array::from_fn(|i| pixel[i] * (1.0 - t) + frosted[i] * t);
        }
    }
}

/// Translucent glass lets the frosted backdrop through: its value is the
/// share of it that shows.
fn translucency(group: &Value, stack: &mut [Pixel]) {
    let Some(setting) = specialized(group, "translucency") else {
        return;
    };
    let enabled = setting
        .get("enabled")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let value = setting.get("value").and_then(Value::as_f64).unwrap_or(0.5) as f32;
    if !enabled || value <= 0.0 {
        return;
    }
    let keep = 1.0 - value.clamp(0.0, 1.0);
    for pixel in stack.iter_mut() {
        *pixel = pixel.map(|c| c * keep);
    }
}

/// A specular rim: light from above and to the left catches the edges of
/// the group's shapes that face it, and faintly the edges opposite.
fn specular(stack: &mut [Pixel]) {
    let alpha: Vec<Pixel> = stack.iter().map(|p| [p[3]; 4]).collect();
    let soft = blur(&alpha, 3);
    let light = (-0.45f32, -0.89f32);
    let at = |x: usize, y: usize| soft[y.min(SIDE - 1) * SIDE + x.min(SIDE - 1)][0];
    for y in 1..SIDE - 1 {
        for x in 1..SIDE - 1 {
            let inside = alpha[y * SIDE + x][0];
            if inside <= 0.0 {
                continue;
            }
            // The outward normal points down the alpha's slope.
            let gx = at(x + 1, y) - at(x - 1, y);
            let gy = at(x, y + 1) - at(x, y - 1);
            let slope = (gx * gx + gy * gy).sqrt();
            if slope <= 0.01 {
                continue;
            }
            let facing = (-gx * light.0 - gy * light.1) / slope;
            let rim = (slope * 2.0).min(1.0) * if facing > 0.0 { facing } else { -facing * 0.35 };
            let a = (rim * 0.8 * inside).min(1.0);
            composite(&mut stack[y * SIDE + x], [a, a, a, a], Blend::Screen);
        }
    }
}

/// A square image of [`SIDE`] blurred: three box passes each way, near
/// enough a Gaussian of the radius.
fn blur(pixels: &[Pixel], radius: usize) -> Vec<Pixel> {
    let box_radius = (radius / 2).max(1);
    let mut image = pixels.to_vec();
    let mut scratch = vec![[0.0; 4]; pixels.len()];
    for _ in 0..3 {
        box_pass(&image, &mut scratch, box_radius, 1, SIDE);
        box_pass(&scratch, &mut image, box_radius, SIDE, 1);
    }
    image
}

/// One box-blur pass along rows (`step` 1) or columns (`step` SIDE), the
/// image clear beyond its edges.
fn box_pass(from: &[Pixel], to: &mut [Pixel], radius: usize, step: usize, line: usize) {
    let width = (2 * radius + 1) as f32;
    for start in 0..SIDE {
        let base = start * line;
        let mut sum = [0.0f32; 4];
        for i in 0..=radius.min(SIDE - 1) {
            let p = from[base + i * step];
            for c in 0..4 {
                sum[c] += p[c];
            }
        }
        for i in 0..SIDE {
            to[base + i * step] = sum.map(|v| v / width);
            if i + radius + 1 < SIDE {
                let p = from[base + (i + radius + 1) * step];
                for c in 0..4 {
                    sum[c] += p[c];
                }
            }
            if i >= radius {
                let p = from[base + (i - radius) * step];
                for c in 0..4 {
                    sum[c] -= p[c];
                }
            }
        }
    }
}

/// A PNG's width, height and unpremultiplied RGBA pixels.
fn decode(path: &Path, png: &[u8]) -> Result<(u32, u32, Vec<u8>)> {
    let mut decoder = png::Decoder::new(std::io::Cursor::new(png));
    decoder.set_transformations(png::Transformations::normalize_to_color8());
    let mut reader = decoder
        .read_info()
        .map_err(|e| Error::msg(format!("{}: PNG: {e}", path.display())))?;
    let size = reader
        .output_buffer_size()
        .ok_or_else(|| Error::msg(format!("{}: PNG too large", path.display())))?;
    let mut data = vec![0; size];
    let info = reader
        .next_frame(&mut data)
        .map_err(|e| Error::msg(format!("{}: PNG: {e}", path.display())))?;
    let rgba = data[..info.buffer_size()]
        .chunks_exact(info.color_type.samples())
        .flat_map(|p| match info.color_type {
            png::ColorType::Rgb => [p[0], p[1], p[2], 255],
            png::ColorType::Rgba => [p[0], p[1], p[2], p[3]],
            png::ColorType::GrayscaleAlpha => [p[0], p[0], p[0], p[1]],
            _ => [p[0], p[0], p[0], 255],
        })
        .collect();
    Ok((info.width, info.height, rgba))
}

/// A value of `object` for the default appearance: the entry of its
/// `<key>-specializations` that names no appearance, else its `<key>`.
fn specialized<'a>(object: &'a Value, key: &str) -> Option<&'a Value> {
    object
        .get(format!("{key}-specializations"))
        .and_then(Value::as_array)
        .and_then(|entries| {
            entries
                .iter()
                .find(|e| e.get("appearance").is_none() && e.get("idiom").is_none())
        })
        .and_then(|entry| entry.get("value"))
        .or_else(|| object.get(key))
}

fn flag(object: &Value, key: &str) -> bool {
    specialized(object, key)
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

fn number(object: &Value, key: &str) -> Option<f32> {
    specialized(object, key)
        .and_then(Value::as_f64)
        .map(|n| n.clamp(0.0, 1.0) as f32)
}

/// What fills a background or a layer.
enum Paint {
    /// The system's choice: the light background, or a layer's own art.
    Automatic,
    /// Nothing: a clear background, or a layer's own art.
    Clear,
    /// One color, unpremultiplied.
    Solid([f32; 4]),
    /// Colors evenly spaced from `start` to `stop`, in the unit square.
    Gradient {
        colors: Vec<[f32; 4]>,
        start: (f32, f32),
        stop: (f32, f32),
    },
}

fn paint(value: &Value) -> Paint {
    match value {
        Value::String(name) => match name.as_str() {
            "system-dark" => Paint::Solid([0.11, 0.11, 0.12, 1.0]),
            "none" => Paint::Clear,
            _ => Paint::Automatic,
        },
        Value::Object(object) => {
            if let Some(color) = object.get("solid").and_then(Value::as_str).and_then(color) {
                return Paint::Solid(color);
            }
            let colors: Vec<[f32; 4]> = object
                .get("linear-gradient")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|c| c.as_str().and_then(color))
                .collect();
            if colors.is_empty() {
                return Paint::Automatic;
            }
            let point = |key: &str, default: (f32, f32)| {
                let point = object.get("orientation").and_then(|o| o.get(key));
                let axis = |name: &str, default: f32| {
                    point
                        .and_then(|p| p.get(name))
                        .and_then(Value::as_f64)
                        .map_or(default, |v| v as f32)
                };
                (axis("x", default.0), axis("y", default.1))
            };
            // Icon Composer's own gradient runs down from the top, reaching
            // its last color seven tenths of the way.
            Paint::Gradient {
                colors,
                start: point("start", (0.5, 0.0)),
                stop: point("stop", (0.5, 0.7)),
            }
        }
        _ => Paint::Automatic,
    }
}

impl Paint {
    /// The color, unpremultiplied, at a point of the unit square.
    fn at(&self, x: f32, y: f32) -> [f32; 4] {
        match self {
            Paint::Automatic => [1.0; 4],
            Paint::Clear => [0.0; 4],
            Paint::Solid(color) => *color,
            Paint::Gradient {
                colors,
                start,
                stop,
            } => {
                let (dx, dy) = (stop.0 - start.0, stop.1 - start.1);
                let length = dx * dx + dy * dy;
                let t = if length > 0.0 {
                    (((x - start.0) * dx + (y - start.1) * dy) / length).clamp(0.0, 1.0)
                } else {
                    0.0
                };
                let span = (colors.len() - 1) as f32;
                let at = t * span;
                let index = (at.floor() as usize).min(colors.len() - 1);
                let next = (index + 1).min(colors.len() - 1);
                let f = at - index as f32;
                std::array::from_fn(|i| colors[index][i] * (1.0 - f) + colors[next][i] * f)
            }
        }
    }
}

/// Fill a premultiplied buffer from an unpremultiplied paint.
fn fill(buffer: &mut [Pixel], width: usize, height: usize, paint: impl Fn(f32, f32) -> [f32; 4]) {
    for (index, pixel) in buffer.iter_mut().enumerate() {
        let x = ((index % width) as f32 + 0.5) / width as f32;
        let y = ((index / width) as f32 + 0.5) / height as f32;
        let [r, g, b, a] = paint(x, y);
        *pixel = [r * a, g * a, b * a, a];
    }
}

/// An `icon.json` color, as unpremultiplied sRGB: `srgb:r,g,b,a`,
/// `display-p3:r,g,b,a` or `gray:white,a`, extended forms included.
fn color(text: &str) -> Option<[f32; 4]> {
    let (space, values) = text.split_once(':')?;
    let values: Vec<f64> = values
        .split(',')
        .map(|v| v.trim().parse().ok())
        .collect::<Option<_>>()?;
    let [r, g, b, a] = match (space.trim_start_matches("extended-"), values.as_slice()) {
        ("srgb", [r, g, b, a]) => [*r, *g, *b, *a],
        ("display-p3", [r, g, b, a]) => {
            let [r, g, b] = vector::p3_to_srgb([*r, *g, *b]);
            [r, g, b, *a]
        }
        ("gray", [white, a]) => [*white, *white, *white, *a],
        _ => return None,
    };
    Some([r, g, b, a].map(|c| c.clamp(0.0, 1.0) as f32))
}

/// How a layer or a group mixes with what is under it: the separable
/// modes of Core Graphics; any other draws as `normal`.
#[derive(Clone, Copy)]
enum Blend {
    Normal,
    Multiply,
    Screen,
    Overlay,
    Darken,
    Lighten,
    ColorDodge,
    ColorBurn,
    SoftLight,
    HardLight,
    Difference,
    Exclusion,
    PlusDarker,
    PlusLighter,
}

fn blend_mode(object: &Value) -> Blend {
    match specialized(object, "blend-mode").and_then(Value::as_str) {
        Some("multiply") => Blend::Multiply,
        Some("screen") => Blend::Screen,
        Some("overlay") => Blend::Overlay,
        Some("darken") => Blend::Darken,
        Some("lighten") => Blend::Lighten,
        Some("color-dodge") => Blend::ColorDodge,
        Some("color-burn") => Blend::ColorBurn,
        Some("soft-light") => Blend::SoftLight,
        Some("hard-light") => Blend::HardLight,
        Some("difference") => Blend::Difference,
        Some("exclusion") => Blend::Exclusion,
        Some("plus-darker") => Blend::PlusDarker,
        Some("plus-lighter") => Blend::PlusLighter,
        _ => Blend::Normal,
    }
}

impl Blend {
    /// The mixed color of a backdrop `b` and a source `s`, unpremultiplied.
    fn mix(self, b: f32, s: f32) -> f32 {
        let hard_light = |b: f32, s: f32| {
            if s <= 0.5 {
                b * 2.0 * s
            } else {
                let s = 2.0 * s - 1.0;
                b + s - b * s
            }
        };
        match self {
            Blend::Normal | Blend::PlusLighter => s,
            Blend::Multiply => b * s,
            Blend::Screen => b + s - b * s,
            Blend::Overlay => hard_light(s, b),
            Blend::Darken => b.min(s),
            Blend::Lighten => b.max(s),
            Blend::ColorDodge => {
                if b == 0.0 {
                    0.0
                } else if s >= 1.0 {
                    1.0
                } else {
                    (b / (1.0 - s)).min(1.0)
                }
            }
            Blend::ColorBurn => {
                if b >= 1.0 {
                    1.0
                } else if s <= 0.0 {
                    0.0
                } else {
                    1.0 - ((1.0 - b) / s).min(1.0)
                }
            }
            Blend::SoftLight => {
                if s <= 0.5 {
                    b - (1.0 - 2.0 * s) * b * (1.0 - b)
                } else {
                    let d = if b <= 0.25 {
                        ((16.0 * b - 12.0) * b + 4.0) * b
                    } else {
                        b.sqrt()
                    };
                    b + (2.0 * s - 1.0) * (d - b)
                }
            }
            Blend::HardLight => hard_light(b, s),
            Blend::Difference => (b - s).abs(),
            Blend::Exclusion => b + s - 2.0 * b * s,
            Blend::PlusDarker => (b + s - 1.0).max(0.0),
        }
    }
}

/// Draw a premultiplied source over a premultiplied backdrop.
fn composite(backdrop: &mut Pixel, source: Pixel, mode: Blend) {
    let (sa, ba) = (source[3], backdrop[3]);
    if sa <= 0.0 {
        return;
    }
    if let Blend::PlusLighter = mode {
        for (b, s) in backdrop.iter_mut().zip(source) {
            *b = (*b + s).min(1.0);
        }
        return;
    }
    for i in 0..3 {
        let s = source[i] / sa;
        let b = if ba > 0.0 { backdrop[i] / ba } else { 0.0 };
        backdrop[i] = source[i] * (1.0 - ba) + backdrop[i] * (1.0 - sa) + sa * ba * mode.mix(b, s);
    }
    backdrop[3] = sa + ba * (1.0 - sa);
}

fn byte(c: f32) -> u8 {
    (c.clamp(0.0, 1.0) * 255.0).round() as u8
}
