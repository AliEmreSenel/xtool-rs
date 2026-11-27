//! Icon Composer documents compiled into the store, as Xcode 26's actool
//! compiles them: iOS 26 draws an app's icon, its Liquid Glass and its
//! dark, tinted and clear looks, from these renditions, not from a picture.
//!
//! A document becomes, under names derived from its own:
//! - its layer images, an SVG as a Vector rendition (layout 9) of the file
//!   itself, a PNG as a bitmap;
//! - its colours (`<name>_Assets/Color-N`, white first) and gradients
//!   (`Gradient-N`, `system-light`, `system-dark`), named in the order they
//!   are first used, equal ones shared;
//! - per appearance (light 4, dark 1, tinted 10), an IconImageStack
//!   (part 245, layout 1019) of the background and the groups, and per
//!   group an IconGroup (part 246, layout 1020) of its layers: frame, blend
//!   mode, opacity, glass, blur, specular, translucency, shadow and fill.
//!
//! The format and Xcode's rules for it are those established, black-box,
//! by rules_applecross's clean-room actool (Apache-2.0; see NOTICE.md),
//! from which this module is derived. Where that actool refuses what it
//! has not established, this one takes the nearest reading and goes on: a
//! real project's icon must build.

use serde_json::{Map, Value};
use std::path::Path;

use crate::{Error, Result};

/// The canvas of an icon, in points and pixels.
pub const CANVAS: u32 = 1024;

pub const PART_IMAGE: u16 = 181;
pub const PART_COLOR: u16 = 217;
pub const PART_MULTISIZED_IMAGE: u16 = 218;
pub const PART_ICON_IMAGE: u16 = 220;
pub const PART_ICON_STACK: u16 = 245;
pub const PART_ICON_GROUP: u16 = 246;
pub const PART_GRADIENT: u16 = 247;
const ELEMENT_ICON: u16 = 85;
const LAYOUT_VECTOR: u16 = 9;
const LAYOUT_ICON_STACK: u16 = 1019;
const LAYOUT_ICON_GROUP: u16 = 1020;
const LAYOUT_GRADIENT: u16 = 1021;
const ATTR_ELEMENT: u16 = 1;
const ATTR_PART: u16 = 2;
const ATTR_IDENTIFIER: u16 = 17;

/// The appearances a document is compiled for.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Appearance {
    Light,
    Dark,
    Tinted,
}

impl Appearance {
    pub const ALL: [Appearance; 3] = [Appearance::Light, Appearance::Dark, Appearance::Tinted];

    fn name(self) -> &'static str {
        match self {
            Appearance::Light => "light",
            Appearance::Dark => "dark",
            Appearance::Tinted => "tinted",
        }
    }

    /// The appearance's id in an iOS store: `UIAppearanceLight`,
    /// `UIAppearanceDark`, `ISAppearanceTintable`.
    pub fn value(self) -> u16 {
        match self {
            Appearance::Light => 4,
            Appearance::Dark => 1,
            Appearance::Tinted => 10,
        }
    }
}

// --- Colours ----------------------------------------------------------------

/// A colour as icon.json writes it, `<space>:<components>`.
#[derive(Clone, PartialEq, Debug)]
pub struct Color {
    pub space: u32,
    pub components: Vec<f64>,
}

/// Colour spaces by name: their code in a colour rendition, and whether
/// they are grey.
const SPACES: [(&str, u32, bool); 5] = [
    ("srgb", 1, false),
    ("gray", 2, true),
    ("display-p3", 3, false),
    ("extended-srgb", 4, false),
    ("extended-gray", 6, true),
];

fn color(spec: &str) -> Option<Color> {
    let (space, rest) = spec.split_once(':')?;
    let &(_, code, gray) = SPACES.iter().find(|s| s.0 == space)?;
    let components: Vec<f64> = rest
        .split(',')
        .map(|v| v.trim().parse::<f64>().ok().map(thousandths))
        .collect::<Option<_>>()?;
    (components.len() == if gray { 2 } else { 4 } && components.iter().all(|c| c.is_finite()))
        .then_some(Color {
            space: code,
            components,
        })
}

/// A component as Xcode keeps it: to three decimal places.
fn thousandths(v: f64) -> f64 {
    format!("{v:.3}").parse().unwrap_or(v)
}

impl Color {
    fn gray(white: f64, alpha: f64, space: u32) -> Color {
        Color {
            space,
            components: vec![white, alpha],
        }
    }

    fn alpha(&self) -> f64 {
        *self.components.last().unwrap_or(&1.0)
    }

    /// Its components as a colour rendition stores them: single precision,
    /// widened.
    fn stored(&self) -> Vec<f64> {
        self.components.iter().map(|&v| v as f32 as f64).collect()
    }

    fn with_alpha(&self, alpha: f64) -> Color {
        let mut c = self.clone();
        if let Some(last) = c.components.last_mut() {
            *last = alpha;
        }
        c
    }

    /// The colour in Display P3, gamma-encoded.
    fn p3(&self) -> [f64; 3] {
        let c = &self.components;
        match self.space {
            3 => [c[0], c[1], c[2]],
            // Gray Gamma 2.2: linear light, then sRGB's curve.
            2 => [encode(c[0].max(0.0).powf(2.2)); 3],
            6 => [c[0]; 3],
            _ => convert(&SRGB_TO_P3, &[c[0], c[1], c[2]]),
        }
    }

    /// HSL lightness in Display P3: what Xcode tells a light colour from a
    /// dark one by.
    fn lightness(&self) -> f64 {
        let p3 = self.p3();
        let max = p3.iter().cloned().fold(f64::MIN, f64::max);
        let min = p3.iter().cloned().fold(f64::MAX, f64::min);
        (max + min) / 2.0
    }
}

fn decode(c: f64) -> f64 {
    let a = c.abs();
    let v = if a <= 0.04045 {
        a / 12.92
    } else {
        ((a + 0.055) / 1.055).powf(2.4)
    };
    v.copysign(c)
}

fn encode(c: f64) -> f64 {
    let a = c.abs();
    let v = if a <= 0.0031308 {
        a * 12.92
    } else {
        1.055 * a.powf(1.0 / 2.4) - 0.055
    };
    v.copysign(c)
}

