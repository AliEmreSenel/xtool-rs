//! `SwiftUIMacros`: `@Animatable` and the helper macros its expansion
//! carries, after OpenAppleMacros' reimplementation
//! (<https://github.com/xtool-org/OpenAppleMacros>, MIT).
//!
//! `@Animatable` makes a type `Animatable` from its stored properties: a
//! member role adds a freestanding `#_SwiftUIAnimatableDataProperty` that
//! names the properties, and an `animatableData` that reads and writes the
//! storage it declares. Which storage - `AnimatableValues` or nested
//! `AnimatablePair`s - is the SDK's choice, by the overload of
//! `_animatableMacroKind()` the deployment target picks, and so is which
//! helper macro the compiler asks for.

use serde_json::{json, Value};

use super::swiftui::unique_name;
use super::syntax::{self, Tokens};
use super::{Expansion, Request};

pub fn expand(req: &Request) -> Option<Expansion> {
    Some(match (req.type_name.as_str(), req.role.as_str()) {
        ("AnimatableValuesMacro", "member") => members(req),
        ("AnimatableValuesMacro", "extension") => conformance(req),
        // `@AnimatableIgnored` only marks a property the member role skips.
        ("AnimatableIgnoredMacro", _) => Expansion::of(Vec::new()),
        ("AnimatableValuesDataPropertyMacro", _) => data_property(req, false),
        ("AnimatablePairDataPropertyMacro", _) => data_property(req, true),
        ("AnimatableValuesDataMacro", _) => data_accessors(req, false),
        ("AnimatablePairDataMacro", _) => data_accessors(req, true),
        ("AnimatablePropertyMacro", _) => first_argument(req),
        ("InvalidAnimatablePropertyMacro", _) => Expansion::error(
            "Cannot automatically synthesize 'animatableData'. Mark this property with '@AnimatableIgnored', or conform its type to 'Animatable' or 'VectorArithmetic'.",
        ),
        _ => return None,
    })
}

/// The type's members: `(name, line)` of each stored `var` the macro
/// animates, and whether the type declares `animatableData` itself.
fn animated(req: &Request) -> (Vec<(String, u64)>, bool) {
    let tokens = Tokens::new(&req.decl);
    let Some(decl) = syntax::type_decl(&tokens) else {
        return (Vec::new(), false);
    };
    let mut properties = Vec::new();
    let mut declares_data = false;
    for (start, end) in syntax::members(&tokens, decl.body) {
        let member = Tokens::new(tokens.span(start, end));
        let Some(var) = syntax::var(&member) else {
            continue;
        };
        if var
            .bindings
            .iter()
            .any(|b| b.name.as_deref() == Some("animatableData"))
        {
            declares_data = true;
        }
        let ignored = var
            .attributes
            .iter()
            .any(|a| a.name.rsplit('.').next() == Some("AnimatableIgnored"));
        if var.keyword != "var"
            || ignored
            || var.has_modifier("static")
            || var.has_modifier("class")
        {
            continue;
        }
        for binding in &var.bindings {
            let (Some(name), true) = (&binding.name, is_stored(binding)) else {
                continue;
            };
            // The line of the binding's name, in the file.
            let at = (start..end)
                .find(|&i| tokens.text(i) == name.as_str())
                .unwrap_or(start);
            properties.push((name.clone(), syntax::line_of(&tokens, at, req.line)));
        }
    }
    (properties, declares_data)
}

/// A binding with storage: no accessors, or only observers.
fn is_stored(binding: &syntax::Binding) -> bool {
    !binding.accessors || binding.observed
}

