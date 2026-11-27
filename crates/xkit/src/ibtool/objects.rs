//! UIKit runtime properties, as Xcode-compiled nibs encode them. XML attributes are
//! design-time values; copying them verbatim does not encode a UIKit object.

use super::{class_of, El};
use crate::nib::{self, Object, Value as V};

struct Graph<'a> {
    nodes: Vec<&'a El>,
    objects: Vec<Object>,
    module: &'a str,
}

fn collect<'a>(el: &'a El, out: &mut Vec<&'a El>) {
    if matches!(
        el.name.as_str(),
        "outlet" | "outletCollection" | "action" | "segue" | "exit" | "buttonConfiguration"
    ) {
        return;
    }
    if el.id().is_some() {
        out.push(el);
    }
    for child in &el.children {
        collect(child, out);
    }
}

fn object(class: &str, properties: Vec<(&str, V)>) -> Object {
    Object {
        class: class.into(),
        properties: properties.into_iter().map(|(k, v)| (k.into(), v)).collect(),
    }
}

fn array(ids: Vec<u32>) -> Object {
    let mut properties = vec![("NSInlinedValue".into(), V::Bool(true))];
    properties.extend(
        ids.into_iter()
            .map(|id| ("UINibEncoderEmptyKey".into(), V::Reference(id))),
    );
    Object {
        class: "NSArray".into(),
        properties,
    }
}

fn number(el: &El, name: &str, default: f64) -> f64 {
    el.attr(name)
        .and_then(|s| s.parse().ok())
        .unwrap_or(default)
}

fn enumeration(value: Option<&str>, names: &[&str], default: i64) -> V {
    V::Integer(
        value
            .and_then(|v| names.iter().position(|s| *s == v))
            .map_or(default, |i| i as i64),
    )
}