/// sRGB to Display P3 (both D65, sRGB's curve), through linear light.
const SRGB_TO_P3: [[f64; 3]; 3] = [
    [0.822462, 0.177538, 0.0],
    [0.033194, 0.966806, 0.0],
    [0.017083, 0.072397, 0.910520],
];

fn convert(m: &[[f64; 3]; 3], c: &[f64; 3]) -> [f64; 3] {
    let l = c.map(decode);
    [0, 1, 2].map(|i| encode(m[i][0] * l[0] + m[i][1] * l[1] + m[i][2] * l[2]))
}

/// Colours at least this light (HSL lightness in Display P3) are light.
const LIGHT: f64 = 0.85;
/// Backgrounds at least this light, averaged over a gradient's colours,
/// are light enough for a light layer to take their colour in dark.
const LIGHT_BACKGROUND: f64 = 0.2;

fn all_light(colors: &[Color]) -> bool {
    colors.iter().all(|c| c.lightness() >= LIGHT)
}

/// A gradient's orientation: start and stop in unit coordinates.
#[derive(Clone, PartialEq, Debug)]
struct Orientation([f32; 4]);

impl Default for Orientation {
    fn default() -> Self {
        Orientation([0.5, 0.0, 0.5, 1.0])
    }
}

/// A fill as icon.json writes it.
#[derive(Clone, PartialEq, Debug)]
enum Fill {
    Solid(Color),
    /// A gradient Xcode derives from one colour (kind 0).
    Automatic(Color, Orientation),
    /// Two colours (kind 1).
    Linear(Vec<Color>, Orientation),
    SystemLight,
    SystemDark,
}

impl Fill {
    fn stops(&self) -> Vec<Color> {
        match self {
            Fill::Solid(c) | Fill::Automatic(c, _) => vec![c.clone()],
            Fill::Linear(cs, _) => cs.clone(),
            Fill::SystemLight => system_light(),
            Fill::SystemDark => system_dark(),
        }
    }

    fn is_light(&self) -> bool {
        match self {
            Fill::SystemLight => true,
            Fill::SystemDark => false,
            _ => all_light(&self.stops()),
        }
    }

    fn is_light_background(&self) -> bool {
        let stops = self.stops();
        stops.iter().map(Color::lightness).sum::<f64>() / stops.len().max(1) as f64
            >= LIGHT_BACKGROUND
    }
}

fn system_light() -> Vec<Color> {
    vec![Color::gray(1.0, 1.0, 2), Color::gray(0.925, 1.0, 2)]
}

fn system_dark() -> Vec<Color> {
    vec![Color::gray(0.192, 1.0, 2), Color::gray(0.078, 1.0, 2)]
}

fn orientation(v: &Map<String, Value>) -> Orientation {
    let point = |key: &str| -> Option<[f32; 2]> {
        let p = v.get("orientation")?.get(key)?;
        let n = |k: &str| p.get(k).and_then(Value::as_f64).map(|v| v as f32);
        Some([n("x")?, n("y")?])
    };
    match (point("start"), point("stop")) {
        (Some(s), Some(e)) => Orientation([s[0], s[1], e[0], e[1]]),
        _ => Orientation::default(),
    }
}

/// A fill value; `None` for `automatic` and for what is not a fill.
fn fill(v: &Value) -> Option<Fill> {
    match v {
        Value::String(s) => match s.as_str() {
            "system-light" => Some(Fill::SystemLight),
            "system-dark" => Some(Fill::SystemDark),
            _ => None,
        },
        Value::Object(o) => {
            if let Some(s) = o.get("solid").and_then(Value::as_str) {
                Some(Fill::Solid(color(s)?))
            } else if let Some(s) = o.get("automatic-gradient").and_then(Value::as_str) {
                Some(Fill::Automatic(color(s)?, orientation(o)))
            } else if let Some(list) = o.get("linear-gradient").and_then(Value::as_array) {
                let colors: Vec<Color> = list
                    .iter()
                    .filter_map(|c| c.as_str().and_then(color))
                    .collect();
                match colors.len() {
                    0 => None,
                    1 => Some(Fill::Solid(colors[0].clone())),
                    _ => Some(Fill::Linear(colors, orientation(o))),
                }
            } else {
                None
            }
        }
        _ => None,
    }
}

// --- Specializations --------------------------------------------------------

/// What a property resolves to for an appearance.
struct Resolved<'a> {
    value: Option<&'a Value>,
    /// Whether that came from a specialization for that appearance.
    for_appearance: bool,
}

/// How specific a specialization's idiom is for iOS: `square` (iOS and
/// macOS) under `iOS`; None for another platform's.
fn idiom_rank(idiom: &str) -> Option<u8> {
    match idiom {
        "square" => Some(1),
        "iOS" => Some(2),
        _ => None,
    }
}

/// A property's value for an appearance: the plain key, or else the
/// specialization most specific to iOS and then to the appearance, the
/// last of equals.
fn resolve<'a>(o: &'a Map<String, Value>, key: &str, appearance: Appearance) -> Resolved<'a> {
    if let Some(plain) = o.get(key) {
        // Xcode takes the plain key and ignores the specializations.
        return Resolved {
            value: Some(plain),
            for_appearance: false,
        };
    }
    let Some(specs) = o
        .get(&format!("{key}-specializations"))
        .and_then(Value::as_array)
    else {
        return Resolved {
            value: None,
            for_appearance: false,
        };
    };
    let mut best: Option<((u8, bool), &Value)> = None;
    for s in specs.iter().filter_map(Value::as_object) {
        let Some(value) = s.get("value") else {
            continue;
        };
        let idiom = match s.get("idiom").and_then(Value::as_str) {
            None => Some(0),
            Some(i) => idiom_rank(i),
        };
        let specific = match s.get("appearance").and_then(Value::as_str) {
            None => Some(false),
            Some(a) => (a == appearance.name()).then_some(true),
        };
        let (Some(idiom), Some(specific)) = (idiom, specific) else {
            continue;
        };
        if best.is_none_or(|(rank, _)| (idiom, specific) >= rank) {
            best = Some(((idiom, specific), value));
        }
    }
    Resolved {
        value: best.map(|b| b.1),
        for_appearance: best.is_some_and(|b| b.0 .1),
    }
}

