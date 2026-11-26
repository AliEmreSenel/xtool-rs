//! `SwiftUIMacros`: `@State` and the helper macros its expansion carries.
//!
//! Since the iOS 27 SDK, `@State` is a macro rather than a property wrapper:
//! a peer role that adds the `_name` storage and the `$name` binding, and an
//! accessor role that turns the property into one that reads and writes the
//! storage. A private state with an initial value keeps lazily built storage
//! and reaches it through four helper macros, which the expansion names and
//! the compiler then expands in turn.
//!
//! The expansions follow OpenAppleMacros' reimplementation
//! (<https://github.com/xtool-org/OpenAppleMacros>, MIT), which tracks Apple's
//! output for Xcode 27.

use base64::Engine;

use super::syntax::{self, Tokens, Var};
use super::{Expansion, Request};

pub fn expand(req: &Request) -> Expansion {
    match req.type_name.as_str() {
        "StateMacro" => match req.role.as_str() {
            "peer" => state_peers(req),
            "accessor" => state_accessors(req),
            _ => Expansion::unsupported(req),
        },
        "ProjectedValueMacro" => projected_value(req, "_"),
        "StateProjectedValueMacro" => projected_value(req, "__"),
        "StatePropertyWrapperStorageMacro" => wrapper_storage(req),
        "StateInitialStoredValueMacro" => initial_stored_value(req),
        _ => Expansion::unsupported(req),
    }
}

/// The one plain-named binding a state property has.
struct State {
    name: String,
    ty: Option<String>,
    /// The initial value the property spells: its initializer, or the
    /// attribute's `initialValue:` or `wrappedValue:` argument.
    explicit: Option<String>,
    optional: bool,
    private: bool,
    /// The first modifier, which the `$name` binding repeats.
    projected_modifier: String,
}

fn state(req: &Request) -> Option<State> {
    let tokens = Tokens::new(&req.decl);
    let var: Var = syntax::var(&tokens)?;
    let [binding] = var.bindings.as_slice() else {
        return None;
    };
    let name = binding.name.clone()?;
    let attribute = Tokens::new(&req.attribute);
    let argument = syntax::prefix(&attribute, 0)
        .attributes
        .first()
        .and_then(|a| a.args)
        .and_then(|range| {
            syntax::arguments(&attribute, range)
                .into_iter()
                .next()
                .filter(|(label, _)| {
                    matches!(
                        label.as_deref(),
                        Some("initialValue") | Some("wrappedValue")
                    )
                })
                .map(|(_, value)| value)
        });
    Some(State {
        name,
        ty: binding.ty.clone(),
        explicit: binding.value.clone().or(argument),
        optional: binding.optional,
        private: var.has_modifier("private"),
        projected_modifier: var
            .modifiers
            .first()
            .map(|m| format!("{m} "))
            .unwrap_or_default(),
    })
}

fn state_peers(req: &Request) -> Expansion {
    let Some(s) = state(req) else {
        return Expansion::of(Vec::new());
    };
    let name = &s.name;
    let value = s
        .explicit
        .clone()
        .or_else(|| s.optional.then(|| "nil".to_owned()));

    let Some(value) = value else {
        let Some(ty) = &s.ty else {
            return Expansion::of(Vec::new());
        };
        return Expansion::of(vec![
            format!("private var _{name}: SwiftUICore.State<{ty}>"),
            format!(
                "{}var ${name}: SwiftUICore.Binding<{ty}> {{\n    _{name}.projectedValue\n}}",
                s.projected_modifier
            ),
        ]);
    };

    let state_type = s.ty.as_ref().map(|t| format!("<{t}>")).unwrap_or_default();
    let state = format!("SwiftUICore.State{state_type}(initialValue: {value})");

    if !s.private {
        return Expansion::of(vec![
            format!("private var _{name} = {state}"),
            format!(
                "@SwiftUICore._PropertyWrapperProjectedValue\n{}var ${name} = {state}.projectedValue",
                s.projected_modifier
            ),
        ]);
    }

    // Private state keeps lazily built storage, and forwards its
    // initialization through the helper macros.
    let initial_stored = unique_name(&req.discriminator, "_initialStoredValue_");
    let (storage, initial_stored_value, getter) = match &s.ty {
        Some(ty) => {
            let storage = format!(
                "SwiftUICore.State._makeStorage(({{ let value: {ty} = {value}\nreturn value }}))"
            );
            let initial = format!(
                "SwiftUICore.State._makeStorage(initialValue: {{ let x: {ty} = {value}\nreturn x }}())"
            );
            let getter = if s.explicit.is_none() {
                initial.clone()
            } else {
                storage.clone()
            };
            (storage, initial, getter)
        }
        None => {
            let storage = format!("SwiftUICore.State._makeStorage({{ {value} }})");
            let initial = format!("SwiftUICore.State._makeStorage(initialValue: {value})");
            (storage.clone(), initial, storage)
        }
    };
    Expansion::of(vec![
        format!("private var __{name} = {storage}"),
        format!(
            "@SwiftUICore._StatePropertyWrapperStorage(initialValue: \"{}\")\nprivate var _{name}: SwiftUICore.State<_>! = SwiftUICore._stateNil(of: {{\n        {state}\n    }})",
            b64(&initial_stored)
        ),
        format!("@SwiftUICore._StateProjectedValue\nprivate var ${name} = {state}.projectedValue"),
        format!(
            "@SwiftUICore._StateInitialStoredValue(\"{}\")\nprivate static var {initial_stored} = ({initial_stored_value})",
            b64(&getter)
        ),
    ])
}

