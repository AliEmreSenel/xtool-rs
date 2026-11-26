//! `FoundationModelsMacros`: `@Generable`, `@Guide` and
//! `@SessionPropertyEntry`.
//!
//! A `@Generable` type describes itself to the model as a schema, writes
//! itself out as generated content, and reads itself back from it - whole,
//! and as the `PartiallyGenerated` value a streamed response fills in one
//! property at a time. A struct is an object of its stored properties, each
//! with the description and guides its `@Guide` gives; an enum is one of its
//! case names, or, when its cases carry values, one of a set of objects
//! told apart by their `type`. The expansions take the shape
//! OpenAppleMacros' reimplementation (<https://github.com/xtool-org/OpenAppleMacros>,
//! MIT) gives them, after Apple's own. `@Generable(name:)` names its schema
//! after the type: the SDK has no schema initializer that takes a name.
//!
//! `@Guide` is read by `@Generable` and expands to nothing.
//! `@SessionPropertyEntry` is `@Entry` for a language model session's
//! properties.

use super::syntax::{self, Kind, Tokens};
use super::{Expansion, Request};

pub fn expand(req: &Request) -> Expansion {
    match (req.type_name.as_str(), req.role.as_str()) {
        ("GenerableMacro", "member") => generable_members(req),
        ("GenerableMacro", "extension") => generable_conformance(req),
        ("GuideMacro", _) => guide(req),
        ("SessionPropertyEntryMacro", "peer") => session_key(req),
        ("SessionPropertyEntryMacro", "accessor") => session_accessors(req),
        ("SessionPropertyEntryDefaultValueMacro", _) => session_default(req),
        _ => Expansion::unsupported(req),
    }
}

/// One member of a type's body, in order: a value the macro reads, or a
/// `#if` directive line the generated code repeats around it.
enum Item<T> {
    Value(T),
    Directive(String),
}

fn values<T>(items: &[Item<T>]) -> impl Iterator<Item = &T> {
    items.iter().filter_map(|item| match item {
        Item::Value(value) => Some(value),
        Item::Directive(_) => None,
    })
}

fn has_directives<T>(items: &[Item<T>]) -> bool {
    items.iter().any(|item| matches!(item, Item::Directive(_)))
}