/// A placement: a scale about the canvas centre, then a translation.
#[derive(Clone, Copy, PartialEq, Debug)]
struct Position {
    scale: f64,
    tx: f64,
    ty: f64,
}

fn position(v: Option<&Value>) -> Position {
    let scale = v
        .and_then(|v| v.get("scale"))
        .and_then(Value::as_f64)
        .unwrap_or(1.0);
    let t = v
        .and_then(|v| v.get("translation-in-points"))
        .and_then(Value::as_array);
    let at = |i: usize| {
        t.and_then(|t| t.get(i))
            .and_then(Value::as_f64)
            .unwrap_or(0.0)
    };
    Position {
        scale,
        tx: at(0),
        ty: at(1),
    }
}

/// Blend modes by name: CGBlendMode's values.
const BLEND_MODES: [(&str, u32); 14] = [
    ("normal", 0),
    ("multiply", 1),
    ("screen", 2),
    ("overlay", 3),
    ("darken", 4),
    ("lighten", 5),
    ("color-dodge", 6),
    ("color-burn", 7),
    ("soft-light", 8),
    ("hard-light", 9),
    ("difference", 10),
    ("exclusion", 11),
    ("plus-darker", 26),
    ("plus-lighter", 27),
];

fn blend_mode(o: &Map<String, Value>) -> u32 {
    o.get("blend-mode")
        .and_then(Value::as_str)
        .and_then(|name| BLEND_MODES.iter().find(|m| m.0 == name))
        .map_or(0, |m| m.1)
}

// --- The document -----------------------------------------------------------

#[derive(Clone, Debug)]
struct LayerLook {
    hidden: bool,
    opacity: f32,
    glass: bool,
    fill: Option<Fill>,
    fill_for_appearance: bool,
    opacity_for_appearance: bool,
    position: Position,
}

struct Layer {
    image: String,
    blend: u32,
    looks: [LayerLook; 3],
}

#[derive(Clone, Debug)]
struct GroupLook {
    hidden: bool,
    opacity: f32,
    lighting: u32,
    blur: f32,
    specular: bool,
    translucency: f32,
    shadow_kind: u32,
    shadow_opacity: f32,
    position: Position,
}

struct Group {
    name: String,
    blend: u32,
    looks: [GroupLook; 3],
    layers: Vec<Layer>,
}

/// An image a layer shows: an SVG (a Vector rendition) or a bitmap.
struct Image {
    file: String,
    /// Its facet, `<icon>_Assets/<file without extension>`.
    facet: String,
    width: f64,
    height: f64,
    data: Vec<u8>,
    svg: bool,
    /// Whether every colour it paints is light (SVGs only).
    light: bool,
}

/// A document, read: what its renditions are made of.
pub struct Document {
    name: String,
    fill: Fill,
    dark_fill: Fill,
    dark_automatic: bool,
    groups: Vec<Group>,
    images: Vec<Image>,
}

/// A rendition of the document's: its key's attributes and its bytes.
pub struct Keyed {
    pub attrs: Vec<(u32, u16)>,
    pub payload: Vec<u8>,
}

/// A group's name as its facet has it: letters, digits, spaces, `.` and
/// `-` kept, every other character `_`.
fn sanitized(name: &str) -> String {
    name.chars()
        .map(|c| match c {
            'A'..='Z' | 'a'..='z' | '0'..='9' | ' ' | '.' | '-' => c,
            _ => '_',
        })
        .collect()
}