fn state_accessors(req: &Request) -> Expansion {
    let Some(s) = state(req) else {
        return Expansion::of(Vec::new());
    };
    let name = &s.name;
    let has_value = s.explicit.is_some() || s.optional;
    let lazy = s.private && has_value;
    let storage = if lazy {
        format!("__{name}")
    } else {
        format!("_{name}")
    };
    let mut accessors = Vec::new();
    if !s.private || s.explicit.is_none() {
        let make = if lazy { "._makeStorage" } else { "" };
        accessors.push(format!(
            "@storageRestrictions(initializes: {storage})\ninit(initialValue) {{\n    {storage} = SwiftUICore.State{make}(initialValue: initialValue)\n}}"
        ));
    }
    accessors.push(format!("get {{ {storage}.wrappedValue }}"));
    accessors.push(format!(
        "nonmutating set {{ {storage}.wrappedValue = newValue }}"
    ));
    Expansion::of(accessors)
}

/// The name of the property a helper macro is attached to.
fn property_name(req: &Request) -> Option<String> {
    syntax::var(&Tokens::new(&req.decl))?
        .bindings
        .first()?
        .name
        .clone()
}

/// `$name`'s getter: the projected value of the storage named by `prefix`
/// and the property's name.
fn projected_value(req: &Request, prefix: &str) -> Expansion {
    let Some(name) = property_name(req) else {
        return Expansion::of(Vec::new());
    };
    let Some(wrapped) = name.strip_prefix('$') else {
        return Expansion::of(Vec::new());
    };
    Expansion::of(vec![format!("get {{ {prefix}{wrapped}.projectedValue }}")])
}

/// The string the helper attribute carries, base64-decoded.
fn encoded_argument(req: &Request) -> Option<String> {
    let t = Tokens::new(&req.attribute);
    let range = syntax::prefix(&t, 0).attributes.first()?.args?;
    let (_, literal) = syntax::arguments(&t, range).into_iter().next()?;
    let encoded = syntax::plain_string(&literal)?;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .ok()?;
    String::from_utf8(bytes).ok()
}

fn wrapper_storage(req: &Request) -> Expansion {
    let (Some(name), Some(initial_stored)) = (property_name(req), encoded_argument(req)) else {
        return Expansion::of(Vec::new());
    };
    let storage = format!("__{}", name.strip_prefix('_').unwrap_or(&name));
    Expansion::of(vec![
        format!(
            "@storageRestrictions(initializes: {storage})\ninit(initialValue) {{\n    if initialValue == nil {{\n        {storage} = Self.{initial_stored}\n    }} else {{\n        {storage} = SwiftUICore.State._makeStorage(initialValue: initialValue.wrappedValue)\n    }}\n}}"
        ),
        format!("get {{ SwiftUICore.State(initialValue: {storage}.wrappedValue) }}"),
        format!(
            "set {{\n    if newValue != nil {{\n        {storage} = SwiftUICore.State._makeStorage(initialValue: newValue.wrappedValue)\n    }}\n}}"
        ),
    ])
}

fn initial_stored_value(req: &Request) -> Expansion {
    match encoded_argument(req) {
        Some(expression) => Expansion::of(vec![format!("get {{ {expression} }}")]),
        None => Expansion::of(Vec::new()),
    }
}

fn b64(text: &str) -> String {
    base64::engine::general_purpose::STANDARD.encode(text)
}

/// The unique name swift-syntax's plugin context makes for `name` in the
/// expansion `discriminator` names: the first one it hands out.
pub fn unique_name(discriminator: &str, name: &str) -> String {
    format!("{discriminator}{}{name}fMu_", name.len())
}