impl<'a> Graph<'a> {
    fn push(&mut self, object: Object) -> u32 {
        let id = self.objects.len() as u32;
        self.objects.push(object);
        id
    }
    fn list(&mut self, ids: Vec<u32>) -> V {
        V::Reference(self.push(array(ids)))
    }
    fn id(&self, id: &str) -> Option<u32> {
        self.nodes
            .iter()
            .position(|el| el.id() == Some(id))
            .map(|i| i as u32 + 1)
    }
    fn child_ref(&self, el: &El, key: &str) -> Option<V> {
        el.children
            .iter()
            .find(|c| c.attr("key") == Some(key))
            .and_then(|c| c.id())
            .and_then(|id| self.id(id))
            .map(V::Reference)
    }
    fn owner(&self, child: &El) -> Option<&'a El> {
        fn contains(parent: &El, child: &El) -> bool {
            parent
                .children
                .iter()
                .any(|el| std::ptr::eq(el, child) || (el.id().is_none() && contains(el, child)))
        }
        self.nodes
            .iter()
            .copied()
            .find(|parent| contains(parent, child))
    }
    fn color(&mut self, el: &El) -> V {
        let mut props = Vec::new();
        if let Some(name) = el.attr("systemColor") {
            props.push(("UISystemColorName", V::String(name.into())));
        }
        props.push(("UIAlpha", V::Real(number(el, "alpha", 1.))));
        if el.attr("white").is_some() {
            props.push(("UIWhite", V::Real(number(el, "white", 0.))));
            props.push(("NSColorSpace", V::Integer(4)));
            props.push(("UIColorComponentCount", V::Integer(2)));
        } else {
            for (key, attribute) in [("UIRed", "red"), ("UIGreen", "green"), ("UIBlue", "blue")] {
                props.push((key, V::Real(number(el, attribute, 0.))));
            }
            props.push(("NSColorSpace", V::Integer(2)));
            props.push(("UIColorComponentCount", V::Integer(4)));
        }
        V::Reference(self.push(object("UIColor", props)))
    }
    fn button_background(&mut self) -> V {
        // UIKit's filledButtonConfiguration archive uses a non-null background
        // with clear default colors and customization flags. UIKit then
        // resolves the fill from the button style, tint, state and traits.
        // A nil background disables that rendering even with filled style.
        let clear = self.push(object(
            "UIColor",
            vec![
                ("UISystemColorName", V::String("clearColor".into())),
                ("UIColorComponentCount", V::Integer(2)),
                ("UIWhite", V::Real(0.)),
                ("UIAlpha", V::Real(0.)),
                ("NSWhite", V::Data(b"0 0".to_vec())),
                ("NSColorSpace", V::Integer(4)),
            ],
        ));
        let mut properties = vec![
            ("backgroundColor".into(), V::Reference(clear)),
            ("strokeColor".into(), V::Reference(clear)),
            ("cornerRadius".into(), V::Real(5.95)),
            ("strokeWidth".into(), V::Real(1.)),
            ("strokeOutset".into(), V::Real(0.)),
            ("maskedCorners".into(), V::Integer(15)),
            ("backgroundInsets".into(), V::String("{0, 0, 0, 0}".into())),
            ("defaultStyle".into(), V::Integer(0)),
            ("defaultStyle_v2".into(), V::Integer(0)),
            ("backgroundColorTransformerIdentifier".into(), V::Integer(0)),
            ("strokeColorTransformerIdentifier".into(), V::Integer(0)),
            ("imageContentMode".into(), V::Integer(0)),
            ("strokeLocation".into(), V::Integer(0)),
            (
                "edgesAddingLayoutMarginsToBackgroundInsets".into(),
                V::Integer(0),
            ),
        ];
        for key in [
            "customView",
            "cornerRadius",
            "maskedCorners",
            "backgroundColor",
            "visualEffect",
            "visualEffectGroupName",
            "image",
            "imageContentMode",
            "backgroundInsets",
            "edgesAddingLayoutMarginsToBackgroundInsets",
            "backgroundColorTransformerIdentifier",
            "strokeColorTransformerIdentifier",
            "strokeOutset",
            "strokeWidth",
            "strokeColor",
        ] {
            properties.push((
                format!("hasCustomized-{key}"),
                V::Bool(matches!(key, "strokeWidth" | "strokeColor")),
            ));
        }
        V::Reference(self.push(Object {
            class: "UIBackgroundConfiguration".into(),
            properties,
        }))
    }
    fn attributed(&mut self, text: &str) -> V {
        let attrs = self.push(object(
            "NSDictionary",
            vec![("NSInlinedValue", V::Bool(true))],
        ));
        V::Reference(self.push(object(
            "NSAttributedString",
            vec![
                ("NSString", V::String(text.into())),
                ("NSAttributes", V::Reference(attrs)),
            ],
        )))
    }
    fn font(&mut self, el: &El) -> V {
        let name = el
            .attr("name")
            .unwrap_or(if el.attr("type") == Some("boldSystem") {
                ".SFUI-Semibold"
            } else {
                ".SFUI-Regular"
            });
        let traits = match el.attr("type") {
            Some("boldSystem") => 2,
            Some("italicSystem") => 1,
            _ => 0,
        };
        let font = self.push(object(
            "UIFont",
            vec![
                ("UIFontName", V::String(name.into())),
                ("UIFontPointSize", V::Real(number(el, "pointSize", 17.))),
                ("UIFontTraits", V::Integer(traits)),
                ("UISystemFont", V::Bool(el.attr("name").is_none())),
            ],
        ));
        V::Reference(font)
    }
    fn record(&mut self, el: &El) -> Object {
        let base = class_of(el);
        let mut class = base.clone();
        let mut p: Vec<(String, V)> = Vec::new();
        macro_rules! put {
            ($k:expr,$v:expr) => {
                p.push(($k.into(), $v))
            };
        }
        if el.name == "placeholder" {
            put!(
                "UIProxiedObjectIdentifier",
                V::String(
                    el.attr("placeholderIdentifier")
                        .unwrap_or("IBFilesOwner")
                        .into()
                )
            );
            return Object {
                class,
                properties: p,
            };
        }
        if let Some(custom) = el.attr("customClass") {
            class = "UIClassSwapper".into();
            let module = if el.attr("customModuleProvider") == Some("target") {
                self.module
            } else {
                el.attr("customModule").unwrap_or("")
            };
            let custom = if !module.is_empty() && !custom.contains('.') {
                format!("{module}.{custom}")
            } else {
                custom.into()
            };
            put!("UIClassName", V::String(custom));
            put!("UIOriginalClassName", V::String(base.clone()));
        }
        let controller = base.ends_with("ViewController") || base.ends_with("Controller");
        if controller {
            if let Some(view) = self.child_ref(el, "view") {
                put!("UIView", view);
            }
            put!("UIAutoresizesArchivedViewToFullSize", V::Bool(true));
            if let Some(title) = el.attr("title") {
                put!("UITitle", V::String(title.into()));
            }
            if let Some(id) = el.attr("storyboardIdentifier") {
                put!("UIStoryboardIdentifier", V::String(id.into()));
            }
            if let Some(style) = el.attr("modalPresentationStyle") {
                put!(
                    "UIModalPresentationStyle",
                    enumeration(
                        Some(style),
                        &[
                            "fullScreen",
                            "pageSheet",
                            "formSheet",
                            "currentContext",
                            "custom",
                            "overFullScreen",
                            "overCurrentContext",
                            "popover"
                        ],
                        0
                    )
                );
            }
        }
        let view = matches!(
            el.name.as_str(),
            "view"
                | "containerView"
                | "window"
                | "label"
                | "button"
                | "textField"
                | "textView"
                | "imageView"
                | "stackView"
                | "scrollView"
                | "tableView"
                | "tableViewCell"
                | "tableViewCellContentView"
                | "collectionView"
                | "collectionViewCell"
                | "collectionViewCellContentView"
                | "stepper"
                | "webView"
        );
        if view {
            if let Some(rect) = el
                .children
                .iter()
                .find(|c| c.name == "rect" && c.attr("key") == Some("frame"))
            {
                let x = number(rect, "x", 0.);
                let y = number(rect, "y", 0.);
                let w = number(rect, "width", 0.);
                let h = number(rect, "height", 0.);
                // NSCoder's geometry is a data value: marker 7 followed by
                // little-endian doubles, as localNibEncoderEncodeRect/Point.
                let data = |values: &[f64]| {
                    let mut d = vec![7];
                    for v in values {
                        d.extend(v.to_le_bytes());
                    }
                    V::Data(d)
                };
                put!("UIBounds", data(&[0., 0., w, h]));
                put!("UICenter", data(&[x + w / 2., y + h / 2.]));
            }
            // A cell's content view is a keyed child, not one of its
            // `<subviews>`: it is the cell's first subview, the one the
            // cell's own views hang from, and the cell's `UIContentView`.
            let content = match el.name.as_str() {
                "tableViewCell" | "collectionViewCell" => self.child_ref(el, "contentView"),
                _ => None,
            };
            let mut subviews = Vec::new();
            if let Some(V::Reference(id)) = &content {
                subviews.push(*id);
            }
            subviews.extend(
                el.items("subviews")
                    .filter_map(|c| c.id().and_then(|id| self.id(id))),
            );
            if !subviews.is_empty() {
                let mut array = array(subviews.clone());
                array.class = "NSMutableArray".into();
                put!("UISubviews", V::Reference(self.push(array)));
                if el.name == "stackView" {
                    put!("UIStackViewArrangedSubviews", self.list(subviews));
                }
            }
            if let Some(content) = content {
                put!("UIContentView", content);
            }
            if let Some(identifier) = el.attr("reuseIdentifier") {
                put!("UIReuseIdentifier", V::String(identifier.into()));
            }
            let constraints = el
                .items("constraints")
                .filter_map(|c| c.id().and_then(|id| self.id(id)))
                .collect::<Vec<_>>();
            if !constraints.is_empty() {
                put!("UIViewAutolayoutConstraints", self.list(constraints));
            }
            let guides = el
                .children
                .iter()
                .filter(|c| c.name == "viewLayoutGuide")
                .filter_map(|c| c.id().and_then(|id| self.id(id)))
                .collect::<Vec<_>>();
            if !guides.is_empty() {
                put!("UIViewLayoutGuides", self.list(guides));
            }
            put!("UIAutoresizeSubviews", V::Bool(true));
            put!("UIOpaque", V::Bool(el.attr("opaque") != Some("NO")));
            if el.attr("userInteractionEnabled") == Some("NO") {
                put!("UIUserInteractionDisabled", V::Bool(true));
            }
            if el.attr("translatesAutoresizingMaskIntoConstraints") == Some("NO") {
                put!(
                    "UIViewDoesNotTranslateAutoresizingMaskIntoConstraints",
                    V::Bool(true)
                );
            }
            if let Some(mask) = el.children.iter().find(|c| c.name == "autoresizingMask") {
                let bits = [
                    ("flexibleMinX", 1),
                    ("widthSizable", 2),
                    ("flexibleMaxX", 4),
                    ("flexibleMinY", 8),
                    ("heightSizable", 16),
                    ("flexibleMaxY", 32),
                ]
                .iter()
                .filter(|(key, _)| mask.attr(key) == Some("YES"))
                .map(|(_, bit)| bit)
                .sum();
                put!("UIAutoresizingMask", V::Integer(bits));
            }
        }
        for child in &el.children {
            match child.name.as_str() {
                "fontDescription" => put!("UIFont", self.font(child)),
                "color" => {
                    let key = match child.attr("key") {
                        Some("backgroundColor") => Some("UIBackgroundColor"),
                        Some("textColor") => Some("UITextColor"),
                        Some("tintColor") => Some("UITintColor"),
                        _ => None,
                    };
                    if let Some(key) = key {
                        put!(key, self.color(child));
                    }
                }
                "string" if child.attr("key") == Some("text") => {
                    put!("UIText", V::String(child.text.clone()))
                }
                _ => {}
            }
        }
        if matches!(el.name.as_str(), "label" | "textField" | "textView") {
            for (attr, key) in [("text", "UIText"), ("placeholder", "UIPlaceholder")] {
                if let Some(s) = el.attr(attr) {
                    put!(key, V::String(s.into()));
                }
            }
            put!(
                "UITextAlignment",
                enumeration(
                    el.attr("textAlignment"),
                    &["left", "center", "right", "justified", "natural"],
                    0
                )
            );
            if el.name == "label" {
                put!(
                    "UINumberOfLines",
                    V::Integer(number(el, "numberOfLines", 1.) as i64)
                );
                put!("UIEnabled", V::Bool(true));
            }
            if el.name == "textField" {
                put!(
                    "UIBorderStyle",
                    enumeration(
                        el.attr("borderStyle"),
                        &["none", "line", "bezel", "roundedRect"],
                        0
                    )
                );
                if let Some(traits) = el.children.iter().find(|c| c.name == "textInputTraits") {
                    put!(
                        "UIKeyboardType",
                        enumeration(
                            traits.attr("keyboardType"),
                            &[
                                "default",
                                "asciiCapable",
                                "numbersAndPunctuation",
                                "URL",
                                "numberPad",
                                "phonePad",
                                "namePhonePad",
                                "emailAddress",
                                "decimalPad",
                                "twitter",
                                "webSearch",
                                "asciiCapableNumberPad"
                            ],
                            0
                        )
                    );
                    put!(
                        "UIAutocorrectionType",
                        enumeration(
                            traits.attr("autocorrectionType"),
                            &["default", "no", "yes"],
                            0
                        )
                    );
                    put!(
                        "UISpellCheckingType",
                        enumeration(
                            traits.attr("spellCheckingType"),
                            &["default", "no", "yes"],
                            0
                        )
                    );
                }
            }
        }
        if el.name == "stackView" {
            put!(
                "UIStackViewAxis",
                enumeration(el.attr("axis"), &["horizontal", "vertical"], 0)
            );
            put!("UIStackViewSpacing", V::Real(number(el, "spacing", 0.)));
            put!(
                "UIStackViewDistribution",
                enumeration(
                    el.attr("distribution"),
                    &[
                        "fill",
                        "fillEqually",
                        "fillProportionally",
                        "equalSpacing",
                        "equalCentering"
                    ],
                    0
                )
            );
            put!(
                "UIStackViewAlignment",
                enumeration(
                    el.attr("alignment"),
                    &[
                        "fill",
                        "leading",
                        "firstBaseline",
                        "center",
                        "trailing",
                        "lastBaseline"
                    ],
                    0
                )
            );
        }
        if el.name == "button" {
            let title = el
                .children
                .iter()
                .find(|c| c.name == "buttonConfiguration")
                .and_then(|c| c.attr("title"))
                .or_else(|| {
                    el.children
                        .iter()
                        .find(|c| c.name == "state" && c.attr("key") == Some("normal"))
                        .and_then(|c| c.attr("title"))
                });
            if let Some(title) = title {
                let content = self.push(object(
                    "UIButtonContent",
                    vec![("UITitle", V::String(title.into()))],
                ));
                let zero = self.push(object("NSNumber", vec![("NS.intval", V::Integer(0))]));
                let dictionary = self.push(object(
                    "NSDictionary",
                    vec![
                        ("NSInlinedValue", V::Bool(true)),
                        ("UINibEncoderEmptyKey", V::Reference(zero)),
                        ("UINibEncoderEmptyKey", V::Reference(content)),
                    ],
                ));
                put!("UIButtonStatefulContent", V::Reference(dictionary));
            }
            put!(
                "UIButtonType",
                enumeration(
                    el.attr("buttonType"),
                    &[
                        "custom",
                        "system",
                        "detailDisclosure",
                        "infoLight",
                        "infoDark",
                        "contactAdd"
                    ],
                    0
                )
            );
            if let Some(config) = el.children.iter().find(|c| c.name == "buttonConfiguration") {
                let attributed_title = self.attributed(config.attr("title").unwrap_or(""));
                let background = self.button_background();
                let mut colors = Vec::new();
                for child in config.children.iter().filter(|child| child.name == "color") {
                    let key = match child.attr("key") {
                        Some("baseBackgroundColor") => {
                            Some("UIButtonConfigurationBaseBackgroundColor")
                        }
                        Some("baseForegroundColor") => {
                            Some("UIButtonConfigurationBaseForegroundColor")
                        }
                        _ => None,
                    };
                    if let Some(key) = key {
                        colors.push((key.to_owned(), self.color(child)));
                    }
                }
                let config = self.push(object(
                    "UIButtonConfiguration",
                    vec![
                        (
                            "UIButtonConfigurationButtonStyle",
                            enumeration(
                                config.attr("style"),
                                &[
                                    "plain",
                                    "gray",
                                    "tinted",
                                    "filled",
                                    "bordered",
                                    "borderedTinted",
                                    "borderedProminent",
                                    "borderless",
                                ],
                                0,
                            ),
                        ),
                        ("UIButtonConfigurationTitle", attributed_title),
                        ("UIButtonConfigurationBackground", background),
                        ("UIButtonConfigurationImagePlacement", V::Integer(2)),
                        ("UIButtonConfigurationTitlePadding", V::Real(1.)),
                    ],
                ));
                self.objects[config as usize].properties.extend(colors);
                put!("UIButtonConfiguration", V::Reference(config));
            }
        }
        if el.name == "viewLayoutGuide" {
            if let Some(owner) = self
                .owner(el)
                .and_then(|o| o.id())
                .and_then(|id| self.id(id))
            {
                put!("UILayoutGuideOwningView", V::Reference(owner));
            }
            put!(
                "UILayoutGuideIdentifier",
                V::String(
                    if el.attr("key") == Some("safeArea") {
                        "UIViewSafeAreaLayoutGuide"
                    } else {
                        el.attr("identifier").unwrap_or("")
                    }
                    .into()
                )
            );
            put!("UILayoutGuideShouldBeArchived", V::Bool(true));
            if el.attr("key") == Some("safeArea") {
                if let (Some(guide), Some(owner)) = (
                    el.id().and_then(|id| self.id(id)),
                    self.owner(el)
                        .and_then(|o| o.id())
                        .and_then(|id| self.id(id)),
                ) {
                    // A layout guide carries these four system-supplied
                    // named constraints. UIKit updates their constants as the
                    // view's safe-area insets change. A named guide alone is
                    // unconstrained and can collapse to zero size.
                    let mut constraints = Vec::new();
                    for (name, attr, first, second) in [
                        ("top", 3, guide, owner),
                        ("left", 1, guide, owner),
                        ("bottom", 4, owner, guide),
                        ("right", 2, owner, guide),
                    ] {
                        constraints.push(self.push(object(
                            "NSLayoutConstraint",
                            vec![
                                ("NSFirstItem", V::Reference(first)),
                                ("NSSecondItem", V::Reference(second)),
                                ("NSFirstAttribute", V::Integer(attr)),
                                ("NSSecondAttribute", V::Integer(attr)),
                                ("NSFirstAttributeV2", V::Integer(attr)),
                                ("NSSecondAttributeV2", V::Integer(attr)),
                                ("NSRelation", V::Integer(0)),
                                ("NSMultiplier", V::Real(1.)),
                                ("NSConstantV2", V::Real(0.)),
                                ("NSPriority", V::Integer(1000)),
                                ("NSShouldBeArchived", V::Bool(false)),
                                (
                                    "NSLayoutIdentifier",
                                    V::String(format!("UIViewSafeAreaLayoutGuide-{name}")),
                                ),
                            ],
                        )));
                    }
                    put!("UILayoutGuideSystemConstraints", self.list(constraints));
                    put!("UILayoutGuideOwningViewIsLocked", V::Bool(true));
                }
            }
        }
        if el.name == "constraint" {
            let owner = self
                .owner(el)
                .and_then(|o| o.id())
                .and_then(|id| self.id(id));
            if let Some(first) = el.attr("firstItem").and_then(|id| self.id(id)).or(owner) {
                put!("NSFirstItem", V::Reference(first));
            }
            let attrs = [
                "notAnAttribute",
                "left",
                "right",
                "top",
                "bottom",
                "leading",
                "trailing",
                "width",
                "height",
                "centerX",
                "centerY",
                "lastBaseline",
                "firstBaseline",
                "leftMargin",
                "rightMargin",
                "topMargin",
                "bottomMargin",
                "leadingMargin",
                "trailingMargin",
                "centerXWithinMargins",
                "centerYWithinMargins",
            ];
            put!(
                "NSFirstAttribute",
                enumeration(el.attr("firstAttribute"), &attrs, 0)
            );
            put!(
                "NSSecondAttribute",
                enumeration(el.attr("secondAttribute"), &attrs, 0)
            );
            put!(
                "NSFirstAttributeV2",
                enumeration(el.attr("firstAttribute"), &attrs, 0)
            );
            put!(
                "NSSecondAttributeV2",
                enumeration(el.attr("secondAttribute"), &attrs, 0)
            );
            if let Some(second) = el.attr("secondItem").and_then(|id| self.id(id)) {
                put!("NSSecondItem", V::Reference(second));
            }
            put!(
                "NSRelation",
                V::Integer(match el.attr("relation") {
                    Some("lessThanOrEqual") => -1,
                    Some("greaterThanOrEqual") => 1,
                    _ => 0,
                })
            );
            let multiplier = el
                .attr("multiplier")
                .map(|s| {
                    if let Some((a, b)) = s.split_once(':') {
                        a.parse::<f64>().unwrap_or(1.) / b.parse::<f64>().unwrap_or(1.)
                    } else {
                        s.parse().unwrap_or(1.)
                    }
                })
                .unwrap_or(1.);
            put!("NSMultiplier", V::Real(multiplier));
            put!("NSConstantV2", V::Real(number(el, "constant", 0.)));
            put!(
                "NSPriority",
                V::Integer(number(el, "priority", 1000.) as i64)
            );
            put!("NSShouldBeArchived", V::Bool(true));
        }
        Object {
            class,
            properties: p,
        }
    }
}