impl Document {
    /// Read the document at `dir`, compiled under `name`.
    pub fn read(dir: &Path, name: &str) -> Result<Document> {
        let path = dir.join("icon.json");
        let text = std::fs::read_to_string(&path)
            .map_err(|e| Error::msg(format!("cannot read {}: {e}", path.display())))?;
        let json: Value = serde_json::from_str(&text)
            .map_err(|e| Error::msg(format!("{} is not JSON: {e}", path.display())))?;
        let root = json
            .as_object()
            .ok_or_else(|| Error::msg(format!("{} is not an object", path.display())))?;

        // The background: light's for light and tinted; for dark, the
        // document's own, or else system-dark.
        let fill_light = match resolve(root, "fill", Appearance::Light).value {
            None => Fill::Solid(Color::gray(1.0, 1.0, 6)),
            Some(v) => fill(v).unwrap_or(Fill::SystemLight),
        };
        let dark = resolve(root, "fill", Appearance::Dark);
        let (dark_fill, dark_automatic) = match (dark.for_appearance, dark.value.and_then(fill)) {
            (true, Some(f)) => (f, false),
            _ => (Fill::SystemDark, true),
        };

        let mut groups = Vec::new();
        let mut images: Vec<Image> = Vec::new();
        let mut names: Vec<String> = Vec::new();
        for g in root
            .get("groups")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_object)
        {
            let looks = Appearance::ALL.map(|a| group_look(g, a));
            if looks.iter().all(|l| l.hidden) {
                continue;
            }
            let mut layers = Vec::new();
            for l in g
                .get("layers")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(Value::as_object)
            {
                let looks = Appearance::ALL.map(|a| layer_look(l, a));
                // A layer that adds nothing in any appearance is left out;
                // fully transparent with glass, it is kept for its glass.
                if looks
                    .iter()
                    .all(|l| l.hidden || (l.opacity == 0.0 && !l.glass))
                {
                    continue;
                }
                let Some(file) = resolve(l, "image-name", Appearance::Light)
                    .value
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                else {
                    continue;
                };
                if !images.iter().any(|i| i.file == file) {
                    images.push(image(dir, name, &file)?);
                }
                layers.push(Layer {
                    image: file,
                    blend: blend_mode(l),
                    looks,
                });
            }
            if layers.is_empty() {
                continue;
            }
            // Names, made unique in order: "Group", then "Group 2".
            let base = g
                .get("name")
                .and_then(Value::as_str)
                .filter(|n| !n.is_empty())
                .map_or_else(|| "Group".to_owned(), sanitized);
            let mut unique = base.clone();
            let mut k = 2;
            while names.contains(&unique) {
                unique = format!("{base} {k}");
                k += 1;
            }
            names.push(unique.clone());
            groups.push(Group {
                name: unique,
                blend: blend_mode(g),
                looks,
                layers,
            });
        }
        Ok(Document {
            name: name.to_owned(),
            fill: fill_light,
            dark_fill,
            dark_automatic,
            groups,
            images,
        })
    }

    /// The names the document's renditions are filed under, with their
    /// parts: the icon's own, its images', colours', gradients' and
    /// groups'.
    pub fn facets(&self) -> Vec<(String, u16)> {
        let (paints, _) = self.paints();
        let mut facets = vec![(self.name.clone(), PART_ICON_IMAGE)];
        facets.extend(self.images.iter().map(|i| (i.facet.clone(), PART_IMAGE)));
        facets.extend(
            (0..paints.colors.len()).map(|i| (paints.name(PaintRef::Color(i)), PART_COLOR)),
        );
        facets.extend(
            (0..paints.gradients.len())
                .map(|i| (paints.name(PaintRef::Gradient(i)), PART_GRADIENT)),
        );
        facets.extend(
            self.groups
                .iter()
                .map(|g| (format!("{}/{}", self.name, g.name), PART_ICON_GROUP)),
        );
        facets
    }

    /// Whether, in dark, light layers take the background's light fill:
    /// when Xcode chooses the background for dark and the light one isn't
    /// dark.
    fn swaps_light_layers(&self) -> bool {
        self.dark_automatic && self.fill.is_light_background()
    }

    /// The document's paints, named, and each layer's per appearance.
    #[allow(clippy::type_complexity)]
    fn paints(&self) -> (Paints, Vec<Vec<[Option<PaintRef>; 3]>>) {
        let mut paints = Paints::new(&self.name);
        let light_fill = paints.fill(&self.fill);
        paints.fill(&self.dark_fill);
        let swaps = self.swaps_light_layers();
        let mut fills = Vec::new();
        for g in &self.groups {
            let mut group = Vec::new();
            for l in &g.layers {
                let image = self.images.iter().find(|i| i.file == l.image);
                let mut refs = [None; 3];
                for (k, a) in Appearance::ALL.iter().enumerate() {
                    let look = &l.looks[k];
                    refs[k] = match (*a, &look.fill) {
                        // In dark, a light layer given no fill or opacity of
                        // its own for dark takes the background's light
                        // fill, while Xcode chooses the dark background.
                        (Appearance::Dark, f)
                            if !look.fill_for_appearance
                                && !look.opacity_for_appearance
                                && swaps =>
                        {
                            let light = match f {
                                None => image.is_some_and(|i| i.svg && i.light),
                                Some(f) => f.is_light(),
                            };
                            if light {
                                Some(self.light_fill_with_alpha(
                                    &mut paints,
                                    light_fill,
                                    f.as_ref(),
                                ))
                            } else {
                                f.as_ref().map(|f| paints.fill(f))
                            }
                        }
                        (_, f) => f.as_ref().map(|f| paints.fill(f)),
                    };
                }
                group.push(refs);
            }
            fills.push(group);
        }
        (paints, fills)
    }

    /// The background's light fill for a light layer in dark: as it is for
    /// a layer without a fill of its own or with a system one, otherwise
    /// with the alpha of the layer fill's first colour.
    fn light_fill_with_alpha(
        &self,
        paints: &mut Paints,
        light: PaintRef,
        layer: Option<&Fill>,
    ) -> PaintRef {
        let Some(layer) = layer.filter(|f| !matches!(f, Fill::SystemLight | Fill::SystemDark))
        else {
            return light;
        };
        let alpha = layer.stops().first().map_or(1.0, Color::alpha);
        if alpha == 1.0 && matches!(self.fill, Fill::SystemLight | Fill::SystemDark) {
            return light;
        }
        let copy = match &self.fill {
            Fill::Solid(c) => Fill::Solid(c.with_alpha(alpha)),
            Fill::Automatic(c, o) => Fill::Automatic(c.with_alpha(alpha), o.clone()),
            Fill::Linear(cs, o) => {
                Fill::Linear(cs.iter().map(|c| c.with_alpha(alpha)).collect(), o.clone())
            }
            // Translucent, system-light becomes a gradient of its own, from
            // white to 0.961 grey.
            Fill::SystemLight => Fill::Linear(
                vec![Color::gray(1.0, alpha, 2), Color::gray(0.961, alpha, 2)],
                Orientation::default(),
            ),
            Fill::SystemDark => return light,
        };
        paints.fill(&copy)
    }

    /// The document's renditions, its identifiers given by `id`: its
    /// images, colours and gradients, and per appearance its stack and its
    /// groups.
    pub fn renditions(&self, id: &dyn Fn(&str) -> u16) -> Result<Vec<Keyed>> {
        let (paints, fills) = self.paints();
        let light_fill = PaintRef::Gradient(usize::MAX);
        let _ = light_fill;
        let (light_background, dark_background) = {
            // The background fills are the first two the paints named.
            let mut p = Paints::new(&self.name);
            (p.fill(&self.fill), p.fill(&self.dark_fill))
        };
        let attrs = |appearance: Option<u16>, identifier: u16, part: u16| {
            let mut a = Vec::new();
            if let Some(v) = appearance {
                a.push((7, v));
            }
            a.extend([(12, 1), (17, identifier), (1, ELEMENT_ICON), (2, part)]);
            a
        };
        let mut out = Vec::new();
        for image in &self.images {
            let payload = if image.svg {
                vector_csi("image.svg", &image.data)?
            } else {
                super::image_csi("image.png", 1, &image.data)?
            };
            out.push(Keyed {
                attrs: attrs(None, id(&image.facet), PART_IMAGE),
                payload,
            });
        }
        for (i, c) in paints.colors.iter().enumerate() {
            let name = paints.name(PaintRef::Color(i));
            out.push(Keyed {
                attrs: attrs(None, id(&name), PART_COLOR),
                payload: super::istc_color(&name, c.space, &c.stored()),
            });
        }
        for (i, (_, kind, o, stops)) in paints.gradients.iter().enumerate() {
            let name = paints.name(PaintRef::Gradient(i));
            let stops: Vec<String> = stops
                .iter()
                .map(|&s| paints.name(PaintRef::Color(s)))
                .collect();
            out.push(Keyed {
                attrs: attrs(None, id(&name), PART_GRADIENT),
                payload: gradient_csi(&name, *kind, o, &stops),
            });
        }

        let stack_id = id(&self.name);
        for (k, a) in Appearance::ALL.iter().enumerate() {
            let value = a.value();
            let background = if *a == Appearance::Dark {
                dark_background
            } else {
                light_background
            };
            let mut stack = vec![Entry {
                rect: (0, 0, 0, 0),
                blend: 0,
                opacity: 1.0,
                part: Paints::part(background),
                identifier: id(&paints.name(background)),
                flag: 0,
                blur: 0.0,
                fill: String::new(),
                effects: [0; 5],
            }];
            for (gi, g) in self.groups.iter().enumerate().rev() {
                let look = &g.looks[k];
                let group_name = format!("{}/{}", self.name, g.name);
                let group_id = id(&group_name);
                stack.push(Entry {
                    rect: (0, 0, 0, 0),
                    blend: g.blend,
                    opacity: if look.hidden { 0.0 } else { look.opacity },
                    part: PART_ICON_GROUP,
                    identifier: group_id,
                    flag: look.lighting,
                    blur: look.blur,
                    fill: String::new(),
                    effects: [
                        look.specular as u32,
                        look.translucency.to_bits(),
                        look.shadow_kind,
                        look.shadow_opacity.to_bits(),
                        0,
                    ],
                });
                let mut layers = Vec::new();
                for (li, l) in g.layers.iter().enumerate().rev() {
                    let ll = &l.looks[k];
                    let Some(image) = self.images.iter().find(|i| i.file == l.image) else {
                        continue;
                    };
                    layers.push(Entry {
                        rect: rect(image.width, image.height, look.position, ll.position),
                        blend: l.blend,
                        // Hidden in this appearance only: kept, invisible
                        // and without glass.
                        opacity: if ll.hidden { 0.0 } else { ll.opacity },
                        part: PART_IMAGE,
                        identifier: id(&image.facet),
                        flag: (ll.glass && !ll.hidden) as u32,
                        blur: 0.0,
                        fill: fills[gi][li][k].map(|r| paints.name(r)).unwrap_or_default(),
                        effects: [0; 5],
                    });
                }
                out.push(Keyed {
                    attrs: attrs(Some(value), group_id, PART_ICON_GROUP),
                    payload: layered_csi("IconGroup", LAYOUT_ICON_GROUP, 0, &layers),
                });
            }
            out.push(Keyed {
                attrs: attrs(Some(value), stack_id, PART_ICON_STACK),
                payload: layered_csi(
                    &format!("{}.iconstack", self.name),
                    LAYOUT_ICON_STACK,
                    CANVAS,
                    &stack,
                ),
            });
        }
        Ok(out)
    }
}

