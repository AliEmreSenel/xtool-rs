//! `AppIntentsMacros`: the schema macros - `@AppIntent(schema:)`,
//! `@AppEntity(schema:)`, `@AppEnum(schema:)` - and `@UnionValue`.
//!
//! Apple's implementation ships with Xcode alone, as a macOS binary, and
//! its output is not documented. These expansions are written from the
//! contract the SDK's interface states: the roles each macro declares, the
//! conformances it may add, and what those protocols require that their
//! extensions leave without a default. They make the code type-check and
//! behave as written; the metadata Xcode extracts from an app's intents is
//! a separate build step, so the system does not learn of them.

use super::syntax::{self, Tokens};
use super::{Expansion, Request};

pub fn expand(req: &Request) -> Expansion {
    match (req.type_name.as_str(), req.role.as_str()) {
        ("AppIntentMacro", "memberAttribute") => wrap_stored(req, "@Parameter", &[]),
        ("AppIntentMacro", "extension") => conform(req, &["AppIntent", "AssistantSchemaIntent"]),
        ("AppEntityMacro", "memberAttribute") => wrap_stored(req, "@Property", &["id"]),
        ("AppEntityMacro", "extension") => conform(req, &["AppEntity", "AssistantSchemaEntity"]),
        ("AppEnumMacro", "extension") => conform(req, &["AppEnum", "AssistantSchemaEnum"]),
        ("_UnionValueMacro", "extension") => union_value(req),
        _ => Expansion::unsupported(req),
    }
}

/// A schema type declares its parameters or properties as plain stored
/// properties, and the macro wraps each one: an intent's in `@Parameter`,
/// an entity's in `@Property`. The wrappers start out with no value, so an
/// intent has its `init()`, and an entity's initializer can set a property
/// before it has set the rest. A property that already carries an
/// attribute, a default value or accessors is left as written, and so are
/// the names in `skip` - an entity's `id` is its identity, not a property.
///
/// The wrappers go by the names `AppIntent` and `AppEntity` give them, which
/// the type's own conformance resolves - the conformance this macro's
/// extension adds. Named `AppIntents.EntityProperty` instead, the wrapper
/// type is resolved without it, and checking `[ArtistEntity]` against the
/// wrapper's requirements can reach another entity before its macros have
/// expanded: the compiler then finds it no intent value.
fn wrap_stored(req: &Request, attribute: &str, skip: &[&str]) -> Expansion {
    let tokens = Tokens::new(&req.decl);
    let Some(var) = syntax::var(&tokens) else {
        return Expansion::of(Vec::new());
    };
    let stored = var.keyword == "var"
        && var.attributes.is_empty()
        && !var.has_modifier("static")
        && !var.has_modifier("class")
        && !var.has_modifier("lazy")
        && matches!(var.bindings.as_slice(), [b] if b.name.as_deref().is_some_and(|n| !skip.contains(&n))
            && b.ty.is_some() && b.value.is_none() && !b.accessors);
    if !stored {
        return Expansion::of(Vec::new());
    }
    Expansion::of(vec![attribute.to_owned()])
}

/// The protocols of the macro's conformance list that `wanted` names and
/// the type does not conform to yet. The compiler passes the latter as the
/// inheritance clause of a placeholder: `struct Placeholder: P, Q {}`.
fn missing(req: &Request, wanted: &[&str]) -> Vec<String> {
    let list = req.conformances.as_deref().unwrap_or("");
    let t = Tokens::new(list);
    let Some(placeholder) = syntax::type_decl(&t) else {
        return Vec::new();
    };
    placeholder
        .inherited
        .into_iter()
        .filter(|name| {
            let last = name.rsplit('.').next().unwrap_or(name);
            wanted.contains(&last)
        })
        .collect()
}

fn conform(req: &Request, wanted: &[&str]) -> Expansion {
    let protocols = missing(req, wanted);
    if protocols.is_empty() {
        return Expansion::of(Vec::new());
    }
    let ty = req.extended_type.as_deref().unwrap_or("").trim();
    Expansion::of(vec![format!(
        "extension {ty}: {} {{\n}}",
        protocols.join(", ")
    )])
}

/// `@UnionValue` turns an enum whose cases each carry one value into an
/// intent value: it lists the value types, hands out the value a case
/// carries, and names its cases in a plain enum the system can show.
fn union_value(req: &Request) -> Expansion {
    let tokens = Tokens::new(&req.decl);
    let Some(decl) = syntax::type_decl(&tokens) else {
        return Expansion::error("@UnionValue applies to an enum");
    };
    let cases = syntax::cases(&tokens, decl.body);
    let mut payloads = Vec::new();
    for case in &cases {
        let Some(payload) = &case.payload else {
            return Expansion::error(&format!(
                "@UnionValue case '{}' carries no value",
                case.name
            ));
        };
        // `case song(SongEntity)` or `case song(_ entity: SongEntity)`.
        let t = Tokens::new(payload);
        let parts = t.split_commas(0, t.len(), true);
        let [(a, b)] = parts.as_slice() else {
            return Expansion::error(&format!(
                "@UnionValue case '{}' must carry one value",
                case.name
            ));
        };
        let colon = (*a..*b).find(|&i| t.is(i, ":") && !t.is(i + 1, ":"));
        let ty = match colon {
            Some(c) => t.span(c + 1, *b),
            None => t.span(*a, *b),
        };
        payloads.push((case.name.clone(), ty.to_owned()));
    }
    let protocols = missing(req, &["_IntentValueRepresentable", "AppUnionValue"]);
    if protocols.is_empty() {
        return Expansion::of(Vec::new());
    }
    // A public union's conformance needs public witnesses.
    let access = decl
        .modifiers
        .iter()
        .find_map(|m| match m.as_str() {
            "public" | "open" => Some("public "),
            "package" => Some("package "),
            _ => None,
        })
        .unwrap_or("");
    let ty = req
        .extended_type
        .as_deref()
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .unwrap_or(&decl.name);
    let names: Vec<String> = payloads
        .iter()
        .map(|(name, _)| format!("        case {name}"))
        .collect();
    let types: Vec<String> = payloads
        .iter()
        .map(|(_, ty)| format!("{ty}.self"))
        .collect();
    let values: Vec<String> = payloads
        .iter()
        .map(|(name, _)| format!("        case .{name}(let value):\n            return value"))
        .collect();
    Expansion::of(vec![format!(
        "extension {ty}: {protocols} {{\n    {access}enum Cases: Swift.String, AppIntents.AppUnionValueCasesProviding {{\n        {access}typealias UnionValue = {ty}\n{names}\n    }}\n    {access}static var allIntentValueTypes: [any AppIntents._IntentValue.Type] {{\n        [{types}]\n    }}\n    {access}var asIntentValue: any AppIntents._IntentValue {{\n        switch self {{\n{values}\n        }}\n    }}\n    {access}static var defaultResolverSpecification: AppIntents.EmptyResolverSpecification<{ty}> {{\n        AppIntents.EmptyResolverSpecification()\n    }}\n}}",
        protocols = protocols.join(", "),
        names = names.join("\n"),
        types = types.join(", "),
        values = values.join("\n"),
    )])
}
