//! `SwiftDataMacros`: `@Model`, the property macros it hands its stored
//! properties, `@Query`, `@ModelActor`, and the markers `@Attribute`,
//! `@Relationship`, `@Transient`, `#Unique` and `#Index`.
//!
//! Apple's implementation ships with Xcode alone. These expansions are the
//! shape Xcode's own expansion of `@Model` shows, written against what the
//! SDK's `PersistentModel` requires: a model keeps its values in a
//! `BackingData`, reads and writes them through `getValue(forKey:)` and
//! `setValue(forKey:to:)`, reports each access to an observation registrar,
//! and describes its properties in `schemaMetadata` - `@Attribute` and
//! `@Relationship` become that metadata, and are markers otherwise.
//! `#Unique` and `#Index` contribute nothing: the store's uniqueness
//! constraints and indices are not built.

use super::syntax::{self, Tokens, Var};
use super::{Expansion, Request};

pub fn expand(req: &Request) -> Expansion {
    match (req.type_name.as_str(), req.role.as_str()) {
        ("PersistentModelMacro", "memberAttribute") => persisted_attribute(req),
        ("PersistentModelMacro", "member") => model_members(req),
        ("PersistentModelMacro", "extension") => model_conformance(req),
        ("PersistedPropertyMacro", "accessor") => persisted_accessors(req, false),
        ("TransformablePersistedPropertyMacro", "accessor") => persisted_accessors(req, true),
        ("PersistedPropertyMacro" | "TransformablePersistedPropertyMacro", "peer") => {
            persisted_storage(req)
        }
        ("QueryMacro", "accessor") => query_accessor(req),
        ("QueryMacro", "peer") => query_storage(req),
        ("PersistentModelActorMacro", "member") => actor_members(),
        ("PersistentModelActorMacro", "extension") => actor_conformance(req),
        (
            "AttributePropertyMacro"
            | "RelationshipPropertyMacro"
            | "TransientPropertyMacro"
            | "UniqueConstraintsMacro"
            | "IndexMacro",
            _,
        ) => Expansion::of(Vec::new()),
        _ => Expansion::unsupported(req),
    }
}

/// The last component of an attribute's name: `Attribute` for
/// `SwiftData.Attribute`.
fn leaf(name: &str) -> &str {
    name.rsplit('.').next().unwrap_or(name)
}

/// A property the model persists: a stored instance `var` with a plain
/// name, not marked `@Transient`.
fn persisted(var: &Var) -> Option<&syntax::Binding> {
    let [binding] = var.bindings.as_slice() else {
        return None;
    };
    let stored = !binding.accessors || binding.observed;
    let transient = var.attributes.iter().any(|a| leaf(&a.name) == "Transient");
    (var.keyword == "var"
        && stored
        && !transient
        && binding.name.is_some()
        && !var.has_modifier("static")
        && !var.has_modifier("class")
        && !var.has_modifier("lazy"))
    .then_some(binding)
}

/// Whether the property's `@Attribute` asks for a transformer: its value is
/// stored through `getTransformableValue` and `setTransformableValue`.
fn transformable(tokens: &Tokens, var: &Var) -> bool {
    var.attributes.iter().any(|a| {
        leaf(&a.name) == "Attribute"
            && a.args
                .is_some_and(|(from, to)| tokens.span(from, to).contains(".transformable"))
    })
}

/// `@Model`'s member-attribute role: each persisted property takes the
/// property macro that stores it in the backing data.
fn persisted_attribute(req: &Request) -> Expansion {
    let tokens = Tokens::new(&req.decl);
    let Some(var) = syntax::var(&tokens) else {
        return Expansion::of(Vec::new());
    };
    if persisted(&var).is_none()
        || var
            .attributes
            .iter()
            .any(|a| leaf(&a.name).ends_with("PersistedProperty"))
    {
        return Expansion::of(Vec::new());
    }
    let attribute = if transformable(&tokens, &var) {
        "@_TransformablePersistedProperty"
    } else {
        "@_PersistedProperty"
    };
    Expansion::of(vec![attribute.to_owned()])
}

/// One persisted property, as `schemaMetadata` describes it.
struct Property {
    name: String,
    default: Option<String>,
    metadata: Option<String>,
}