fn group_look(g: &Map<String, Value>, a: Appearance) -> GroupLook {
    let r = |k: &str| resolve(g, k, a).value;
    let number = |k: &str| r(k).and_then(Value::as_f64).map(|v| v as f32);
    let lighting = match r("lighting").and_then(Value::as_str) {
        Some("combined") => 0,
        _ => 2,
    };
    // Absent, translucency is 0.3; disabled, 0.
    let translucency = match r("translucency") {
        None => 0.3,
        Some(v) => {
            let enabled = v.get("enabled").and_then(Value::as_bool).unwrap_or(true);
            let value = v.get("value").and_then(Value::as_f64).unwrap_or(0.3) as f32;
            if enabled {
                value
            } else {
                0.0
            }
        }
    };
    let (shadow_kind, shadow_opacity) = match r("shadow") {
        None => (3, 0.5),
        Some(v) => (
            match v.get("kind").and_then(Value::as_str) {
                Some("none") => 0,
                Some("layer-color") => 2,
                _ => 3,
            },
            v.get("opacity").and_then(Value::as_f64).unwrap_or(0.5) as f32,
        ),
    };
    GroupLook {
        hidden: r("hidden").and_then(Value::as_bool).unwrap_or(false),
        opacity: number("opacity").unwrap_or(1.0),
        lighting,
        blur: number("blur-material").unwrap_or(0.0),
        specular: r("specular").and_then(Value::as_bool).unwrap_or(true),
        translucency,
        shadow_kind,
        shadow_opacity,
        position: position(r("position")),
    }
}

fn layer_look(l: &Map<String, Value>, a: Appearance) -> LayerLook {
    let r = |k: &str| resolve(l, k, a).value;
    // "automatic" is no fill for light, and light's fill for the others.
    let resolved = resolve(l, "fill", a);
    let (fill, fill_for_appearance) = match resolved.value {
        Some(Value::String(v)) if v == "automatic" && a != Appearance::Light => (
            resolve(l, "fill", Appearance::Light).value.and_then(fill),
            false,
        ),
        Some(v) => (fill(v), resolved.for_appearance),
        None => (None, false),
    };
    let opacity = resolve(l, "opacity", a);
    LayerLook {
        hidden: r("hidden").and_then(Value::as_bool).unwrap_or(false),
        opacity: opacity.value.and_then(Value::as_f64).unwrap_or(1.0) as f32,
        opacity_for_appearance: opacity.for_appearance,
        glass: r("glass").and_then(Value::as_bool).unwrap_or(true),
        fill,
        fill_for_appearance,
        position: position(r("position")),
    }
}

/// The image a layer names, from the document's Assets folder.
fn image(dir: &Path, name: &str, file: &str) -> Result<Image> {
    let path = dir.join("Assets").join(file);
    let data = std::fs::read(&path)
        .map_err(|e| Error::msg(format!("cannot read icon layer {}: {e}", path.display())))?;
    let (stem, ext) = file.rsplit_once('.').unwrap_or((file, ""));
    let facet = format!("{name}_Assets/{}", sanitized(stem));
    if ext.eq_ignore_ascii_case("svg") {
        let (width, height) = svg_size(&data)
            .ok_or_else(|| Error::msg(format!("{}: no size an SVG gives", path.display())))?;
        let light = svg_is_light(&data);
        return Ok(Image {
            file: file.to_owned(),
            facet,
            width,
            height,
            data,
            svg: true,
            light,
        });
    }
    // A bitmap layer's size is its pixels', whatever resolution it gives.
    let format = super::raster::sniff(&path, &data)
        .ok_or_else(|| Error::msg(format!("{}: not an image xtool reads", path.display())))?;
    let png = super::raster::png(&path, &data, format)?.into_owned();
    if png.len() < 24 {
        return Err(Error::msg(format!("{}: not an image", path.display())));
    }
    let side = |at: usize| f64::from(u32::from_be_bytes(png[at..at + 4].try_into().unwrap()));
    Ok(Image {
        file: file.to_owned(),
        facet,
        width: side(16),
        height: side(20),
        data: png,
        svg: false,
        light: false,
    })
}

