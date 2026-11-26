//! `AppIntentsMacros`: the schema macros - `@AppIntent(schema:)`,
//! `@AppEntity(schema:)`, `@AppEnum(schema:)` and the `@AssistantIntent`,
//! `@AssistantEntity` and `@AssistantEnum` they replace - `@UnionValue`, and
//! an entity's `@ComputedProperty` and `@DeferredProperty`.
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
        ("AssistantIntentMacros", "memberAttribute") => wrap_stored(req, "@Parameter", &[]),
        ("AssistantIntentMacros", "extension") => conform(req, &["AssistantSchemaIntent"]),
        ("AssistantEntityMacros", "memberAttribute") => wrap_stored(req, "@Property", &["id"]),
        ("AssistantEntityMacros", "extension") => {
            conform(req, &["AppEntity", "AssistantSchemaEntity"])
        }
        ("AssistantEnumMacros", "extension") => conform(req, &["AssistantSchemaEnum"]),
        ("_UnionValueMacro", "extension") => union_value(req),
        ("EntityPropertyMacro", "peer") => entity_property(req),
        // The property keeps the accessors it is written with.
        ("EntityPropertyMacro", "accessor") => entity_property_accessors(req),
        ("ModelDelegationIntentMacro", _) => Expansion::error(
            "xtool does not implement '_ModelDelegationIntent': the SDK marks it internal and \
             does not state what its generated 'perform()' does",
        ),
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

/// The type an attached macro's declaration sits in, from the compiler's
/// lexical context: `LandmarkEntity` for `struct LandmarkEntity: AppEntity {}`.
fn enclosing_type(req: &Request) -> Option<String> {
    req.lexical.iter().find_map(|source| {
        let t = Tokens::new(source);
        let decl = syntax::type_decl(&t)?;
        let name = decl.name.split('<').next().unwrap_or(&decl.name).trim();
        (!name.is_empty()).then(|| name.to_owned())
    })
}

/// How a computed property's accessors read: whether its getter is `async`
/// or `throws`, and whether it has a setter. A block of statements alone is
/// a plain getter.
fn accessor_effects(t: &Tokens, block: (usize, usize)) -> (bool, bool, bool) {
    let (mut is_async, mut throws, mut set) = (false, false, false);
    let mut depth = 0usize;
    let mut i = block.0 + 1;
    while i < block.1 {
        match t.text(i) {
            "(" | "[" | "{" => depth += 1,
            ")" | "]" | "}" => depth = depth.saturating_sub(1),
            "get" if depth == 0 => {
                let mut j = i + 1;
                while j < block.1 && !t.is(j, "{") {
                    is_async |= t.is(j, "async");
                    throws |= t.is(j, "throws");
                    j += 1;
                }
            }
            "set" if depth == 0 => set = true,
            _ => {}
        }
        i += 1;
    }
    (is_async, throws, set)
}

/// `@ComputedProperty` and `@DeferredProperty` show an entity's computed
/// property to the system: beside the property stands the `EntityProperty`
/// that reads it - through its key path, or through its asynchronous getter
/// for a deferred one - as `_name`, where the system finds an entity's
/// properties, and its projection `$name`. The attribute's arguments are the
/// property's own: `title:`, `indexingKey:`, `customIndexingKey:`.
fn entity_property(req: &Request) -> Expansion {
    let tokens = Tokens::new(&req.decl);
    let Some(var) = syntax::var(&tokens) else {
        return Expansion::error("this attribute applies to a computed property of an entity");
    };
    let [binding] = var.bindings.as_slice() else {
        return Expansion::error("this attribute applies to one property at a time");
    };
    let (Some(name), Some(ty), Some(block)) = (&binding.name, &binding.ty, binding.block) else {
        return Expansion::error(
            "this attribute applies to a computed property with an explicit type",
        );
    };
    if binding.observed {
        return Expansion::error("this attribute applies to a computed property");
    }
    let Some(entity) = enclosing_type(req) else {
        return Expansion::error("this attribute applies to a property of an entity");
    };
    let attribute = Tokens::new(&req.attribute);
    let mut arguments = syntax::prefix(&attribute, 0)
        .attributes
        .first()
        .and_then(|a| a.args)
        .map(|(from, to)| attribute.span(from, to).trim().to_owned())
        .unwrap_or_default();
    if !arguments.is_empty() {
        arguments.push_str(", ");
    }
    let (is_async, throws, set) = accessor_effects(&tokens, block);
    let reader = if is_async || throws {
        format!(
            "asyncGetter: {{ (entity: {entity}) async throws -> {ty} in {}{}entity.{name} }}",
            if throws { "try " } else { "" },
            if is_async { "await " } else { "" },
        )
    } else if set {
        format!("getSetter: \\{entity}.{name}")
    } else {
        format!("getter: \\{entity}.{name}")
    };
    let access = var
        .modifiers
        .iter()
        .find(|m| {
            matches!(
                m.as_str(),
                "public" | "open" | "package" | "internal" | "fileprivate" | "private"
            )
        })
        .map(|m| {
            if m == "open" {
                "public ".to_owned()
            } else {
                format!("{m} ")
            }
        })
        .unwrap_or_default();
    let stat = if var.has_modifier("static") {
        "static "
    } else {
        ""
    };
    Expansion::of(vec![
        format!(
            "private {stat}let _{name} = AppIntents.EntityProperty<{ty}>(identifier: \"{name}\", {arguments}{reader})"
        ),
        format!("{access}{stat}var ${name}: AppIntents.EntityProperty<{ty}> {{\n    _{name}\n}}"),
    ])
}

fn entity_property_accessors(req: &Request) -> Expansion {
    let tokens = Tokens::new(&req.decl);
    match syntax::var(&tokens)
        .as_ref()
        .and_then(|v| v.bindings.first())
    {
        Some(binding) if binding.block.is_some() && !binding.observed => Expansion::of(Vec::new()),
        _ => Expansion::error("this attribute applies to a computed property of an entity"),
    }
}
