//! `StateReportingMacros`: `@ReportableMetadata`, which reports a type's
//! stored properties as its metadata, and the markers that rename one -
//! `@ReportableMetadataKey("key")` - or leave one out -
//! `@ReportableMetadataIgnored`.

use super::syntax::{self, Tokens};
use super::{Expansion, Request};

pub fn expand(req: &Request) -> Expansion {
    match (req.type_name.as_str(), req.role.as_str()) {
        ("ReportableMetadata", "member") => metadata_dictionary(req),
        ("ReportableMetadata", "extension") => conformance(req),
        ("ReportableMetadataIgnored" | "ReportableMetadataKey", _) => Expansion::of(Vec::new()),
        _ => Expansion::unsupported(req),
    }
}

fn leaf(name: &str) -> &str {
    name.rsplit('.').next().unwrap_or(name).trim()
}

/// `metadataDictionary`: each stored property under its name, or the key
/// its marker gives it, as a `ReportableMetadataValue`; an optional one
/// only when it holds a value.
fn metadata_dictionary(req: &Request) -> Expansion {
    let t = Tokens::new(&req.decl);
    let Some(decl) = syntax::type_decl(&t) else {
        return Expansion::error("'@ReportableMetadata' applies to a struct, class or enum");
    };
    let mut lines = Vec::new();
    for member in syntax::members(&t, decl.body) {
        let m = Tokens::new(t.span(member.0, member.1));
        let Some(var) = syntax::var(&m) else { continue };
        if var.has_modifier("static")
            || var.has_modifier("class")
            || var
                .attributes
                .iter()
                .any(|a| leaf(&a.name) == "ReportableMetadataIgnored")
        {
            continue;
        }
        let key = var
            .attributes
            .iter()
            .find(|a| leaf(&a.name) == "ReportableMetadataKey")
            .and_then(|a| a.args)
            .map(|(from, to)| m.span(from, to).trim().to_owned());
        for binding in &var.bindings {
            let Some(name) = &binding.name else { continue };
            if binding.block.is_some() && !binding.observed {
                continue;
            }
            let plain = name.trim_matches('`');
            let key = key.clone().unwrap_or_else(|| format!("\"{plain}\""));
            let optional = binding.optional
                || binding
                    .ty
                    .as_deref()
                    .is_some_and(|ty| ty.trim_start().starts_with("Optional<"));
            lines.push(if optional {
                format!(
                    "if let value = self.{name} {{\n    metadata[{key}] = StateReporting.ReportableMetadataValue(value)\n}}"
                )
            } else {
                format!("metadata[{key}] = StateReporting.ReportableMetadataValue(self.{name})")
            });
        }
    }
    let access = if decl.modifiers.iter().any(|m| m == "public" || m == "open") {
        "public "
    } else if decl.modifiers.iter().any(|m| m == "package") {
        "package "
    } else {
        ""
    };
    let body: String = lines
        .iter()
        .map(|line| {
            line.split('\n')
                .map(|l| format!("    {l}\n"))
                .collect::<String>()
        })
        .collect();
    Expansion::of(vec![format!(
        "{access}var metadataDictionary: [Swift.String: StateReporting.ReportableMetadataValue] {{\n    var metadata: [Swift.String: StateReporting.ReportableMetadataValue] = [:]\n{body}    return metadata\n}}"
    )])
}

fn conformance(req: &Request) -> Expansion {
    let wanted = req
        .conformances
        .as_deref()
        .map(Tokens::new)
        .and_then(|c| syntax::type_decl(&c).map(|p| p.inherited))
        .unwrap_or_default()
        .into_iter()
        .filter(|name| leaf(name) == "ReportableMetadata")
        .collect::<Vec<_>>();
    if wanted.is_empty() {
        return Expansion::of(Vec::new());
    }
    let ty = req.extended_type.as_deref().unwrap_or("").trim();
    Expansion::of(vec![format!(
        "extension {ty}: {} {{\n}}",
        wanted.join(", ")
    )])
}