pub(super) fn archive(name: &str, roots: &[&El], module: &str) -> nib::Archive {
    archive_with_scenes(name, roots, module, &[])
}

fn archive_with_scenes(
    name: &str,
    roots: &[&El],
    module: &str,
    scenes: &[(String, String)],
) -> nib::Archive {
    let mut nodes = Vec::new();
    for root in roots {
        collect(root, &mut nodes);
    }
    let mut graph = Graph {
        objects: vec![object("NSObject", vec![])],
        nodes,
        module,
    };
    for _ in &graph.nodes {
        graph.objects.push(object("NSObject", vec![]));
    }
    // Reserve every XML object before appending fonts, arrays and strings.
    for i in 0..graph.nodes.len() {
        let node = graph.nodes[i];
        graph.objects[i + 1] = graph.record(node);
    }
    let mut connections = Vec::new();
    for (i, node) in graph.nodes.clone().iter().enumerate() {
        for conn in node.items("connections") {
            if !matches!(conn.name.as_str(), "outlet" | "action") {
                continue;
            }
            if let Some(dest) = conn.attr("destination").and_then(|id| graph.id(id)) {
                let action = conn.name == "action";
                let mut properties = vec![
                    ("UISource", V::Reference(i as u32 + 1)),
                    ("UIDestination", V::Reference(dest)),
                    (
                        "UILabel",
                        V::String(
                            conn.attr(if action { "selector" } else { "property" })
                                .unwrap_or("")
                                .into(),
                        ),
                    ),
                ];
                if action {
                    properties.push(("UIEventMask", V::Integer(1 << 6)));
                }
                connections.push(graph.push(object(
                    if action {
                        "UIRuntimeEventConnection"
                    } else {
                        "UIRuntimeOutletConnection"
                    },
                    properties,
                )));
            }
        }
        // An outlet collection is one connection per property, whose
        // destination is the array of the objects the elements name, in
        // their order: UIKit builds the collection from that array, and one
        // connection per element would leave only the last. `appends` adds
        // to what the property already holds - a view's gesture
        // recognizers - rather than replacing it.
        let mut collections: Vec<(&str, Vec<u32>, bool, &str)> = Vec::new();
        for conn in node.items("connections") {
            if conn.name != "outletCollection" {
                continue;
            }
            let (Some(property), Some(dest)) = (
                conn.attr("property"),
                conn.attr("destination").and_then(|id| graph.id(id)),
            ) else {
                continue;
            };
            let appends = conn.attr("appends") == Some("YES");
            let class = conn.attr("collectionClass").unwrap_or("NSArray");
            match collections.iter_mut().find(|(name, ..)| *name == property) {
                Some(collection) => {
                    collection.1.push(dest);
                    collection.2 |= appends;
                }
                None => collections.push((property, vec![dest], appends, class)),
            }
        }
        for (property, destinations, appends, class) in collections {
            let destinations = graph.list(destinations);
            connections.push(graph.push(object(
                "UIRuntimeOutletCollectionConnection",
                vec![
                    ("UISource", V::Reference(i as u32 + 1)),
                    ("UIDestination", destinations),
                    ("UILabel", V::String(property.into())),
                    ("runtimeCollectionClassName", V::String(class.into())),
                    ("addsContentToExistingCollection", V::Bool(appends)),
                ],
            )));
        }
    }
    if let Some((index, _)) = graph
        .nodes
        .iter()
        .enumerate()
        .find(|(_, el)| class_of(el).ends_with("Controller"))
    {
        let controller = index as u32 + 1;
        if let Some(storyboard) = graph.id("__xtool_storyboard") {
            connections.push(graph.push(object(
                "UIRuntimeOutletConnection",
                vec![
                    ("UISource", V::Reference(controller)),
                    ("UIDestination", V::Reference(storyboard)),
                    ("UILabel", V::String("storyboard".into())),
                ],
            )));
        }
        let mut templates = Vec::new();
        for (i, node) in graph.nodes.clone().iter().enumerate() {
            for segue in node.items("connections").filter(|el| el.name == "segue") {
                let kind = segue.attr("kind").unwrap_or("presentation");
                let class = match kind {
                    "presentation" => "UIStoryboardPresentationSegueTemplate",
                    "modal" => "UIStoryboardModalSegueTemplate",
                    "show" => "UIStoryboardShowSegueTemplate",
                    "push" => "UIStoryboardPushSegueTemplate",
                    "unwind" => "UIStoryboardUnwindSegueTemplate",
                    _ => continue,
                };
                let mut props = vec![("UIAnimates", V::Bool(segue.attr("animates") != Some("NO")))];
                if let Some(identifier) = segue.attr("identifier") {
                    props.push(("UIIdentifier", V::String(identifier.into())));
                }
                if kind == "unwind" {
                    props.push((
                        "UIAction",
                        V::String(segue.attr("unwindAction").unwrap_or("").into()),
                    ));
                } else if let Some(destination) = segue
                    .attr("destination")
                    .and_then(|dest| scenes.iter().find(|(id, _)| id == dest))
                {
                    props.push((
                        "UIDestinationViewControllerIdentifier",
                        V::String(destination.1.clone()),
                    ));
                } else {
                    continue;
                }
                if let Some(style) = segue.attr("modalPresentationStyle") {
                    props.push((
                        "UIModalPresentationStyle",
                        enumeration(
                            Some(style),
                            &[
                                "fullScreen",
                                "pageSheet",
                                "formSheet",
                                "currentContext",
                                "custom",
                                "overFullScreen",
                                "overCurrentContext",
                                "popover",
                            ],
                            0,
                        ),
                    ));
                }
                let template = graph.push(object(class, props));
                templates.push(template);
                connections.push(graph.push(object(
                    "UIRuntimeOutletConnection",
                    vec![
                        ("UISource", V::Reference(template)),
                        ("UIDestination", V::Reference(controller)),
                        ("UILabel", V::String("viewController".into())),
                    ],
                )));
                if node.name == "button" {
                    connections.push(graph.push(object(
                        "UIRuntimeEventConnection",
                        vec![
                            ("UISource", V::Reference(i as u32 + 1)),
                            ("UIDestination", V::Reference(template)),
                            ("UILabel", V::String("perform:".into())),
                            ("UIEventMask", V::Integer(1 << 6)),
                        ],
                    )));
                }
            }
        }
        if !templates.is_empty() {
            let templates = graph.list(templates);
            graph.objects[controller as usize]
                .properties
                .push(("UIStoryboardSegueTemplates".into(), templates));
        }
    }
    let top = roots
        .iter()
        .filter_map(|el| el.id().and_then(|id| graph.id(id)))
        .collect();
    let all = (1..=graph.nodes.len() as u32).collect();
    let windows = graph
        .nodes
        .iter()
        .enumerate()
        .filter(|(_, el)| el.name == "window")
        .map(|(i, _)| i as u32 + 1)
        .collect();
    graph.objects[0] = object(
        "NSObject",
        vec![
            ("UINibTopLevelObjectsKey", graph.list(top)),
            ("UINibObjectsKey", graph.list(all)),
            ("UINibConnectionsKey", graph.list(connections)),
            ("UINibVisibleWindowsKey", graph.list(windows)),
            ("UINibKeyValuePairsKey", graph.list(vec![])),
            ("UINibAccessibilityConfigurationsKey", graph.list(vec![])),
            ("UINibTraitStorageListsKey", graph.list(vec![])),
            ("UINibName", V::String(name.into())),
        ],
    );
    nib::build(&graph.objects)
}