// --- SVGs --------------------------------------------------------------------

/// An SVG's XML, its document type allowed: drawing programs write one.
fn parse_svg(text: &str) -> Option<roxmltree::Document<'_>> {
    roxmltree::Document::parse_with_options(
        text,
        roxmltree::ParsingOptions {
            allow_dtd: true,
            ..Default::default()
        },
    )
    .ok()
}

/// A length as Xcode reads an SVG's size: the number, whatever its unit;
/// a percentage is no size.
fn svg_length(v: &str) -> Option<f64> {
    let v = v.trim();
    if v.ends_with('%') {
        return None;
    }
    let end = v
        .find(|c: char| !(c.is_ascii_digit() || matches!(c, '.' | '-' | '+' | 'e' | 'E')))
        .unwrap_or(v.len());
    v[..end].parse().ok()
}

/// An SVG's size: its width and height, or its view box's.
fn svg_size(data: &[u8]) -> Option<(f64, f64)> {
    let text = std::str::from_utf8(data).ok()?;
    let doc = parse_svg(text)?;
    let root = doc.root_element();
    let given = root
        .attribute("width")
        .and_then(svg_length)
        .zip(root.attribute("height").and_then(svg_length));
    given.or_else(|| {
        let n: Vec<f64> = root
            .attribute("viewBox")?
            .split(|c: char| c == ',' || c.is_whitespace())
            .filter(|s| !s.is_empty())
            .filter_map(|s| s.parse().ok())
            .collect();
        match n[..] {
            [_, _, w, h] => Some((w, h)),
            _ => None,
        }
    })
}

/// An element's own value of a property: its style attribute's last
/// declaration of it, or else its attribute.
fn own_property<'a>(n: roxmltree::Node<'a, 'a>, name: &str) -> Option<&'a str> {
    let from_style = n.attribute("style").and_then(|s| {
        s.split(';')
            .filter_map(|d| d.split_once(':'))
            .filter(|(k, _)| k.trim() == name)
            .map(|(_, v)| v)
            .next_back()
    });
    from_style.or_else(|| n.attribute(name))
}

/// The colours a paint value names: none for `none`, a gradient's stops for
/// a `url()`.
fn paint_colors(doc: &roxmltree::Document, value: &str) -> Vec<Color> {
    let v = value.trim();
    if v == "none" || v == "transparent" {
        return Vec::new();
    }
    if let Some(rest) = v.strip_prefix("url(") {
        let id = rest
            .split(')')
            .next()
            .unwrap_or_default()
            .trim()
            .trim_matches(|c| c == '"' || c == '\'')
            .trim_start_matches('#');
        let Some(target) = doc.descendants().find(|n| n.attribute("id") == Some(id)) else {
            return Vec::new();
        };
        return target
            .children()
            .filter(|c| c.has_tag_name("stop"))
            .flat_map(|stop| {
                paint_colors(doc, own_property(stop, "stop-color").unwrap_or("#000000"))
            })
            .collect();
    }
    if let Some(inner) = v
        .strip_prefix("color(display-p3")
        .and_then(|r| r.strip_suffix(')'))
    {
        let c: Vec<f64> = inner
            .split_whitespace()
            .filter_map(|p| p.parse().ok())
            .collect();
        if c.len() == 3 {
            return vec![Color {
                space: 3,
                components: vec![c[0], c[1], c[2], 1.0],
            }];
        }
        return Vec::new();
    }
    match v.parse::<svgtypes::Color>() {
        Ok(c) => {
            let f = |x: u8| f64::from(x) / 255.0;
            vec![Color {
                space: 1,
                components: vec![f(c.red), f(c.green), f(c.blue), f(c.alpha)],
            }]
        }
        Err(_) => Vec::new(),
    }
}

/// Whether every colour an SVG paints is light. Xcode reads the SVG's
/// elements, not its pixels: one in `defs`, a clip path or a mask doesn't
/// count; a gradient's stops do; an SVG painting nothing is light.
fn svg_is_light(data: &[u8]) -> bool {
    let Some(doc) = std::str::from_utf8(data).ok().and_then(parse_svg) else {
        return false;
    };
    const SKIPPED: [&str; 9] = [
        "defs",
        "clipPath",
        "mask",
        "linearGradient",
        "radialGradient",
        "title",
        "desc",
        "metadata",
        "stop",
    ];
    const GRAPHICS: [&str; 7] = [
        "path", "rect", "circle", "ellipse", "line", "polyline", "polygon",
    ];
    let mut colors = Vec::new();
    let mut stack = vec![(doc.root_element(), "#000000".to_owned(), "none".to_owned())];
    while let Some((n, inherited_fill, inherited_stroke)) = stack.pop() {
        let tag = n.tag_name().name();
        if SKIPPED.contains(&tag) {
            continue;
        }
        let fill = own_property(n, "fill").map_or(inherited_fill, str::to_owned);
        let stroke = own_property(n, "stroke").map_or(inherited_stroke, str::to_owned);
        if GRAPHICS.contains(&tag) {
            for p in [&fill, &stroke] {
                colors.extend(paint_colors(&doc, p));
            }
        }
        for child in n.children().filter(|c| c.is_element()) {
            stack.push((child, fill.clone(), stroke.clone()));
        }
    }
    all_light(&colors)
}

// --- Colours and gradients, as the store names them ---------------------------

/// The document's colours and gradients, named in the order they are first
/// used: `Color-1` (white) first, then the background's for light and for
/// dark, then each layer's for light, dark and tinted, front to back.
struct Paints {
    prefix: String,
    colors: Vec<Color>,
    gradients: Vec<(String, u32, Orientation, Vec<usize>)>,
    next_gradient: usize,
}