/// The persisted properties of the model `req` is attached to, and its name.
fn model(req: &Request) -> Option<(String, Vec<Property>)> {
    let tokens = Tokens::new(&req.decl);
    let decl = syntax::type_decl(&tokens)?;
    let mut properties = Vec::new();
    for (start, end) in syntax::members(&tokens, decl.body) {
        let member = Tokens::new(tokens.span(start, end));
        let Some(var) = syntax::var(&member) else {
            continue;
        };
        let Some(binding) = persisted(&var) else {
            continue;
        };
        // `@Attribute(...)` and `@Relationship(...)` are the schema's own
        // initializers, argument for argument.
        let metadata = var.attributes.iter().find_map(|a| {
            let kind = match leaf(&a.name) {
                "Attribute" => "Attribute",
                "Relationship" => "Relationship",
                _ => return None,
            };
            let arguments = a.args.map(|(from, to)| member.span(from, to)).unwrap_or("");
            Some(format!("SwiftData.Schema.{kind}({arguments})"))
        });
        properties.push(Property {
            name: binding.name.clone()?,
            default: binding.value.clone(),
            metadata,
        });
    }
    let name = decl
        .name
        .split('<')
        .next()
        .unwrap_or(&decl.name)
        .trim()
        .to_owned();
    Some((name, properties))
}

fn model_members(req: &Request) -> Expansion {
    let Some((model, properties)) = model(req) else {
        return Expansion::error("'@Model' can only be applied to a class");
    };
    let metadata: Vec<String> = properties
        .iter()
        .map(|p| {
            format!(
                "SwiftData.Schema.PropertyMetadata(name: \"{name}\", keypath: \\{model}.{name}, defaultValue: {default}, metadata: {metadata})",
                name = p.name,
                default = p.default.as_deref().unwrap_or("nil"),
                metadata = p.metadata.as_deref().unwrap_or("nil"),
            )
        })
        .collect();
    let initialized: Vec<String> = properties
        .iter()
        .map(|p| format!("    _{} = _SwiftDataNoType()", p.name))
        .collect();
    Expansion::of(vec![
        format!(
            "@Transient\nprivate var _$backingData: any SwiftData.BackingData<{model}> = {model}.createBackingData()"
        ),
        format!(
            "public var persistentBackingData: any SwiftData.BackingData<{model}> {{\n    get {{\n        _$backingData\n    }}\n    set {{\n        _$backingData = newValue\n    }}\n}}"
        ),
        format!(
            "static var schemaMetadata: [SwiftData.Schema.PropertyMetadata] {{\n    return [\n        {}\n    ]\n}}",
            metadata.join(",\n        ")
        ),
        format!(
            "required init(backingData: any SwiftData.BackingData<{model}>) {{\n{}\n    self.persistentBackingData = backingData\n}}",
            initialized
                .iter()
                .map(|line| format!("{line}\n"))
                .collect::<String>()
                .trim_end_matches('\n')
        ),
        "@Transient\nprivate let _$observationRegistrar = Observation.ObservationRegistrar()"
            .to_owned(),
        format!(
            "internal nonisolated func access<_M>(\n    keyPath: KeyPath<{model}, _M>\n) {{\n    _$observationRegistrar.access(self, keyPath: keyPath)\n}}"
        ),
        format!(
            "internal nonisolated func withMutation<_M, _MR>(\n    keyPath: KeyPath<{model}, _M>,\n    _ mutation: () throws -> _MR\n) rethrows -> _MR {{\n    try _$observationRegistrar.withMutation(of: self, keyPath: keyPath, mutation)\n}}"
        ),
        "struct _SwiftDataNoType {\n}".to_owned(),
    ])
}

/// The protocols of an extension role's list that `wanted` names, as the
/// compiler's placeholder declaration lists them.
fn listed(req: &Request, wanted: &[&str]) -> Vec<String> {
    let list = req.conformances.as_deref().unwrap_or("");
    let t = Tokens::new(list);
    syntax::type_decl(&t)
        .map(|placeholder| placeholder.inherited)
        .unwrap_or_default()
        .into_iter()
        .filter(|name| wanted.contains(&leaf(name)))
        .collect()
}

/// A model conforms to `PersistentModel` and `Observable`. The list also
/// names `Sendable`, which a class of mutable stored properties cannot
/// promise; the model's values live in its backing data either way.
fn model_conformance(req: &Request) -> Expansion {
    let protocols = listed(req, &["PersistentModel", "Observable"]);
    if protocols.is_empty() {
        return Expansion::of(Vec::new());
    }
    let ty = req.extended_type.as_deref().unwrap_or("").trim();
    Expansion::of(vec![format!(
        "extension {ty}: {} {{\n}}",
        protocols.join(", ")
    )])
}