/// The items rendered one per line: each value by `render`, each
/// directive as written.
fn render<T>(items: &[Item<T>], render: impl Fn(&T) -> String) -> String {
    items
        .iter()
        .map(|item| match item {
            Item::Value(value) => render(value),
            Item::Directive(line) => line.clone(),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn indent(text: &str, by: usize) -> String {
    let pad = " ".repeat(by);
    text.split('\n')
        .map(|line| {
            if line.is_empty() {
                String::new()
            } else {
                format!("{pad}{line}")
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn leaf(name: &str) -> &str {
    name.rsplit('.').next().unwrap_or(name).trim()
}

fn unbackticked(name: &str) -> &str {
    name.strip_prefix('`')
        .and_then(|n| n.strip_suffix('`'))
        .unwrap_or(name)
}

fn upper_first(name: &str) -> String {
    let mut chars = name.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}

/// The `@Generable(...)` arguments a schema takes.
#[derive(Default)]
struct Options {
    description: Option<String>,
    explicit_nil: Option<String>,
}

fn options(req: &Request) -> Options {
    let t = Tokens::new(&req.attribute);
    let mut options = Options::default();
    let Some(args) = syntax::prefix(&t, 0)
        .attributes
        .first()
        .and_then(|a| a.args)
    else {
        return options;
    };
    for (label, value) in syntax::arguments(&t, args) {
        match label.as_deref() {
            Some("description") => options.description = Some(value.trim().to_owned()),
            Some("representNilExplicitlyInGeneratedContent") => {
                options.explicit_nil = Some(value.trim().to_owned())
            }
            _ => {}
        }
    }
    options
}

/// A stored property of a generable struct.
struct Property {
    name: String,
    key: String,
    ty: String,
    description: Option<String>,
    guides: Vec<String>,
}

/// The directive line a member starting with `#` is: `#if os(iOS)`.
fn directive(t: &Tokens, (start, end): (usize, usize)) -> Option<String> {
    if !t.is(start, "#") || !matches!(t.text(start + 1), "if" | "elseif" | "else" | "endif") {
        return None;
    }
    let line = t.span(start, end);
    Some(line.lines().next().unwrap_or(line).trim().to_owned())
}

/// The stored properties of a struct's body, with the `#if` lines among
/// them.
fn stored_properties(t: &Tokens, body: (usize, usize)) -> Vec<Item<Property>> {
    let mut items = Vec::new();
    for member in syntax::members(t, body) {
        if let Some(line) = directive(t, member) {
            items.push(Item::Directive(line));
            continue;
        }
        let m = Tokens::new(t.span(member.0, member.1));
        let Some(var) = syntax::var(&m) else { continue };
        if var.has_modifier("static") || var.has_modifier("class") {
            continue;
        }
        let guide = var.attributes.iter().find(|a| leaf(&a.name) == "Guide");
        let (mut description, mut guides) = (None, Vec::new());
        if let Some(args) = guide.and_then(|g| g.args) {
            for (label, value) in syntax::arguments(&m, args) {
                match label.as_deref() {
                    Some("description") => description = Some(value.trim().to_owned()),
                    _ => guides.push(value.trim().to_owned()),
                }
            }
        }
        for binding in &var.bindings {
            let (Some(name), Some(ty)) = (&binding.name, &binding.ty) else {
                continue;
            };
            if binding.block.is_some() {
                continue;
            }
            items.push(Item::Value(Property {
                name: name.clone(),
                key: unbackticked(name).to_owned(),
                ty: ty.trim().to_owned(),
                description: description.clone(),
                guides: guides.clone(),
            }));
        }
    }
    items
}

fn property_schema(p: &Property) -> String {
    let mut arguments = vec![format!("name: \"{}\"", p.key)];
    if let Some(description) = &p.description {
        arguments.push(format!("description: {description}"));
    }
    arguments.push(format!("type: {}.self", p.ty));
    if !p.guides.is_empty() {
        arguments.push(format!("guides: [{}]", p.guides.join(", ")));
    }
    format!(
        "FoundationModels.GenerationSchema.Property({})",
        arguments.join(", ")
    )
}

/// `static var generationSchema`, for an object of `properties`.
fn schema(access: &str, options: &Options, properties: &[Item<Property>]) -> String {
    let mut arguments = vec!["type: Self.self".to_owned()];
    if let Some(description) = &options.description {
        arguments.push(format!("description: {description}"));
    }
    if let Some(explicit) = &options.explicit_nil {
        arguments.push(format!(
            "representNilExplicitlyInGeneratedContent: {explicit}"
        ));
    }
    if has_directives(properties) {
        arguments.push("properties: properties".to_owned());
        let additions = render(properties, |p| {
            format!("properties.append({})", property_schema(p))
        });
        return format!(
            "nonisolated {access}static var generationSchema: FoundationModels.GenerationSchema {{\n    var properties = [FoundationModels.GenerationSchema.Property]()\n{}\n    return FoundationModels.GenerationSchema(\n{}\n    )\n}}",
            indent(&additions, 4),
            indent(&arguments.join(",\n"), 8),
        );
    }
    let list = values(properties)
        .map(property_schema)
        .collect::<Vec<_>>()
        .join(",\n");
    arguments.push(format!("properties: [\n{}\n]", indent(&list, 4)));
    format!(
        "nonisolated {access}static var generationSchema: FoundationModels.GenerationSchema {{\n    FoundationModels.GenerationSchema(\n{}\n    )\n}}",
        indent(&arguments.join(",\n"), 8),
    )
}

/// `var generatedContent`: the properties written out by name, an absent
/// optional left out unless the schema asks for explicit nils.
fn generated_content(
    access: &str,
    properties: &[Item<Property>],
    explicit_nil: Option<&str>,
) -> String {
    let additions = render(properties, |p| {
        format!("addProperty(name: \"{}\", value: self.{})", p.key, p.name)
    });
    format!(
        "nonisolated {access}var generatedContent: FoundationModels.GeneratedContent {{\n    let explicitNil = {}\n    var properties = [(name: String, value: any FoundationModels.ConvertibleToGeneratedContent)]()\n{}    return FoundationModels.GeneratedContent(\n        properties: properties,\n        uniquingKeysWith: {{ _, second in\n            second\n        }}\n    )\n    func addProperty(name: String, value: some FoundationModels.Generable) {{\n        properties.append((name: name, value: value))\n    }}\n    func addProperty(name: String, value: (some FoundationModels.Generable)?) {{\n        if explicitNil || value != nil {{\n            properties.append((name: name, value: value))\n        }}\n    }}\n}}",
        explicit_nil.unwrap_or("false"),
        if additions.is_empty() {
            String::new()
        } else {
            format!("{}\n", indent(&additions, 4))
        },
    )
}

fn read_properties(properties: &[Item<Property>]) -> String {
    render(properties, |p| {
        format!(
            "self.{} = try content.value(forProperty: \"{}\")",
            p.name, p.key
        )
    })
}

/// `struct PartiallyGenerated`: each property optional, as far as a
/// streamed response has filled it in, and an identity of its own unless
/// the type has one.
fn partial_struct(access: &str, properties: &[Item<Property>], synthesize_id: bool) -> String {
    let conformance = if synthesize_id {
        "Identifiable, nonisolated FoundationModels.ConvertibleFromGeneratedContent"
    } else {
        "nonisolated FoundationModels.ConvertibleFromGeneratedContent"
    };
    let mut declarations = Vec::new();
    let mut assignments = Vec::new();
    if synthesize_id {
        declarations.push(format!("{access}var id: FoundationModels.GenerationID"));
        assignments.push("self.id = content.id ?? FoundationModels.GenerationID()".to_owned());
    }
    let fields = render(properties, |p| {
        format!("{access}var {}: {}.PartiallyGenerated?", p.name, p.ty)
    });
    if !fields.is_empty() {
        declarations.push(fields);
    }
    let reads = read_properties(properties);
    if !reads.is_empty() {
        assignments.push(reads);
    }
    format!(
        "nonisolated {access}struct PartiallyGenerated: {conformance} {{\n{}\n    nonisolated {access}init(_ content: FoundationModels.GeneratedContent) throws {{\n{}\n    }}\n}}",
        indent(&declarations.join("\n"), 4),
        indent(&assignments.join("\n"), 8),
    )
}

/// One value an enum case carries.
struct Value {
    label: Option<String>,
    /// The name it goes by in the case's object: its label, its internal
    /// name, or `value`, `value1`... for unlabeled ones.
    name: String,
    ty: String,
}

struct Case {
    name: String,
    values: Vec<Value>,
}

/// The values of a case's payload: `(Int, label: String, _ inner: Bool)`.
fn case_values(payload: &str) -> Vec<Value> {
    let t = Tokens::new(payload);
    let mut unlabeled = 0;
    let mut out = Vec::new();
    for (a, b) in t.split_commas(0, t.len(), true) {
        // A default value is no part of the type.
        let b = (a..b).find(|&i| t.is_assign(i)).unwrap_or(b);
        let colon =
            (a..b).find(|&i| t.is(i, ":") && !t.is(i + 1, ":") && (i == a || !t.is(i - 1, ":")));
        let (label, internal, ty) = match colon {
            Some(c) => {
                let names: Vec<&str> = (a..c).map(|i| t.text(i)).collect();
                match names.as_slice() {
                    [first] => (Some(*first), None, t.span(c + 1, b)),
                    [first, second] => (Some(*first), Some(*second), t.span(c + 1, b)),
                    _ => (None, None, t.span(c + 1, b)),
                }
            }
            None => (None, None, t.span(a, b)),
        };
        let label = label.filter(|l| *l != "_").map(str::to_owned);
        let name = match (&internal, &label) {
            (Some(internal), _) => internal.to_string(),
            (None, Some(label)) => label.clone(),
            (None, None) => {
                let name = if unlabeled == 0 {
                    "value".to_owned()
                } else {
                    format!("value{unlabeled}")
                };
                unlabeled += 1;
                name
            }
        };
        out.push(Value {
            label,
            name: unbackticked(&name).to_owned(),
            ty: ty.trim().to_owned(),
        });
    }
    out
}

/// An enum's cases, with the `#if` lines among them.
fn enum_cases(t: &Tokens, body: (usize, usize)) -> Vec<Item<Case>> {
    let mut items = Vec::new();
    for member in syntax::members(t, body) {
        if let Some(line) = directive(t, member) {
            items.push(Item::Directive(line));
            continue;
        }
        let m = Tokens::new(t.span(member.0, member.1));
        if !(0..m.len()).any(|i| m.is(i, "case") && m.kind(i) == Some(Kind::Ident)) {
            continue;
        }
        for case in syntax::cases(&m, (0, m.len())) {
            items.push(Item::Value(Case {
                values: case.payload.as_deref().map(case_values).unwrap_or_default(),
                name: case.name,
            }));
        }
    }
    items
}

fn unexpected(variable: &str, what: &str) -> String {
    format!(
        "if #available(iOS 27.0, macOS 27.0, visionOS 27.0, *) {{\n    throw FoundationModels.GeneratedContent.ParsingError(rawContent: content.jsonString, debugDescription: \"Unexpected {what} \\\"\\({variable})\\\" for \\(Self.self)\")\n}} else {{\n    throw FoundationModels.LanguageModelSession.GenerationError.decodingFailure(FoundationModels.LanguageModelSession.GenerationError.Context(debugDescription: \"Unexpected {what} \\\"\\({variable})\\\" for \\(Self.self)\"))\n}}"
    )
}

/// Reading a case back: by its name, for plain cases, or by the `type` of
/// its object, with the values it carries.
fn case_initializer(cases: &[Item<Case>], payloads: bool, raw: bool) -> String {
    if !payloads && raw {
        return format!(
            "let rawValue = try content.value(String.self)\nif let value = Self(rawValue: rawValue) {{\n    self = value\n}} else {{\n{}\n}}",
            indent(&unexpected("rawValue", "rawValue"), 4)
        );
    }
    let branches = render(cases, |case| {
        let name = &case.name;
        let key = unbackticked(name);
        if case.values.is_empty() {
            return format!("case \"{key}\":\n    self = .{name}");
        }
        let arguments: Vec<String> = case
            .values
            .iter()
            .map(|v| {
                let read = format!("try content.value(forProperty: \"{}\")", v.name);
                match &v.label {
                    Some(label) => format!("{label}: {read}"),
                    None => read,
                }
            })
            .collect();
        format!(
            "case \"{key}\":\n    self = .{name}({})",
            arguments.join(", ")
        )
    });
    let (read, variable, what) = if payloads {
        (
            "let type: String = try content.value(forProperty: \"type\")",
            "type",
            "type",
        )
    } else {
        (
            "let rawValue = try content.value(String.self)",
            "rawValue",
            "value",
        )
    };
    format!(
        "{read}\nswitch {variable} {{\n{branches}\ndefault:\n{}\n}}",
        indent(&unexpected(variable, what), 4)
    )
}

/// `@Guide`: stored properties alone take guides.
fn guide(req: &Request) -> Expansion {
    let t = Tokens::new(&req.decl);
    match syntax::var(&t) {
        Some(var)
            if !var.has_modifier("static")
                && !var.has_modifier("class")
                && var.bindings.iter().all(|b| b.block.is_none()) =>
        {
            Expansion::of(Vec::new())
        }
        _ => Expansion::error("'@Guide' can only be used with a stored property."),
    }
}

/// The type `@Generable` is attached to, or the error it reports.
fn generable_type(t: &Tokens) -> Result<syntax::TypeDecl, Expansion> {
    let decl = syntax::type_decl(t)
        .filter(|d| d.keyword == "struct" || d.keyword == "enum")
        .ok_or_else(|| Expansion::error("'@Generable' can only be used on structs and enums."))?;
    if decl.inherited.iter().any(|i| leaf(i) == "Generable") {
        return Err(Expansion::error(
            "Type already conforms to 'Generable'. Remove the '@Generable' macro or delete the existing conformance.",
        ));
    }
    Ok(decl)
}

fn access(decl: &syntax::TypeDecl) -> &'static str {
    if decl.modifiers.iter().any(|m| m == "public" || m == "open") {
        "public "
    } else if decl.modifiers.iter().any(|m| m == "package") {
        "package "
    } else {
        ""
    }
}

/// Whether the type's body declares a `PartiallyGenerated` of its own.
fn declares_partial(t: &Tokens, body: (usize, usize)) -> bool {
    (body.0..body.1).any(|i| {
        t.is(i, "PartiallyGenerated")
            && i > 0
            && matches!(
                t.text(i - 1),
                "struct" | "enum" | "class" | "actor" | "typealias"
            )
    })
}

fn is_string_enum(decl: &syntax::TypeDecl) -> bool {
    decl.inherited
        .first()
        .is_some_and(|first| leaf(first) == "String")
}

fn generable_members(req: &Request) -> Expansion {
    let t = Tokens::new(&req.decl);
    let decl = match generable_type(&t) {
        Ok(decl) => decl,
        Err(e) => return e,
    };
    let options = options(req);
    let access = access(&decl);
    if decl.keyword == "struct" {
        let properties = stored_properties(&t, decl.body);
        let mut members = vec![
            schema(access, &options, &properties),
            generated_content(access, &properties, options.explicit_nil.as_deref()),
        ];
        if !declares_partial(&t, decl.body) {
            let identifiable = decl.inherited.iter().any(|i| leaf(i) == "Identifiable");
            let has_id = values(&properties).any(|p| p.key == "id");
            members.push(partial_struct(
                access,
                &properties,
                !identifiable && !has_id,
            ));
        }
        return Expansion::of(members);
    }
    let cases = enum_cases(&t, decl.body);
    if values(&cases).next().is_none() {
        return Expansion::error("Generable enums must have at least one case.");
    }
    let mut arguments = vec!["type: Self.self".to_owned()];
    if let Some(description) = &options.description {
        arguments.push(format!("description: {description}"));
    }
    if values(&cases).any(|c| !c.values.is_empty()) {
        return payload_enum_members(
            req,
            access,
            &options,
            &cases,
            arguments,
            !declares_partial(&t, decl.body),
        );
    }
    // An enum of plain cases is one of its names.
    let raw = is_string_enum(&decl);
    let choice = |c: &Case| {
        if raw {
            format!("{}.rawValue", c.name)
        } else {
            format!("\"{}\"", unbackticked(&c.name))
        }
    };
    let schema = if has_directives(&cases) {
        arguments.push("anyOf: choices".to_owned());
        format!(
            "nonisolated {access}static var generationSchema: FoundationModels.GenerationSchema {{\n    var choices = [String]()\n{}\n    return FoundationModels.GenerationSchema({})\n}}",
            indent(&render(&cases, |c| format!("choices.append({})", choice(c))), 4),
            arguments.join(", ")
        )
    } else {
        arguments.push(format!(
            "anyOf: [{}]",
            values(&cases).map(choice).collect::<Vec<_>>().join(", ")
        ));
        format!(
            "nonisolated {access}static var generationSchema: FoundationModels.GenerationSchema {{\n    FoundationModels.GenerationSchema({})\n}}",
            arguments.join(", ")
        )
    };
    let content = if raw {
        format!("nonisolated {access}var generatedContent: FoundationModels.GeneratedContent {{\n    rawValue.generatedContent\n}}")
    } else {
        let branches = render(&cases, |c| {
            format!(
                "case .{}:\n    \"{}\".generatedContent",
                c.name,
                unbackticked(&c.name)
            )
        });
        format!(
            "nonisolated {access}var generatedContent: FoundationModels.GeneratedContent {{\n    switch self {{\n{}\n    }}\n}}",
            indent(&branches, 4)
        )
    };
    Expansion::of(vec![schema, content])
}

/// An enum whose cases carry values: each case is an object of its own -
/// a private `Discriminated…` type whose `type` names the case - and the
/// enum is one of them.
fn payload_enum_members(
    _req: &Request,
    access: &str,
    options: &Options,
    cases: &[Item<Case>],
    mut arguments: Vec<String>,
    include_partial: bool,
) -> Expansion {
    let discriminated = |c: &Case| format!("Discriminated{}", upper_first(unbackticked(&c.name)));
    let mut members = Vec::new();
    if include_partial {
        let partial_cases = render(cases, |c| {
            if c.values.is_empty() {
                return format!("case {}", c.name);
            }
            let parameters: Vec<String> = c
                .values
                .iter()
                .map(|v| match &v.label {
                    Some(label) => format!("{label}: {}.PartiallyGenerated?", v.ty),
                    None => format!("{}.PartiallyGenerated?", v.ty),
                })
                .collect();
            format!("case {}({})", c.name, parameters.join(", "))
        });
        members.push(format!(
            "nonisolated {access}enum PartiallyGenerated: nonisolated FoundationModels.ConvertibleFromGeneratedContent {{\n{}\n    nonisolated {access}init(_ content: FoundationModels.GeneratedContent) throws {{\n{}\n    }}\n}}",
            indent(&partial_cases, 4),
            indent(&case_initializer(cases, true, false), 8),
        ));
    }
    let schema = if has_directives(cases) {
        arguments.push("anyOf: choices".to_owned());
        format!(
            "nonisolated {access}static var generationSchema: FoundationModels.GenerationSchema {{\n    var choices = [any FoundationModels.Generable.Type]()\n{}\n    return FoundationModels.GenerationSchema({})\n}}",
            indent(&render(cases, |c| format!("choices.append({}.self)", discriminated(c))), 4),
            arguments.join(", ")
        )
    } else {
        let types = values(cases)
            .map(|c| format!("{}.self", discriminated(c)))
            .collect::<Vec<_>>()
            .join(",\n");
        arguments.push(format!("anyOf: [\n{}\n]", indent(&types, 4)));
        format!(
            "nonisolated {access}static var generationSchema: FoundationModels.GenerationSchema {{\n    FoundationModels.GenerationSchema(\n{}\n    )\n}}",
            indent(&arguments.join(",\n"), 8)
        )
    };
    members.push(schema);
    // Each case's object: its `type`, constant, and the values it carries.
    let mut structs = Vec::new();
    for item in cases {
        let c = match item {
            Item::Value(c) => c,
            Item::Directive(line) => {
                structs.push(line.clone());
                continue;
            }
        };
        let mut properties = vec![Item::Value(Property {
            name: "type".to_owned(),
            key: "type".to_owned(),
            ty: "String".to_owned(),
            description: None,
            guides: vec![format!(".constant(\"{}\")", unbackticked(&c.name))],
        })];
        for v in &c.values {
            properties.push(Item::Value(Property {
                name: v.name.clone(),
                key: v.name.clone(),
                ty: v.ty.clone(),
                description: None,
                guides: Vec::new(),
            }));
        }
        let fields: Vec<String> = values(&properties)
            .map(|p| format!("let {}: {}", p.name, p.ty))
            .collect();
        let object_options = Options {
            description: None,
            explicit_nil: options.explicit_nil.clone(),
        };
        structs.push(format!(
            "private nonisolated struct {}: nonisolated FoundationModels.Generable {{\n{}\n    nonisolated init(_ content: FoundationModels.GeneratedContent) throws {{\n{}\n    }}\n{}\n{}\n}}",
            discriminated(c),
            indent(&fields.join("\n"), 4),
            indent(&read_properties(&properties), 8),
            indent(&schema_of(&object_options, &properties), 4),
            indent(&generated_content("", &properties, options.explicit_nil.as_deref()), 4),
        ));
    }
    members.push(structs.join("\n"));
    let branches = render(cases, |c| {
        let bindings: Vec<String> = c.values.iter().map(|v| format!("let {}", v.name)).collect();
        let pattern = if bindings.is_empty() {
            format!(".{}", c.name)
        } else {
            format!(".{}({})", c.name, bindings.join(", "))
        };
        let mut entries = vec![format!("\"type\": \"{}\"", unbackticked(&c.name))];
        entries.extend(
            c.values
                .iter()
                .map(|v| format!("\"{}\": {}", v.name, v.name)),
        );
        format!(
            "case {pattern}:\n    FoundationModels.GeneratedContent(properties: [{}])",
            entries.join(", ")
        )
    });
    members.push(format!(
        "nonisolated {access}var generatedContent: FoundationModels.GeneratedContent {{\n    switch self {{\n{}\n    }}\n}}",
        indent(&branches, 4)
    ));
    Expansion::of(members)
}

/// A case object's schema: the object schema, under no access level.
fn schema_of(options: &Options, properties: &[Item<Property>]) -> String {
    schema("", options, properties)
}

/// `@Generable`'s conformance: the initializer that reads the type back
/// from generated content.
fn generable_conformance(req: &Request) -> Expansion {
    let t = Tokens::new(&req.decl);
    let Ok(decl) = generable_type(&t) else {
        return Expansion::of(Vec::new());
    };
    let wanted = req
        .conformances
        .as_deref()
        .map(Tokens::new)
        .and_then(|c| syntax::type_decl(&c))
        .is_some_and(|placeholder| placeholder.inherited.iter().any(|i| leaf(i) == "Generable"));
    if !wanted {
        return Expansion::of(Vec::new());
    }
    let access = access(&decl);
    let availability: String = decl
        .attributes
        .iter()
        .filter(|a| leaf(&a.name) == "available")
        .map(|a| match a.args {
            Some((from, to)) => format!("@{}({})\n", a.name, t.span(from, to)),
            None => format!("@{}\n", a.name),
        })
        .collect();
    let body = if decl.keyword == "struct" {
        read_properties(&stored_properties(&t, decl.body))
    } else {
        let cases = enum_cases(&t, decl.body);
        let payloads = values(&cases).any(|c| !c.values.is_empty());
        case_initializer(&cases, payloads, is_string_enum(&decl))
    };
    let ty = req.extended_type.as_deref().unwrap_or(&decl.name).trim();
    let body = if body.is_empty() {
        String::new()
    } else {
        format!("\n{}\n    ", indent(&body, 8))
    };
    Expansion::of(vec![format!(
        "{availability}extension {ty}: nonisolated FoundationModels.Generable {{\n    nonisolated {access}init(_ content: FoundationModels.GeneratedContent) throws {{{body}}}\n}}"
    )])
}

/// Whether the declaration sits in an extension of `SessionPropertyValues`.
fn in_session_values(req: &Request) -> bool {
    req.lexical.first().is_some_and(|context| {
        let t = Tokens::new(context);
        syntax::type_decl(&t).is_some_and(|d| {
            let name: String = d.name.split_whitespace().collect();
            d.keyword == "extension"
                && (name == "SessionPropertyValues"
                    || name == "FoundationModels.SessionPropertyValues")
        })
    })
}

/// The one plainly named `var` a session property entry is, with its type
/// and initial value.
fn session_property(
    req: &Request,
    need_value: bool,
) -> Result<(String, Option<String>, Option<String>), Expansion> {
    let t = Tokens::new(&req.decl);
    let var = syntax::var(&t).ok_or_else(|| Expansion::of(Vec::new()))?;
    if var.keyword == "let" {
        return Err(Expansion::error(
            "'@SessionPropertyEntry' can only be applied to a 'var' declaration",
        ));
    }
    if !need_value && (var.has_modifier("static") || var.has_modifier("class")) {
        return Err(Expansion::error(
            "'@SessionPropertyEntry' cannot be applied to a static member",
        ));
    }
    let [binding] = var.bindings.as_slice() else {
        return Err(Expansion::error(
            "'@SessionPropertyEntry' can only be applied to a 'var' declaration with a simple name",
        ));
    };
    let name = binding
        .name
        .clone()
        .ok_or_else(|| Expansion::error("Expected an identifier for the property"))?;
    if !need_value && binding.block.is_some() {
        return Err(Expansion::error(
            "'@SessionPropertyEntry' can only be applied to a stored property",
        ));
    }
    if need_value && binding.value.is_none() {
        return Err(Expansion::error("Property missing a default value"));
    }
    Ok((name, binding.ty.clone(), binding.value.clone()))
}

fn session_key(req: &Request) -> Expansion {
    if !in_session_values(req) {
        return Expansion::error(
            "'@SessionPropertyEntry' macro can only attach to var declarations inside extensions of SessionPropertyValues",
        );
    }
    let (name, ty, value) = match session_property(req, true) {
        Ok(p) => p,
        Err(e) => return e,
    };
    let annotation = ty.map(|ty| format!(": {}", ty.trim())).unwrap_or_default();
    Expansion::of(vec![format!(
        "private struct __Key_{name}: FoundationModels.SessionPropertyKey {{\n    @FoundationModels.__SessionPropertyEntryDefaultValue\n    static var defaultValue{annotation} = {}\n}}",
        value.unwrap_or_default().trim()
    )])
}

fn session_accessors(req: &Request) -> Expansion {
    let (name, ..) = match session_property(req, false) {
        Ok(p) => p,
        Err(e) => return e,
    };
    Expansion::of(vec![
        format!("get {{\n    self[__Key_{name}.self]\n}}"),
        format!("set {{\n    self[__Key_{name}.self] = newValue\n}}"),
        format!("_modify {{\n    yield &self[__Key_{name}.self]\n}}"),
    ])
}

/// The key's default value, computed afresh on each read.
fn session_default(req: &Request) -> Expansion {
    let t = Tokens::new(&req.decl);
    match syntax::var(&t).and_then(|v| v.bindings.first().and_then(|b| b.value.clone())) {
        Some(value) => Expansion::of(vec![format!("get {{\n    {}\n}}", value.trim())]),
        None => Expansion::of(Vec::new()),
    }
}