/// What a stack or group entry fills with: a colour or a gradient.
#[derive(Clone, Copy, PartialEq, Debug)]
enum PaintRef {
    Color(usize),
    Gradient(usize),
}

impl Paints {
    fn new(name: &str) -> Paints {
        let mut p = Paints {
            prefix: format!("{name}_Assets/"),
            colors: Vec::new(),
            gradients: Vec::new(),
            next_gradient: 1,
        };
        p.color(&Color::gray(1.0, 1.0, 6));
        p
    }

    fn color(&mut self, c: &Color) -> usize {
        if let Some(i) = self.colors.iter().position(|x| x == c) {
            return i;
        }
        self.colors.push(c.clone());
        self.colors.len() - 1
    }

    fn fill(&mut self, f: &Fill) -> PaintRef {
        let (kind, orientation, colors, name) = match f {
            Fill::Solid(c) => return PaintRef::Color(self.color(c)),
            Fill::Automatic(c, o) => (0, o.clone(), vec![c.clone()], None),
            Fill::Linear(cs, o) => (1, o.clone(), cs.clone(), None),
            Fill::SystemLight => (
                1,
                Orientation::default(),
                system_light(),
                Some("system-light"),
            ),
            Fill::SystemDark => (
                1,
                Orientation::default(),
                system_dark(),
                Some("system-dark"),
            ),
        };
        let stops: Vec<usize> = colors.iter().map(|c| self.color(c)).collect();
        if let Some(i) = self
            .gradients
            .iter()
            .position(|g| g.1 == kind && g.2 == orientation && g.3 == stops)
        {
            return PaintRef::Gradient(i);
        }
        let name = name.map_or_else(|| format!("Gradient-{}", self.next_gradient), str::to_owned);
        self.next_gradient += 1;
        self.gradients.push((name, kind, orientation, stops));
        PaintRef::Gradient(self.gradients.len() - 1)
    }

    fn name(&self, r: PaintRef) -> String {
        match r {
            PaintRef::Color(i) => format!("{}Color-{}", self.prefix, i + 1),
            PaintRef::Gradient(i) => format!("{}{}", self.prefix, self.gradients[i].0),
        }
    }

    fn part(r: PaintRef) -> u16 {
        match r {
            PaintRef::Color(_) => PART_COLOR,
            PaintRef::Gradient(_) => PART_GRADIENT,
        }
    }
}

// --- Renditions ----------------------------------------------------------------

fn le32(out: &mut Vec<u8>, v: u32) {
    out.extend_from_slice(&v.to_le_bytes());
}

fn tlv(out: &mut Vec<u8>, kind: u32, data: &[u8]) {
    le32(out, kind);
    le32(out, data.len() as u32);
    out.extend_from_slice(data);
}