/// The property a property macro is attached to: its name.
fn property_name(req: &Request) -> Option<String> {
    syntax::var(&Tokens::new(&req.decl))?
        .bindings
        .first()?
        .name
        .clone()
}

/// A persisted property reads and writes the model's backing data, and
/// reports each access and change to the observation registrar.
fn persisted_accessors(req: &Request, transformable: bool) -> Expansion {
    let Some(name) = property_name(req) else {
        return Expansion::of(Vec::new());
    };
    let (get, set) = if transformable {
        ("getTransformableValue", "setTransformableValue")
    } else {
        ("getValue", "setValue")
    };
    Expansion::of(vec![
        format!(
            "@storageRestrictions(accesses: _$backingData, initializes: _{name})\ninit(initialValue) {{\n    _$backingData.{set}(forKey: \\.{name}, to: initialValue)\n    _{name} = _SwiftDataNoType()\n}}"
        ),
        format!(
            "get {{\n    _$observationRegistrar.access(self, keyPath: \\.{name})\n    return self.{get}(forKey: \\.{name})\n}}"
        ),
        format!(
            "set {{\n    _$observationRegistrar.withMutation(of: self, keyPath: \\.{name}) {{\n        self.{set}(forKey: \\.{name}, to: newValue)\n    }}\n}}"
        ),
    ])
}

/// The placeholder the init accessor initializes: the property's value
/// itself lives in the backing data.
fn persisted_storage(req: &Request) -> Expansion {
    match property_name(req) {
        Some(name) => Expansion::of(vec![format!(
            "@Transient\nprivate var _{name}: _SwiftDataNoType"
        )]),
        None => Expansion::of(Vec::new()),
    }
}

/// `@Query var items: [Item]` reads the query's results.
fn query_accessor(req: &Request) -> Expansion {
    match property_name(req) {
        Some(name) => Expansion::of(vec![format!("get {{\n    _{name}.wrappedValue\n}}")]),
        None => Expansion::of(Vec::new()),
    }
}

/// The query itself, built from the attribute's arguments: `Query`'s
/// initializers take the macro's arguments one for one.
fn query_storage(req: &Request) -> Expansion {
    let tokens = Tokens::new(&req.decl);
    let Some(var) = syntax::var(&tokens) else {
        return Expansion::of(Vec::new());
    };
    let Some(binding) = var.bindings.first() else {
        return Expansion::of(Vec::new());
    };
    let (Some(name), Some(ty)) = (&binding.name, &binding.ty) else {
        return Expansion::error("'@Query' requires a property with an explicit type");
    };
    let attribute = Tokens::new(&req.attribute);
    let arguments = syntax::prefix(&attribute, 0)
        .attributes
        .first()
        .and_then(|a| a.args)
        .map(|(from, to)| attribute.span(from, to))
        .unwrap_or("");
    Expansion::of(vec![format!(
        "private let _{name}: SwiftData.Query<{ty}.Element, {ty}> = SwiftData.Query({arguments})"
    )])
}

/// `@ModelActor`: the executor and container a model actor runs on, and
/// the initializer that makes them from a container.
fn actor_members() -> Expansion {
    Expansion::of(vec![
        "nonisolated let modelExecutor: any SwiftData.ModelExecutor".to_owned(),
        "nonisolated let modelContainer: SwiftData.ModelContainer".to_owned(),
        "init(modelContainer: SwiftData.ModelContainer) {\n    let modelContext = SwiftData.ModelContext(modelContainer)\n    self.modelExecutor = SwiftData.DefaultSerialModelExecutor(modelContext: modelContext)\n    self.modelContainer = modelContainer\n}".to_owned(),
    ])
}

fn actor_conformance(req: &Request) -> Expansion {
    let protocols = listed(req, &["ModelActor"]);
    if protocols.is_empty() {
        return Expansion::of(Vec::new());
    }
    let ty = req.extended_type.as_deref().unwrap_or("").trim();
    Expansion::of(vec![format!(
        "extension {ty}: {} {{\n}}",
        protocols.join(", ")
    )])
}
