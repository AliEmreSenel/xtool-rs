//! `SwiftUIMacros`: `@State` and `@Entry`, and the helper macros their
//! expansions carry; `@Animatable` is in `animatable`.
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
    if let Some(expansion) = super::animatable::expand(req) {
        return expansion;
    }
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
        "EntryMacro" => match req.role.as_str() {
            "peer" => entry_key(req),
            "accessor" => entry_accessors(req),
            _ => Expansion::unsupported(req),
        },
        "EntryDefaultValueMacro" => entry_default_getter(req),
        "SendableEntryDefaultMacro" => entry_default_declaration(req, "static let"),
        "UnsafeEntryDefaultMacro" => {
            entry_default_declaration(req, "nonisolated(unsafe) static var")
        }
        // The type checks Apple's expansion runs say nothing when they pass.
        "EntryTypeCheckMacro" | "EntryTypeCheckClassMacro" => Expansion::of(vec!["()".to_owned()]),
        _ => Expansion::unsupported(req),
    }
}

/// The key protocol an `@Entry` property's key conforms to, by the type the
/// enclosing extension extends; `None` outside the four that take one.
fn entry_key_type(req: &Request) -> Option<(&'static str, bool)> {
    let context = req.lexical.first()?;
    let tokens = Tokens::new(context);
    let decl = syntax::type_decl(&tokens)?;
    if decl.keyword != "extension" {
        return None;
    }
    let extended = decl.name.split_whitespace().collect::<String>();
    let leaf = extended.rsplit('.').next().unwrap_or(&extended);
    let qualified_by = |modules: &[&str]| {
        extended == leaf || modules.iter().any(|m| extended == format!("{m}.{leaf}"))
    };
    match leaf {
        "EnvironmentValues" if qualified_by(&["SwiftUI", "SwiftUICore"]) => {
            Some(("SwiftUICore.EnvironmentKey", false))
        }
        "Transaction" if qualified_by(&["SwiftUI", "SwiftUICore"]) => {
            Some(("SwiftUICore.TransactionKey", false))
        }
        "ContainerValues" if qualified_by(&["SwiftUI", "SwiftUICore"]) => {
            Some(("SwiftUICore.ContainerValueKey", false))
        }
        "FocusedValues" if qualified_by(&["SwiftUI"]) => Some(("SwiftUI.FocusedValueKey", true)),
        _ => None,
    }
}

/// `@Entry var name: T = value` in an extension of `EnvironmentValues` and
/// its kin: the key the values are stored under, whose default is the
/// property's initial value. A focused value has no default: its key names
/// the type the optional property wraps.
fn entry_key(req: &Request) -> Expansion {
    let Some((key_type, focused)) = entry_key_type(req) else {
        return Expansion::error(
            "'@Entry' macro can only attach to var declarations inside extensions of EnvironmentValues, ContainerValues, Transaction, or FocusedValues",
        );
    };
    let tokens = Tokens::new(&req.decl);
    let Some(var) = syntax::var(&tokens) else {
        return Expansion::of(Vec::new());
    };
    if var.keyword == "let" {
        return Expansion::error("'@Entry' can only be applied to a 'var' declaration");
    }
    let [binding] = var.bindings.as_slice() else {
        return Expansion::error(
            "'@Entry' can only be applied to a 'var' declaration with a simple name",
        );
    };
    let Some(name) = &binding.name else {
        return Expansion::error(
            "'@Entry' can only be applied to a 'var' declaration with a simple name",
        );
    };
    if focused {
        let wrapped = binding
            .ty
            .as_deref()
            .filter(|_| binding.optional)
            .and_then(|ty| ty.strip_suffix('?'));
        let Some(wrapped) = wrapped else {
            return Expansion::error("'@Entry' on 'FocusedValues' requires an optional type");
        };
        return Expansion::of(vec![format!(
            "private struct __Key_{name}: {key_type} {{\n    typealias Value = {}\n}}",
            wrapped.trim()
        )]);
    }
    let Some(value) = &binding.value else {
        return Expansion::error("Property missing a default value");
    };
    let annotation = binding
        .ty
        .as_ref()
        .map(|ty| format!(": {ty}"))
        .unwrap_or_default();
    Expansion::of(vec![format!(
        "private struct __Key_{name}: {key_type} {{\n    @SwiftUICore.__EntryDefaultValue\n    static var defaultValue{annotation} = {value}\n}}"
    )])
}

/// An `@Entry` property reads and writes its key's slot.
fn entry_accessors(req: &Request) -> Expansion {
    let tokens = Tokens::new(&req.decl);
    let Some(var) = syntax::var(&tokens) else {
        return Expansion::of(Vec::new());
    };
    if var.keyword == "let" {
        return Expansion::error("'@Entry' can only be applied to a 'var' declaration");
    }
    let Some(name) = var.bindings.first().and_then(|b| b.name.clone()) else {
        return Expansion::of(Vec::new());
    };
    Expansion::of(vec![
        format!("get {{ self[__Key_{name}.self] }}"),
        format!("set {{ self[__Key_{name}.self] = newValue }}"),
        format!("_modify {{ yield &self[__Key_{name}.self] }}"),
    ])
}

/// The key's default value, computed afresh on each read: a stored static
/// would be state shared across threads.
fn entry_default_getter(req: &Request) -> Expansion {
    let tokens = Tokens::new(&req.decl);
    match syntax::var(&tokens).and_then(|var| var.bindings.first().and_then(|b| b.value.clone())) {
        Some(value) => Expansion::of(vec![format!("get {{ {value} }}")]),
        None => Expansion::error("'@__EntryDefaultValue' requires an initialized variable"),
    }
}

/// `#_EntryDefaultValue(value, macroName:)`: the key's `defaultValue`,
/// declared the way `introducer` spells it.
fn entry_default_declaration(req: &Request, introducer: &str) -> Expansion {
    let tokens = Tokens::new(&req.decl);
    let Some(open) = (0..tokens.len()).find(|&i| tokens.is(i, "(")) else {
        return Expansion::error("'#_EntryDefaultValue' takes a value");
    };
    let close = tokens.closing(open);
    match syntax::arguments(&tokens, (open + 1, close))
        .into_iter()
        .next()
    {
        Some((None, value)) => Expansion::of(vec![format!("{introducer} defaultValue = {value}")]),
        _ => Expansion::error("'#_EntryDefaultValue' takes a value"),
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
    /// A type's own state, `static` (or `class`): its storage is the
    /// type's too, and a type property has no init accessor.
    type_property: bool,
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
        type_property: var.has_modifier("static") || var.has_modifier("class"),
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

    // A type's state - MeloNX's `@State static var delegate` - is stored
    // eagerly on the type, its binding a type property too, keeping the
    // property's access level.
    if s.type_property {
        let access = [
            "public",
            "package",
            "internal",
            "fileprivate",
            "private",
            "open",
        ]
        .into_iter()
        .find(|level| syntax::var(&Tokens::new(&req.decl)).is_some_and(|v| v.has_modifier(level)))
        .map(|level| format!("{level} "))
        .unwrap_or_default();
        return Expansion::of(vec![
            format!("private static var _{name} = {state}"),
            format!(
                "@SwiftUICore._PropertyWrapperProjectedValue\n{access}static var ${name} = {state}.projectedValue"
            ),
        ]);
    }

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
    // A type property reads and writes the type's storage; it has no
    // instance to initialize, and nothing to mutate.
    if s.type_property {
        return Expansion::of(vec![
            format!("get {{ _{name}.wrappedValue }}"),
            format!("set {{ _{name}.wrappedValue = newValue }}"),
        ]);
    }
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
