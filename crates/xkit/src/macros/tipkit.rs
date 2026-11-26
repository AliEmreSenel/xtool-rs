//! `TipKitMacros`: a tip's `@Parameter` and `#Rule`.
//!
//! A parameter is a value TipKit keeps in its own store under the tip's
//! type and the property's name; the property reads and writes it there.
//! A rule is a predicate over one parameter or event, which TipKit's
//! `Tips.Rule` takes as a closure building predicate expressions - the
//! closure Foundation's `#Predicate` builds out of the rule's body. The
//! donation functions only TipKit knows - `donatedWithin(_:)`,
//! `largestSubset(groupedBy:)`, `smallestSubset(groupedBy:)` and a
//! `filter` that compares one field - become TipKit's own `build_`
//! functions around what `#Predicate` makes of their receivers.

use serde_json::Value;

use super::syntax::{self, Tokens};
use super::{predicate, Expansion, Request};

pub fn expand(req: &Request) -> Expansion {
    match (req.type_name.as_str(), req.role.as_str()) {
        ("ParameterMacro", "peer") => parameter_storage(req),
        ("ParameterMacro", "accessor") => parameter_accessors(req),
        _ => Expansion::unsupported(req),
    }
}

/// The property a parameter is attached to: its name, type, initial
/// value and whether it is static.
fn parameter(req: &Request) -> Result<(String, String, String, bool), Expansion> {
    let tokens = Tokens::new(&req.decl);
    let var = syntax::var(&tokens)
        .ok_or_else(|| Expansion::error("'@Parameter' applies to a property of a tip"))?;
    let [binding] = var.bindings.as_slice() else {
        return Err(Expansion::error(
            "'@Parameter' applies to one property at a time",
        ));
    };
    let (Some(name), Some(ty)) = (&binding.name, &binding.ty) else {
        return Err(Expansion::error(
            "'@Parameter' needs a property with an explicit type",
        ));
    };
    let value = match (&binding.value, binding.optional) {
        (Some(value), _) => value.trim().to_owned(),
        (None, true) => "nil".to_owned(),
        (None, false) => {
            return Err(Expansion::error(
                "'@Parameter' needs a property with an initial value",
            ))
        }
    };
    Ok((
        name.clone(),
        ty.trim().to_owned(),
        value,
        var.has_modifier("static"),
    ))
}

/// `$name`: the parameter itself, made from the tip's type, the property's
/// name, its initial value and the attribute's options.
fn parameter_storage(req: &Request) -> Expansion {
    let (name, ty, value, is_static) = match parameter(req) {
        Ok(p) => p,
        Err(e) => return e,
    };
    let attribute = Tokens::new(&req.attribute);
    let options = syntax::prefix(&attribute, 0)
        .attributes
        .first()
        .and_then(|a| a.args)
        .map(|(from, to)| attribute.span(from, to).trim().to_owned())
        .filter(|options| !options.is_empty())
        .map(|options| format!(", {options}"))
        .unwrap_or_default();
    let stat = if is_static { "static " } else { "" };
    Expansion::of(vec![format!(
        "{stat}let ${name}: TipKit.Tips.Parameter<{ty}> = TipKit.Tips.Parameter(Self.self, \"{name}\", {value}{options})"
    )])
}

/// The property reads and writes the parameter's value. The parameter is a
/// handle on TipKit's store, so a copy of it writes the same value.
fn parameter_accessors(req: &Request) -> Expansion {
    let (name, ..) = match parameter(req) {
        Ok(p) => p,
        Err(e) => return e,
    };
    Expansion::of(vec![
        format!("get {{\n    ${name}.wrappedValue\n}}"),
        format!("set {{\n    var parameter = ${name}\n    parameter.wrappedValue = newValue\n}}"),
    ])
}

/// `#Rule(input) { body }`: `Tips.Rule(input, closure)`, the closure
/// `#Predicate` builds out of the body. An error reply when the rule cannot
/// be built.
pub fn rule(req: &Request) -> Result<String, Value> {
    let fail = |message: &str| super::failure(&req.file, req.offset, message);
    let t = Tokens::new(&req.decl);
    let Some(open) = (0..t.len()).find(|&i| t.is(i, "(")) else {
        return Err(fail("'#Rule' takes a parameter or an event and a closure"));
    };
    let close = t.closing(open);
    let mut arguments = t.split_commas(open + 1, close, false);
    let closure = if t.is(close + 1, "{") {
        let end = t.closing(close + 1);
        (close + 1, end)
    } else {
        match arguments.pop() {
            Some((a, b)) if t.is(a, "{") => (a, b - 1),
            _ => return Err(fail("'#Rule' takes a closure")),
        }
    };
    let [(a, b)] = arguments.as_slice() else {
        return Err(fail(
            "xtool's '#Rule' takes one parameter or event; write one rule for each",
        ));
    };
    let input = t.span(*a, *b).trim();
    let (header, body) = predicate::closure_parts(&t, closure.0, closure.1);
    let mut rewriter = predicate::Rewriter::new(header, &req.file, req.offset, true);
    let body = rewriter.extract(body)?;
    let built = rewriter.predicate(&body)?;
    let built = rewriter.substitute(built)?;
    Ok(format!("TipKit.Tips.Rule({input}, {built})"))
}