fn members(req: &Request) -> Expansion {
    let (properties, declares_data) = animated(req);
    if declares_data {
        return Expansion::of(Vec::new());
    }
    if properties.is_empty() {
        return Expansion::error(
            "'@Animatable' macro has no effect; it can only attach to types with animatable properties.",
        );
    }
    let name = unique_name(&req.discriminator, "_animatableData");
    let context = json!({
        "animatableDataName": name,
        "fileName": Value::String(req.file.clone()).to_string(),
        "varDecls": properties
            .iter()
            .map(|(name, line)| json!({"name": name, "line": line.to_string()}))
            .collect::<Vec<_>>(),
    });
    Expansion::of(vec![format!(
        "#_SwiftUIAnimatableDataProperty(animatableMacroContext: #\"{context}\"#, kind: SwiftUICore._animatableMacroKind())\n\nnonisolated var animatableData: some VectorArithmetic {{\n    get {{\n        {name}\n    }}\n    set {{\n        nonisolated func inferType<T, U>(_ t: T) -> U {{\n            t as! U\n        }}\n        {name} = inferType(newValue)\n    }}\n}}"
    )])
}

fn conformance(req: &Request) -> Expansion {
    if animated(req).1 {
        return Expansion::of(Vec::new());
    }
    let ty = req.extended_type.as_deref().unwrap_or("").trim();
    Expansion::of(vec![format!(
        "extension {ty}: nonisolated SwiftUICore.Animatable {{}}"
    )])
}

/// The context the member role wrote into `#_SwiftUIAnimatableDataProperty`.
fn context(req: &Request) -> Option<Value> {
    let tokens = Tokens::new(&req.decl);
    let open = (0..tokens.len()).find(|&i| tokens.is(i, "("))?;
    let close = tokens.closing(open);
    let (_, literal) = syntax::arguments(&tokens, (open + 1, close))
        .into_iter()
        .find(|(label, _)| label.as_deref() == Some("animatableMacroContext"))?;
    let raw = literal.strip_prefix("#\"")?.strip_suffix("\"#")?;
    serde_json::from_str(raw).ok()
}

/// The storage `animatableData` reads: each property's animatable value,
/// read through the property's own type, gathered into one value.
fn data_property(req: &Request, pair: bool) -> Expansion {
    let Some(context) = context(req) else {
        return Expansion::of(Vec::new());
    };
    let name = context["animatableDataName"].as_str().unwrap_or_default();
    let file = context["fileName"].as_str().unwrap_or("\"\"");
    let properties: Vec<(&str, &str)> = context["varDecls"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|p| Some((p["name"].as_str()?, p["line"].as_str()?)))
        .collect();
    if properties.is_empty() {
        return Expansion::of(Vec::new());
    }
    let lines: Vec<String> = properties
        .iter()
        .map(|(property, line)| {
            format!(
                "#sourceLocation(file: {file}, line: {line})\nlet {property} = #_SwiftUIAnimatableProperty(Self[_animatableType: \\.{property}])\n#sourceLocation()"
            )
        })
        .collect();
    let names: Vec<&str> = properties.iter().map(|(n, _)| *n).collect();
    let (attribute, result) = if pair {
        (
            "_AnimatablePairData",
            pair_expression(&names, 4, true, false),
        )
    } else {
        (
            "_AnimatableData",
            format!("SwiftUICore.AnimatableValues({})", names.join(", ")),
        )
    };
    Expansion::of(vec![format!(
        "@SwiftUICore.{attribute}\nprivate nonisolated var {name} = {{\n    {}\n    return {result}\n}}()",
        lines.join("\n")
    )])
}