/// A storyboard gives its scene placeholder the instantiated controller through
/// a runtime outlet, just as an ordinary nib gives its owner the root view.
pub(super) fn archive_scene(
    name: &str,
    controller: &El,
    module: &str,
    scenes: &[(String, String)],
) -> nib::Archive {
    let owner = El {
        name: "placeholder".into(),
        attrs: vec![
            ("id".into(), "__xtool_scene_owner".into()),
            ("placeholderIdentifier".into(), "IBFilesOwner".into()),
        ],
        children: vec![El {
            name: "connections".into(),
            children: vec![El {
                name: "outlet".into(),
                attrs: vec![
                    ("property".into(), "sceneViewController".into()),
                    ("destination".into(), controller.id().unwrap_or("").into()),
                ],
                ..El::default()
            }],
            ..El::default()
        }],
        ..El::default()
    };
    let storyboard = El {
        name: "placeholder".into(),
        attrs: vec![
            ("id".into(), "__xtool_storyboard".into()),
            (
                "placeholderIdentifier".into(),
                "UIStoryboardPlaceholder".into(),
            ),
        ],
        ..El::default()
    };
    archive_with_scenes(name, &[&owner, &storyboard, controller], module, scenes)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn property<'a>(record: &'a Object, key: &str) -> &'a V {
        &record
            .properties
            .iter()
            .find(|(k, _)| k == key)
            .unwrap_or_else(|| panic!("missing {key} on {}", record.class))
            .1
    }

    #[test]
    fn storyboard_encodes_runtime_types_connections_and_navigation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("Scene.xib");
        std::fs::write(&path,r#"<document><objects>
          <viewController id="vc" customClass="Controller" customModule="Stale" customModuleProvider="target">
            <view key="view" id="root"><viewLayoutGuide key="safeArea" id="safe"/><rect key="frame" x="0" y="0" width="320" height="640"/>
              <subviews><stackView id="stack" axis="vertical" spacing="20"><constraints><constraint firstAttribute="width" constant="320" priority="750" id="width"/></constraints><subviews>
                <label id="label" text="Hello" textAlignment="center"><fontDescription key="fontDescription" type="boldSystem" pointSize="32"/></label>
                <button id="button" buttonType="system"><buttonConfiguration style="filled" title="Go"/>
                  <connections><action selector="go:" destination="vc" eventType="touchUpInside"/></connections>
                </button>
              </subviews></stackView></subviews>
            </view>
            <connections><outlet property="label" destination="label"/>
              <segue kind="presentation" identifier="next" destination="dest" modalPresentationStyle="fullScreen"/>
            </connections>
          </viewController>
        </objects></document>"#).unwrap();
        let doc = super::super::parse_xml(&path).unwrap();
        let controller = doc.items("objects").next().unwrap();
        let archive = archive_scene(
            "Scene",
            controller,
            "Demo",
            &[("dest".into(), "UIViewController-dest".into())],
        );
        let archive = nib::Archive::read(&archive.write()).unwrap();
        let records = archive.records().unwrap();
        let custom = records
            .iter()
            .find(|r| r.class == "UIClassSwapper")
            .unwrap();
        assert_eq!(
            archive.string(property(custom, "UIClassName")),
            Some("Demo.Controller")
        );
        assert_eq!(
            archive.string(property(custom, "UIOriginalClassName")),
            Some("UIViewController")
        );
        let label = records.iter().find(|r| r.class == "UILabel").unwrap();
        assert_eq!(archive.string(property(label, "UIText")), Some("Hello"));
        assert_eq!(property(label, "UITextAlignment"), &V::Integer(1));
        assert!(!label
            .properties
            .iter()
            .any(|(k, _)| k == "text" || k == "textAlignment"));
        let font = records.iter().find(|r| r.class == "UIFont").unwrap();
        assert_eq!(property(font, "UIFontTraits"), &V::Integer(2));
        assert_eq!(property(font, "UIFontPointSize"), &V::Real(32.));
        let stack = records.iter().find(|r| r.class == "UIStackView").unwrap();
        assert_eq!(property(stack, "UIStackViewAxis"), &V::Integer(1));
        assert_eq!(property(stack, "UIStackViewSpacing"), &V::Real(20.));
        let V::Reference(items) = property(stack, "UIStackViewArrangedSubviews") else {
            panic!("arranged subviews")
        };
        assert_eq!(
            property(&records[*items as usize], "NSInlinedValue"),
            &V::Bool(true)
        );
        assert_eq!(
            records[*items as usize]
                .properties
                .iter()
                .filter(|(k, _)| k == "UINibEncoderEmptyKey")
                .count(),
            2
        );
        let action = records
            .iter()
            .find(|r| r.class == "UIRuntimeEventConnection")
            .unwrap();
        assert_eq!(archive.string(property(action, "UILabel")), Some("go:"));
        assert_eq!(property(action, "UIEventMask"), &V::Integer(64));
        let V::Reference(destination) = property(action, "UIDestination") else {
            panic!("action target")
        };
        assert_eq!(&records[*destination as usize], custom);
        let segue = records
            .iter()
            .find(|r| r.class == "UIStoryboardPresentationSegueTemplate")
            .unwrap();
        assert_eq!(
            archive.string(property(segue, "UIIdentifier")),
            Some("next")
        );
        assert_eq!(
            archive.string(property(segue, "UIDestinationViewControllerIdentifier")),
            Some("UIViewController-dest")
        );
        let guide = records.iter().find(|r| r.class == "UILayoutGuide").unwrap();
        let V::Reference(system) = property(guide, "UILayoutGuideSystemConstraints") else {
            panic!("safe area system constraints")
        };
        let constraints: Vec<_> = records[*system as usize]
            .properties
            .iter()
            .filter_map(|(key, value)| match (key.as_str(), value) {
                ("UINibEncoderEmptyKey", V::Reference(id)) => Some(&records[*id as usize]),
                _ => None,
            })
            .collect();
        assert_eq!(constraints.len(), 4);
        let names: Vec<_> = constraints
            .iter()
            .map(|r| archive.string(property(r, "NSLayoutIdentifier")).unwrap())
            .collect();
        assert_eq!(
            names,
            [
                "UIViewSafeAreaLayoutGuide-top",
                "UIViewSafeAreaLayoutGuide-left",
                "UIViewSafeAreaLayoutGuide-bottom",
                "UIViewSafeAreaLayoutGuide-right"
            ]
        );
        assert!(constraints
            .iter()
            .all(|r| property(r, "NSShouldBeArchived") == &V::Bool(false)));
        let constraint = records
            .iter()
            .find(|r| r.class == "NSLayoutConstraint")
            .unwrap();
        assert_eq!(property(constraint, "NSConstantV2"), &V::Real(320.));
        assert_eq!(property(constraint, "NSPriority"), &V::Integer(750));
        assert_eq!(property(constraint, "NSFirstAttributeV2"), &V::Integer(7));
        let segue_index = records.iter().position(|r| std::ptr::eq(r, segue)).unwrap() as u32;
        assert!(records
            .iter()
            .any(|r| r.class == "UIRuntimeOutletConnection"
                && archive.string(property(r, "UILabel")) == Some("viewController")
                && property(r, "UISource") == &V::Reference(segue_index)
                && property(r, "UIDestination") == property(action, "UIDestination")));
        let config = records
            .iter()
            .find(|r| r.class == "UIButtonConfiguration")
            .unwrap();
        let V::Reference(background) = property(config, "UIButtonConfigurationBackground") else {
            panic!("button background")
        };
        let background = &records[*background as usize];
        assert_eq!(background.class, "UIBackgroundConfiguration");
        assert_eq!(
            property(background, "hasCustomized-backgroundColor"),
            &V::Bool(false)
        );
        assert_eq!(
            property(background, "hasCustomized-strokeColor"),
            &V::Bool(true)
        );
        assert_eq!(property(background, "cornerRadius"), &V::Real(5.95));
        let V::Reference(title) = property(config, "UIButtonConfigurationTitle") else {
            panic!("attributed title")
        };
        assert_eq!(records[*title as usize].class, "NSAttributedString");
        assert_eq!(
            archive.string(property(&records[*title as usize], "NSString")),
            Some("Go")
        );
    }
}