/// A rendition with no pixels of its own: its header, TLVs and payload.
#[allow(clippy::too_many_arguments)]
fn data_csi(
    name: &str,
    layout: u16,
    flags: u32,
    size: u32,
    scale: u32,
    pixel_format: &[u8; 4],
    tlvs: &[u8],
    payload: &[u8],
) -> Vec<u8> {
    let mut out = b"ISTC".to_vec();
    for v in [1, flags, size, size, scale] {
        le32(&mut out, v);
    }
    out.extend_from_slice(pixel_format);
    le32(&mut out, 0);
    le32(&mut out, 0);
    out.extend_from_slice(&layout.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    let mut n = name.as_bytes().to_vec();
    n.truncate(127);
    n.resize(128, 0);
    out.extend_from_slice(&n);
    le32(&mut out, tlvs.len() as u32);
    le32(&mut out, 1);
    le32(&mut out, 0);
    le32(&mut out, payload.len() as u32);
    out.extend_from_slice(tlvs);
    out.extend_from_slice(payload);
    out
}

fn composition(t: &mut Vec<u8>, opacity: f32) {
    let mut c = Vec::new();
    le32(&mut c, 0);
    c.extend_from_slice(&opacity.to_le_bytes());
    tlv(t, 0x3ec, &c);
}

/// An SVG stored as it is (layout 9, `SVG `), LZFSE-compressed when that
/// is smaller.
fn vector_csi(name: &str, data: &[u8]) -> Result<Vec<u8>> {
    let mut compressed = Vec::new();
    lzfse_rust::encode_bytes(data, &mut compressed)
        .map_err(|e| Error::msg(format!("{name}: cannot compress: {e}")))?;
    let (flag, stored) = if compressed.len() < data.len() {
        (1u32, compressed.as_slice())
    } else {
        (0, data)
    };
    let mut payload = b"DWAR".to_vec();
    le32(&mut payload, flag);
    le32(&mut payload, stored.len() as u32);
    payload.extend_from_slice(stored);
    let mut t = Vec::new();
    composition(&mut t, 1.0);
    tlv(&mut t, 0x3ee, &1u32.to_le_bytes());
    Ok(data_csi(
        name,
        LAYOUT_VECTOR,
        4,
        0,
        0,
        b" GVS",
        &t,
        &payload,
    ))
}

/// A gradient (part 247, layout 1021): `ARGG`, its stop count and kind, 0,
/// its start and stop, then each stop's location and colour by name.
fn gradient_csi(name: &str, kind: u32, o: &Orientation, stops: &[String]) -> Vec<u8> {
    let mut t = Vec::new();
    composition(&mut t, 0.0);
    tlv(&mut t, 0x3ee, &1u32.to_le_bytes());
    let mut p = b"ARGG".to_vec();
    le32(&mut p, stops.len() as u32);
    le32(&mut p, kind);
    for v in [0.0f32, o.0[0], o.0[1], o.0[2], o.0[3]] {
        p.extend_from_slice(&v.to_le_bytes());
    }
    for (i, s) in stops.iter().enumerate() {
        let location = if stops.len() == 1 {
            0.0f32
        } else {
            i as f32 / (stops.len() - 1) as f32
        };
        p.extend_from_slice(&location.to_le_bytes());
        le32(&mut p, s.len() as u32 + 1);
        p.extend_from_slice(s.as_bytes());
        p.push(0);
    }
    data_csi(name, LAYOUT_GRADIENT, 0, 0, 0, &[0; 4], &t, &p)
}

/// One entry of a stack's or a group's list.
struct Entry {
    rect: (i32, i32, u32, u32),
    blend: u32,
    opacity: f32,
    part: u16,
    identifier: u16,
    /// Glass for a layer, lighting for a group, 0 for the background.
    flag: u32,
    blur: f32,
    fill: String,
    /// A group's specular, translucency and shadow.
    effects: [u32; 5],
}

/// A stack (layout 1019) or a group (layout 1020): its entries, back to
/// front, in four lists (0x3f4, 0x3fc to 0x3fe).
fn layered_csi(name: &str, layout: u16, size: u32, entries: &[Entry]) -> Vec<u8> {
    let n = entries.len() as u32;
    let list = |each: &dyn Fn(&Entry, &mut Vec<u8>)| {
        let mut v = Vec::new();
        le32(&mut v, n);
        le32(&mut v, 0);
        for e in entries {
            each(e, &mut v);
        }
        v
    };
    let mut t = Vec::new();
    tlv(
        &mut t,
        0x3f4,
        &list(&|e, v| {
            le32(v, 0);
            v.extend_from_slice(&e.rect.0.to_le_bytes());
            v.extend_from_slice(&e.rect.1.to_le_bytes());
            le32(v, e.rect.2);
            le32(v, e.rect.3);
            le32(v, e.blend);
            v.extend_from_slice(&e.opacity.to_le_bytes());
            le32(v, 16);
            for (a, x) in [
                (ATTR_ELEMENT, ELEMENT_ICON),
                (ATTR_PART, e.part),
                (ATTR_IDENTIFIER, e.identifier),
            ] {
                v.extend_from_slice(&a.to_le_bytes());
                v.extend_from_slice(&x.to_le_bytes());
            }
            le32(v, 0);
        }),
    );
    tlv(
        &mut t,
        0x3fc,
        &list(&|e, v| {
            le32(v, e.flag);
            v.extend_from_slice(&e.blur.to_le_bytes());
            le32(v, e.fill.len() as u32 + 1);
            v.extend_from_slice(e.fill.as_bytes());
            v.push(0);
        }),
    );
    tlv(
        &mut t,
        0x3fd,
        &list(&|e, v| e.effects.iter().for_each(|x| le32(v, *x))),
    );
    tlv(&mut t, 0x3fe, &list(&|_, v| v.extend_from_slice(&[0; 12])));
    composition(&mut t, 1.0);
    if layout == LAYOUT_ICON_STACK {
        let uti = b"public.layeredimage\0";
        let mut u = Vec::new();
        le32(&mut u, uti.len() as u32);
        le32(&mut u, 0);
        u.extend_from_slice(uti);
        tlv(&mut t, 0x3ed, &u);
    }
    tlv(&mut t, 0x3ee, &1u32.to_le_bytes());
    data_csi(
        name,
        layout,
        0,
        size,
        100,
        b"ATAD",
        &t,
        &[b"DWAR".as_slice(), &[0u8; 8]].concat(),
    )
}

/// Where a layer goes on the canvas: its image's size scaled by its and
/// its group's scales (rounded half to even), centred and translated (its
/// group's scale applying to its own translation), the corner rounded down.
fn rect(width: f64, height: f64, group: Position, layer: Position) -> (i32, i32, u32, u32) {
    let s = group.scale * layer.scale;
    let c = f64::from(CANVAS) / 2.0;
    let (cx, cy) = (
        c + group.tx + group.scale * layer.tx,
        c + group.ty + group.scale * layer.ty,
    );
    let (w, h) = ((width * s).max(0.0), (height * s).max(0.0));
    let (x, y) = (cx - w / 2.0, cy - h / 2.0);
    (
        x.floor() as i32,
        y.floor() as i32,
        w.round_ties_even() as u32,
        h.round_ties_even() as u32,
    )
}

/// The name identifier Xcode files a name under: a 64-bit djb2 of its
/// UTF-8 bytes with seed 100823, its four 16-bit limbs folded as a base-33
/// polynomial, modulo 2^16.
pub fn name_identifier(name: &str) -> u16 {
    let mut h: u64 = 100_823;
    for &c in name.as_bytes() {
        h = h.wrapping_mul(33).wrapping_add(u64::from(c));
    }
    let limb = |k: u32| (h >> (16 * k)) & 0xffff;
    (limb(0)
        .wrapping_mul(35937)
        .wrapping_add(limb(1) * 1089)
        .wrapping_add(limb(2) * 33)
        .wrapping_add(limb(3))
        & 0xffff) as u16
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_take_xcodes_identifiers() {
        // Facets of an Xcode 26 catalog for iOS.
        for (name, id) in [
            ("AppIcon", 6849),
            ("AppIcon/Group", 55059),
            ("AppIcon_Assets/Color-3", 34310),
            ("AppIcon_Assets/Gradient-2", 29778),
            ("AppIcon_Assets/lazer", 61427),
        ] {
            assert_eq!(name_identifier(name), id, "{name}");
        }
    }

    #[test]
    fn an_svg_with_a_document_type_gives_its_view_box() {
        let svg = br##"<?xml version="1.0" encoding="UTF-8" standalone="no"?>
<!DOCTYPE svg PUBLIC "-//W3C//DTD SVG 1.1//EN" "http://www.w3.org/Graphics/SVG/1.1/DTD/svg11.dtd">
<svg width="100%" height="100%" viewBox="0 0 395 437" xmlns="http://www.w3.org/2000/svg"><path d="M0 0h10v10z" fill="#fff"/></svg>"##;
        assert_eq!(svg_size(svg), Some((395.0, 437.0)));
        assert!(svg_is_light(svg));
    }

    #[test]
    fn a_layer_lands_scaled_by_its_group_about_the_centre() {
        let group = Position {
            scale: 1.68,
            tx: 0.0,
            ty: 0.0,
        };
        let layer = Position {
            scale: 1.29,
            tx: 0.0,
            ty: -25.714,
        };
        let (x, y, w, h) = rect(395.0, 437.0, group, layer);
        assert_eq!((w, h), (856, 947));
        assert_eq!((x, y), (83, -5));
    }
}