/// The storage's accessors: each property's value, read and written
/// through the property's own type.
fn data_accessors(req: &Request, pair: bool) -> Expansion {
    let tokens = Tokens::new(&req.decl);
    // The names the storage's closure binds with `let`.
    let Some(open) = (0..tokens.len()).find(|&i| tokens.is(i, "{")) else {
        return Expansion::of(Vec::new());
    };
    let close = tokens.closing(open);
    let mut names = Vec::new();
    let mut depth = 0usize;
    for i in open + 1..close {
        match tokens.text(i) {
            "(" | "[" | "{" => depth += 1,
            ")" | "]" | "}" => depth = depth.saturating_sub(1),
            "let" if depth == 0 && tokens.kind(i + 1) == Some(syntax::Kind::Ident) => {
                names.push(tokens.text(i + 1).to_owned());
            }
            _ => {}
        }
    }
    if names.is_empty() {
        return Expansion::of(Vec::new());
    }
    let getters: Vec<String> = names
        .iter()
        .map(|n| format!("let {n} = self[_animatableValue: \\.{n}]"))
        .collect();
    let setters: Vec<String> = names
        .iter()
        .enumerate()
        .map(|(index, n)| {
            let value = if pair {
                pair_path(index, names.len())
            } else if names.len() == 1 {
                "newValue.value".to_owned()
            } else {
                format!("newValue.value.{index}")
            };
            format!("self[_animatableValue: \\.{n}] = {value}")
        })
        .collect();
    let refs: Vec<&str> = names.iter().map(String::as_str).collect();
    let result = if pair {
        pair_expression(&refs, 4, false, false)
    } else {
        format!("SwiftUICore.AnimatableValues({})", refs.join(", "))
    };
    Expansion::of(vec![
        format!(
            "get {{\n    {}\n    return {result}\n}}",
            getters.join("\n    ")
        ),
        format!("set {{\n    {}\n}}", setters.join("\n    ")),
    ])
}

/// Nested `AnimatablePair`s over `values`, split in halves; `zero_leaves`
/// reads each leaf's `.zero`, the shape the storage is declared with.
fn pair_expression(values: &[&str], indent: usize, zero_leaves: bool, nested: bool) -> String {
    if values.len() == 1 {
        return format!("{}{}", values[0], if zero_leaves { ".zero" } else { "" });
    }
    let middle = values.len() / 2;
    let zero_child = zero_leaves && values.len() > 2;
    let nested_indent = indent + if nested { 0 } else { 4 };
    let left = pair_expression(&values[..middle], nested_indent, zero_child, true);
    let right = pair_expression(&values[middle..], nested_indent, zero_child, true);
    let padding = " ".repeat(indent);
    let child = if nested {
        padding.clone()
    } else {
        format!("{padding}    ")
    };
    format!("SwiftUICore.AnimatablePair(\n{child}{left},\n{child}{right}\n{padding})")
}

/// Where value `index` of `count` sits in the nested pairs.
fn pair_path(index: usize, count: usize) -> String {
    if count <= 1 {
        return "newValue".to_owned();
    }
    let middle = count / 2;
    if index < middle {
        format!(
            "newValue.first{}",
            &pair_path(index, middle)["newValue".len()..]
        )
    } else {
        format!(
            "newValue.second{}",
            &pair_path(index - middle, count - middle)["newValue".len()..]
        )
    }
}

/// `#_SwiftUIAnimatableProperty(T.self)`: the type it names.
fn first_argument(req: &Request) -> Expansion {
    let tokens = Tokens::new(&req.decl);
    let Some(open) = (0..tokens.len()).find(|&i| tokens.is(i, "(")) else {
        return Expansion::of(vec!["()".to_owned()]);
    };
    let close = tokens.closing(open);
    match syntax::arguments(&tokens, (open + 1, close))
        .into_iter()
        .next()
    {
        Some((_, expression)) => Expansion::of(vec![expression]),
        None => Expansion::of(vec!["()".to_owned()]),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pairs_split_in_halves() {
        assert_eq!(pair_path(0, 3), "newValue.first");
        assert_eq!(pair_path(1, 3), "newValue.second.first");
        assert_eq!(pair_path(2, 3), "newValue.second.second");
        // A lone value reads its zero; a pair's leaves do from three values
        // on, the shape OpenAppleMacros measured.
        assert_eq!(pair_expression(&["a"], 4, true, false), "a.zero");
        assert_eq!(
            pair_expression(&["a", "b"], 4, true, false),
            "SwiftUICore.AnimatablePair(\n        a,\n        b\n    )"
        );
    }
}
