use serde_json::{json, Value};

use super::serve;

/// Run the server over `messages`, the way the compiler sends them, and
/// read back its replies.
fn exchange(messages: &[Value]) -> Vec<Value> {
    let mut input = Vec::new();
    for message in messages {
        let bytes = serde_json::to_vec(message).unwrap();
        input.extend_from_slice(&(bytes.len() as u64).to_le_bytes());
        input.extend_from_slice(&bytes);
    }
    let mut output = Vec::new();
    serve(&input[..], &mut output).unwrap();
    let mut replies = Vec::new();
    let mut rest = &output[..];
    while !rest.is_empty() {
        let len = u64::from_le_bytes(rest[..8].try_into().unwrap()) as usize;
        replies.push(serde_json::from_slice(&rest[8..8 + len]).unwrap());
        rest = &rest[8 + len..];
    }
    replies
}

fn location() -> Value {
    json!({"fileID": "v/v.swift", "fileName": "v.swift", "offset": 31, "line": 2, "column": 17})
}

/// The compiler's request to expand an attached macro.
fn attached(module: &str, ty: &str, role: &str, attribute: &str, decl: &str) -> Value {
    json!({"expandAttachedMacro": {
        "macro": {"moduleName": module, "typeName": ty, "name": "x"},
        "macroRole": role,
        "discriminator": "$s1v1VV5count5StatefMp_",
        "attributeSyntax": {"kind": "attribute", "source": attribute, "location": location()},
        "declSyntax": {"kind": "declaration", "source": decl, "location": location()},
        "lexicalContext": [],
    }})
}

fn expanded(reply: &Value) -> &str {
    let result = &reply["expandMacroResult"];
    assert_eq!(result["diagnostics"], json!([]), "{reply}");
    result["expandedSource"].as_str().unwrap()
}

fn expand(module: &str, ty: &str, role: &str, attribute: &str, decl: &str) -> String {
    let reply = exchange(&[attached(module, ty, role, attribute, decl)]);
    expanded(&reply[0]).to_owned()
}

fn state(role: &str, decl: &str) -> String {
    expand("SwiftUIMacros", "StateMacro", role, "\n  @State ", decl)
}

#[test]
fn answers_the_handshake_and_loads_its_own_modules() {
    let replies = exchange(&[
        json!({"getCapability": {"capability": {"protocolVersion": 8}}}),
        json!({"loadPluginLibrary": {"libraryPath": "/p/libSwiftUIMacros.so", "moduleName": "SwiftUIMacros"}}),
        json!({"loadPluginLibrary": {"libraryPath": "/p/libFoo.so", "moduleName": "Foo"}}),
    ]);
    assert_eq!(
        replies[0],
        json!({"getCapabilityResult": {"capability": {"protocolVersion": 8, "features": ["load-plugin-library"]}}})
    );
    assert_eq!(replies[1]["loadPluginLibraryResult"]["loaded"], true);
    assert_eq!(replies[2]["loadPluginLibraryResult"]["loaded"], false);
    assert!(
        replies[2]["loadPluginLibraryResult"]["diagnostics"][0]["message"]
            .as_str()
            .unwrap()
            .contains("'Foo'")
    );
}

#[test]
fn a_state_with_a_value_keeps_eager_storage() {
    let decl = "\n  @State var count = 0";
    assert_eq!(
        state("peer", decl),
        "private var _count = SwiftUICore.State(initialValue: 0)\n\n\
         @SwiftUICore._PropertyWrapperProjectedValue\n\
         var $count = SwiftUICore.State(initialValue: 0).projectedValue"
    );
    // A property with no accessor block gets one.
    assert_eq!(
        state("accessor", decl),
        "{\n    @storageRestrictions(initializes: _count)\n    init(initialValue) {\n        _count = SwiftUICore.State(initialValue: initialValue)\n    }\n    get { _count.wrappedValue }\n    nonmutating set { _count.wrappedValue = newValue }\n}"
    );
}

#[test]
fn a_type_state_is_stored_on_the_type() {
    // MeloNX's `@State static var delegate: MusicPlayerDelegate = .init()`.
    let decl = "\n  @State static var delegate: Player = .init()";
    assert_eq!(
        state("peer", decl),
        "private static var _delegate = SwiftUICore.State<Player>(initialValue: .init())\n\n\
         @SwiftUICore._PropertyWrapperProjectedValue\n\
         static var $delegate = SwiftUICore.State<Player>(initialValue: .init()).projectedValue"
    );
    assert_eq!(
        state("accessor", decl),
        "{\n    get { _delegate.wrappedValue }\n    set { _delegate.wrappedValue = newValue }\n}"
    );
    // A private one keeps its access, and is stored eagerly all the same.
    let peers = state("peer", "\n  @State private static var tick = 0");
    assert!(
        peers.starts_with("private static var _tick = SwiftUICore.State(initialValue: 0)"),
        "{peers}"
    );
    assert!(peers.contains("private static var $tick"), "{peers}");
}

#[test]
fn a_state_without_a_value_is_initialized_by_its_owner() {
    let decl = "@State var station: RadioStation";
    assert_eq!(
        state("peer", decl),
        "private var _station: SwiftUICore.State<RadioStation>\n\n\
         var $station: SwiftUICore.Binding<RadioStation> {\n    _station.projectedValue\n}"
    );
    assert!(state("accessor", decl).contains("init(initialValue)"));
}

#[test]
fn a_private_state_builds_its_storage_lazily_through_the_helpers() {
    let decl = "\n  /// doc\n  @State private var count: Int = 0";
    let peers = state("peer", decl);
    let decls: Vec<&str> = peers.split("\n\n").collect();
    assert_eq!(decls.len(), 4, "{peers}");
    assert_eq!(
        decls[0],
        "private var __count = SwiftUICore.State._makeStorage(({ let value: Int = 0\nreturn value }))"
    );
    assert!(decls[2].starts_with("@SwiftUICore._StateProjectedValue\nprivate var $count = "));

    // The storage helper names the static that holds the initial value:
    // the unique name of this expansion, base64 in a string literal.
    let unique = "$s1v1VV5count5StatefMp_20_initialStoredValue_fMu_";
    let attribute = decls[1].lines().next().unwrap();
    assert_eq!(
        attribute,
        "@SwiftUICore._StatePropertyWrapperStorage(initialValue: \"JHMxdjFWVjVjb3VudDVTdGF0ZWZNcF8yMF9pbml0aWFsU3RvcmVkVmFsdWVfZk11Xw==\")"
    );
    assert!(decls[3].contains(&format!("private static var {unique} = (")));

    // The helpers expand in turn, from what the expansion wrote.
    let storage_decl = decls[1];
    let storage = expand(
        "SwiftUIMacros",
        "StatePropertyWrapperStorageMacro",
        "accessor",
        attribute,
        storage_decl,
    );
    assert!(
        storage.contains(&format!("__count = Self.{unique}")),
        "{storage}"
    );
    assert!(storage.contains("get { SwiftUICore.State(initialValue: __count.wrappedValue) }"));

    let initial = decls[3].lines().next().unwrap();
    let getter = expand(
        "SwiftUIMacros",
        "StateInitialStoredValueMacro",
        "accessor",
        initial,
        decls[3],
    );
    assert_eq!(
        getter,
        "{\n    get { SwiftUICore.State._makeStorage(({ let value: Int = 0\n    return value })) }\n}"
    );

    let projected = expand(
        "SwiftUIMacros",
        "StateProjectedValueMacro",
        "accessor",
        "@SwiftUICore._StateProjectedValue",
        decls[2],
    );
    assert_eq!(projected, "{\n    get { __count.projectedValue }\n}");

    // Its accessors read the lazy storage, and take no initial value: the
    // property's own initializer is the one it has.
    let accessors = state("accessor", decl);
    assert!(!accessors.contains("init(initialValue)"));
    assert!(accessors.contains("get { __count.wrappedValue }"));
}

#[test]
fn a_private_optional_state_starts_out_nil() {
    let peers = state("peer", "@State private var remote: String?");
    assert!(
        peers.contains("SwiftUICore.State<String?>(initialValue: nil)"),
        "{peers}"
    );
    // With no value spelled, the property can still be initialized.
    let accessors = state("accessor", "@State private var remote: String?");
    assert!(
        accessors.contains("__remote = SwiftUICore.State._makeStorage(initialValue: initialValue)")
    );
}

#[test]
fn previews_contribute_nothing() {
    let reply = exchange(&[json!({"expandFreestandingMacro": {
        "macro": {"moduleName": "PreviewsMacros", "typeName": "SwiftUIView", "name": "Preview"},
        "macroRole": "declaration",
        "discriminator": "$s1",
        "syntax": {"kind": "declaration", "source": "#Preview { Text(\"x\") }", "location": location()},
    }})]);
    assert_eq!(expanded(&reply[0]), "");
    assert_eq!(
        expand(
            "PreviewsMacros",
            "Previewable",
            "peer",
            "@Previewable",
            "@Previewable @State var x = 0"
        ),
        ""
    );
}

#[test]
fn an_unimplemented_macro_is_an_error_at_its_attribute() {
    let reply = exchange(&[attached(
        "SwiftUIMacros",
        "NoSuchMacro",
        "peer",
        "@NoSuch",
        "@NoSuch var x = 0",
    )]);
    let diagnostic = &reply[0]["expandMacroResult"]["diagnostics"][0];
    assert_eq!(
        diagnostic["position"],
        json!({"fileName": "v.swift", "offset": 31})
    );
    assert!(diagnostic["message"]
        .as_str()
        .unwrap()
        .contains("SwiftUIMacros.NoSuchMacro"));
}

#[test]
fn a_schema_intent_makes_its_plain_properties_parameters() {
    let member = |decl: &str| {
        expand(
            "AppIntentsMacros",
            "AppIntentMacro",
            "memberAttribute",
            "@AppIntent(schema: .audio.playAudio)",
            decl,
        )
    };
    assert_eq!(member("\n    var audioEntity: AudioItem"), "@Parameter");
    assert_eq!(
        member("var location: QueueInsertionLocation?"),
        "@Parameter"
    );
    // Declared parameters, defaults, constants, computed and static
    // properties and methods are the intent's own business.
    for decl in [
        "@Parameter(title: \"x\") var x: Int",
        "var x: Int = 1",
        "let x: Int",
        "var x: Int { 1 }",
        "static var title: LocalizedStringResource = \"x\"",
        "func perform() async throws -> some IntentResult { .result() }",
    ] {
        assert_eq!(member(decl), "", "{decl}");
    }
}

#[test]
fn a_schema_entity_makes_its_plain_properties_entity_properties() {
    let member = |decl: &str| {
        expand(
            "AppIntentsMacros",
            "AppEntityMacro",
            "memberAttribute",
            "@AppEntity(schema: .audio.song)",
            decl,
        )
    };
    assert_eq!(member("var artists: [ArtistEntity]"), "@Property");
    assert_eq!(member("var album: AlbumEntity?"), "@Property");
    for decl in [
        "var id: Int",
        "let id: Int",
        "@Property(indexingKey: \\.title) var title: String",
        "static let defaultQuery = SongEntityQuery()",
        "var displayRepresentation: DisplayRepresentation { DisplayRepresentation(title: \"x\") }",
    ] {
        assert_eq!(member(decl), "", "{decl}");
    }
}

/// The compiler's request to expand an extension macro.
fn extension(ty: &str, decl: &str, extended: &str, conformances: &str) -> String {
    let mut message = attached("AppIntentsMacros", ty, "extension", "@X", decl);
    message["expandAttachedMacro"]["extendedTypeSyntax"] =
        json!({"kind": "type", "source": extended, "location": location()});
    message["expandAttachedMacro"]["conformanceListSyntax"] =
        json!({"kind": "type", "source": conformances, "location": location()});
    expanded(&exchange(&[message])[0]).to_owned()
}

#[test]
fn schema_macros_conform_to_their_protocols() {
    assert_eq!(
        extension(
            "AppIntentMacro",
            "struct PlayAudioIntent {}",
            "PlayAudioIntent",
            "struct Placeholder: AppIntents.AppIntent, AppIntents.AssistantSchemaIntent, AppIntents.OpenIntent, AppIntents.AudioPlaybackIntent {}"
        ),
        "extension PlayAudioIntent: AppIntents.AppIntent, AppIntents.AssistantSchemaIntent {\n}"
    );
    // A protocol the type already conforms to stays out of the list.
    assert_eq!(
        extension(
            "AppEntityMacro",
            "struct SongEntity: IndexedEntity {}",
            "SongEntity",
            "struct Placeholder: AssistantSchemaEntity, FileEntity {}"
        ),
        "extension SongEntity: AssistantSchemaEntity {\n}"
    );
    assert_eq!(
        extension(
            "AppEnumMacro",
            "enum A: String { case a }",
            "A",
            "struct Placeholder: AppIntents.AppEnum, AppIntents.AssistantSchemaEnum {}"
        ),
        "extension A: AppIntents.AppEnum, AppIntents.AssistantSchemaEnum {\n}"
    );
}

#[test]
fn a_union_value_names_its_cases_and_values() {
    let union = extension(
        "_UnionValueMacro",
        "@available(iOS 27, *)\n@UnionValue\nenum PlaylistOwner {\n    case person(IntentPerson)\n    case name(_ value: String)\n}",
        "PlaylistOwner",
        "struct Placeholder: AppIntents._IntentValueRepresentable, AppIntents.AppUnionValue {}",
    );
    assert!(union.starts_with(
        "extension PlaylistOwner: AppIntents._IntentValueRepresentable, AppIntents.AppUnionValue {"
    ));
    assert!(union.contains("enum Cases: Swift.String, AppIntents.AppUnionValueCasesProviding {"));
    assert!(union.contains(
        "typealias UnionValue = PlaylistOwner\n        case person\n        case name\n"
    ));
    assert!(
        union.contains("[IntentPerson.self, String.self]"),
        "{union}"
    );
    assert!(union.contains("case .name(let value):\n            return value"));
}

fn model_member(decl: &str) -> String {
    expand(
        "SwiftDataMacros",
        "PersistentModelMacro",
        "memberAttribute",
        "@Model",
        decl,
    )
}

#[test]
fn a_models_stored_properties_live_in_its_backing_data() {
    assert_eq!(
        model_member("\n    var title: String"),
        "@_PersistedProperty"
    );
    assert_eq!(
        model_member("@Relationship(deleteRule: .cascade) var notes: [Note] = []"),
        "@_PersistedProperty"
    );
    assert_eq!(
        model_member("@Attribute(.transformable(by: ColorTransformer.self)) var color: UIColor?"),
        "@_TransformablePersistedProperty"
    );
    // Transient, computed, static and lazy properties, constants and
    // methods are the class's own.
    for decl in [
        "@Transient var scratch: Int = 0",
        "var summary: String { title }",
        "static var count = 0",
        "lazy var cache = [String]()",
        "let id: UUID",
        "init(title: String) { self.title = title }",
    ] {
        assert_eq!(model_member(decl), "", "{decl}");
    }
}

#[test]
fn a_model_describes_its_properties_to_the_schema() {
    let members = expand(
        "SwiftDataMacros",
        "PersistentModelMacro",
        "member",
        "@Model",
        "@Model\nfinal class Note {\n    @Attribute(.unique) var id: UUID = UUID()\n    var title: String\n    @Relationship(inverse: \\Folder.notes) var folder: Folder?\n    @Transient var scratch = 0\n    var summary: String { title }\n    init(title: String) { self.title = title }\n}",
    );
    for line in [
        "SwiftData.Schema.PropertyMetadata(name: \"id\", keypath: \\Note.id, defaultValue: UUID(), metadata: SwiftData.Schema.Attribute(.unique))",
        "SwiftData.Schema.PropertyMetadata(name: \"title\", keypath: \\Note.title, defaultValue: nil, metadata: nil)",
        "SwiftData.Schema.PropertyMetadata(name: \"folder\", keypath: \\Note.folder, defaultValue: nil, metadata: SwiftData.Schema.Relationship(inverse: \\Folder.notes))",
        "required init(backingData: any SwiftData.BackingData<Note>) {",
        "private var _$backingData: any SwiftData.BackingData<Note> = Note.createBackingData()",
    ] {
        assert!(members.contains(line), "{line}\n{members}");
    }
    assert!(!members.contains("\"scratch\""), "{members}");
    assert!(!members.contains("\"summary\""), "{members}");
}

#[test]
fn a_query_property_reads_its_query() {
    let decl = "@Query(sort: \\Note.created, order: .reverse) private var notes: [Note]";
    let attribute = "@Query(sort: \\Note.created, order: .reverse) ";
    assert_eq!(
        expand("SwiftDataMacros", "QueryMacro", "peer", attribute, decl),
        "private let _notes: SwiftData.Query<[Note].Element, [Note]> = SwiftData.Query(sort: \\Note.created, order: .reverse)"
    );
    assert_eq!(
        expand("SwiftDataMacros", "QueryMacro", "accessor", attribute, decl),
        "{\n    get {\n        _notes.wrappedValue\n    }\n}"
    );
}

#[test]
fn a_model_actor_runs_on_its_containers_executor() {
    let mut message = attached(
        "SwiftDataMacros",
        "PersistentModelActorMacro",
        "extension",
        "@ModelActor",
        "@ModelActor\nactor Importer {}",
    );
    message["expandAttachedMacro"]["extendedTypeSyntax"] =
        json!({"kind": "type", "source": "Importer", "location": location()});
    message["expandAttachedMacro"]["conformanceListSyntax"] = json!({
        "kind": "type",
        "source": "struct Placeholder: SwiftData.ModelActor {}",
        "location": location(),
    });
    assert_eq!(
        expanded(&exchange(&[message])[0]),
        "extension Importer: SwiftData.ModelActor {\n}"
    );
    let members = expand(
        "SwiftDataMacros",
        "PersistentModelActorMacro",
        "member",
        "@ModelActor",
        "@ModelActor\nactor Importer {}",
    );
    assert!(members.contains("nonisolated let modelExecutor: any SwiftData.ModelExecutor"));
    assert!(members.contains("init(modelContainer: SwiftData.ModelContainer) {"));
}

#[test]
fn assistant_schema_macros_wrap_and_conform_like_their_successors() {
    assert_eq!(
        expand(
            "AppIntentsMacros",
            "AssistantIntentMacros",
            "memberAttribute",
            "@AssistantIntent(schema: .reader.rotateDocuments)",
            "var target: [DocEntity]",
        ),
        "@Parameter"
    );
    assert_eq!(
        expand(
            "AppIntentsMacros",
            "AssistantEntityMacros",
            "memberAttribute",
            "@AssistantEntity(schema: .reader.document)",
            "let id: String",
        ),
        ""
    );
    assert_eq!(
        extension(
            "AssistantIntentMacros",
            "struct RotateIntent {}",
            "RotateIntent",
            "struct Placeholder: AppIntents.AssistantSchemaIntent, AppIntents.ShowInAppSearchResultsIntent {}"
        ),
        "extension RotateIntent: AppIntents.AssistantSchemaIntent {\n}"
    );
}

/// An entity property attached to a computed property of `Landmark`.
fn entity_property(role: &str, attribute: &str, decl: &str) -> Value {
    let mut message = attached(
        "AppIntentsMacros",
        "EntityPropertyMacro",
        role,
        attribute,
        decl,
    );
    message["expandAttachedMacro"]["lexicalContext"] = json!([
        {"kind": "declaration", "source": "\nstruct Landmark: AppEntity {}", "location": location()}
    ]);
    exchange(&[message]).remove(0)
}

#[test]
fn a_computed_entity_property_stands_beside_its_property() {
    assert_eq!(
        expanded(&entity_property(
            "peer",
            "@ComputedProperty ",
            "@ComputedProperty\n    var name: String { stored.uppercased() }",
        )),
        "private let _name = AppIntents.EntityProperty<String>(identifier: \"name\", getter: \\Landmark.name)\n\nvar $name: AppIntents.EntityProperty<String> {\n    _name\n}"
    );
    assert!(expanded(&entity_property(
        "peer",
        "@ComputedProperty(title: \"Editable\") ",
        "@ComputedProperty(title: \"Editable\") public var editable: String { get { s } set { s = newValue } }",
    ))
    .contains("(identifier: \"editable\", title: \"Editable\", getSetter: \\Landmark.editable)"));
    let deferred = expanded(&entity_property(
        "peer",
        "@DeferredProperty ",
        "@DeferredProperty var crowd: Int { get async throws { 3 } }",
    ))
    .to_owned();
    assert!(
        deferred.contains(
            "asyncGetter: { (entity: Landmark) async throws -> Int in try await entity.crowd }"
        ),
        "{deferred}"
    );
    // The property keeps its own accessors; a stored one is no computed
    // property.
    assert_eq!(
        expanded(&entity_property(
            "accessor",
            "@ComputedProperty ",
            "@ComputedProperty var name: String { stored }",
        )),
        ""
    );
    assert!(entity_property(
        "peer",
        "@ComputedProperty ",
        "@ComputedProperty var name: String"
    )["expandMacroResult"]["diagnostics"][0]["message"]
        .as_str()
        .is_some());
}

#[test]
fn a_tip_parameter_keeps_its_value_in_tipkits_store() {
    let decl = "@Parameter(.transient)\n    static var count: Int = 0";
    let attribute = "@Parameter(.transient)\n    ";
    assert_eq!(
        expand("TipKitMacros", "ParameterMacro", "peer", attribute, decl),
        "static let $count: TipKit.Tips.Parameter<Int> = TipKit.Tips.Parameter(Self.self, \"count\", 0, .transient)"
    );
    assert_eq!(
        expand("TipKitMacros", "ParameterMacro", "accessor", attribute, decl),
        "{\n    get {\n        $count.wrappedValue\n    }\n    set {\n        var parameter = $count\n        parameter.wrappedValue = newValue\n    }\n}"
    );
}

/// The compiler's request to expand a freestanding expression macro.
fn freestanding(module: &str, ty: &str, source: &str) -> Value {
    json!({"expandFreestandingMacro": {
        "macro": {"moduleName": module, "typeName": ty, "name": "x"},
        "macroRole": "expression",
        "discriminator": "$s1v3fooyyF4RulefMf_",
        "syntax": {"kind": "expression", "source": source, "location": location()},
        "lexicalContext": [],
    }})
}

/// Whether the toolchain's Foundation macros are here to build predicates:
/// a machine without a Swift toolchain skips the tests that need them.
fn foundation_macros() -> bool {
    let found = xkit_toolchain_has_foundation_macros();
    if !found {
        eprintln!("skipping: no Swift toolchain with Foundation macros");
    }
    found
}

fn xkit_toolchain_has_foundation_macros() -> bool {
    crate::toolchain::swift_binary()
        .and_then(|swift| crate::toolchain::driver(&swift, "swiftc"))
        .ok()
        .and_then(|swiftc| swiftc.parent()?.parent().map(|p| p.to_path_buf()))
        .is_some_and(|prefix| {
            prefix
                .join("lib/swift/host/plugins/libFoundationMacros.so")
                .is_file()
        })
}

#[test]
fn foundations_macros_name_the_sdks_module() {
    if !foundation_macros() {
        return;
    }
    let reply = exchange(&[freestanding(
        "FoundationMacros",
        "PredicateMacro",
        "#Predicate<Item> { $0.name.localizedStandardContains(text) && $0.count > 3 }",
    )]);
    let source = expanded(&reply[0]);
    assert!(!source.contains("FoundationEssentials"), "{source}");
    assert!(
        source.starts_with("Foundation.Predicate<Item>("),
        "{source}"
    );
    assert!(
        source.contains("PredicateExpressions.build_localizedStandardContains(PredicateExpressions.Foundation::build_KeyPath("),
        "{source}"
    );
    assert!(!source.contains("__xtoolPredicate"), "{source}");
}

#[test]
fn a_tip_rule_is_the_predicate_its_body_builds() {
    if !foundation_macros() {
        return;
    }
    let reply = exchange(&[freestanding(
        "TipKitMacros",
        "RuleMacro",
        "#Rule(Self.didView) { $0.donations.donatedWithin(.week).count >= 3 }",
    )]);
    let source = expanded(&reply[0]);
    assert!(
        source.starts_with("TipKit.Tips.Rule(Self.didView, {"),
        "{source}"
    );
    assert!(
        source.contains("PredicateExpressions.build_donatedWithin(PredicateExpressions.Foundation::build_KeyPath(root: PredicateExpressions.Foundation::build_Arg($0), keyPath: \\.donations), .week)")
            || source.contains("build_donatedWithin("),
        "{source}"
    );
    assert!(!source.contains("__xtoolPredicate"), "{source}");
    // Two inputs are two rules.
    let reply = exchange(&[freestanding(
        "TipKitMacros",
        "RuleMacro",
        "#Rule(Self.$a, Self.$b) { $0 && $1 }",
    )]);
    assert!(reply[0]["expandMacroResult"]["diagnostics"][0]["message"]
        .as_str()
        .unwrap()
        .contains("one parameter or event"));
}

#[test]
fn the_server_script_names_the_toolchain() {
    assert_eq!(
        super::server_script(
            std::path::Path::new("/opt/xtool/bin/xtool"),
            Some(std::path::Path::new("/usr/bin/swift"))
        ),
        "#!/bin/sh\nXTOOL_SWIFT='/usr/bin/swift'\nexport XTOOL_SWIFT\nexec '/opt/xtool/bin/xtool' __swift-plugin-server \"$@\"\n"
    );
    assert_eq!(
        super::server_script(std::path::Path::new("/home/me/it's/xtool"), None),
        "#!/bin/sh\nexec '/home/me/it'\\''s/xtool' __swift-plugin-server \"$@\"\n"
    );
}

fn generable(role: &str, decl: &str) -> String {
    expand(
        "FoundationModelsMacros",
        "GenerableMacro",
        role,
        "@Generable(description: \"A recipe\")",
        decl,
    )
}

#[test]
fn a_generable_struct_is_an_object_of_its_stored_properties() {
    let decl = "@Generable(description: \"A recipe\")\nstruct Recipe {\n    @Guide(description: \"Name\")\n    var name: String\n    @Guide(.range(1...12))\n    var servings: Int\n    var note: String?\n    var total: Int { servings }\n    static let kind = 1\n}";
    let members = generable("member", decl);
    for line in [
        "description: \"A recipe\"",
        "FoundationModels.GenerationSchema.Property(name: \"name\", description: \"Name\", type: String.self)",
        "FoundationModels.GenerationSchema.Property(name: \"servings\", type: Int.self, guides: [.range(1...12)])",
        "FoundationModels.GenerationSchema.Property(name: \"note\", type: String?.self)",
        "addProperty(name: \"note\", value: self.note)",
        "struct PartiallyGenerated: Identifiable, nonisolated FoundationModels.ConvertibleFromGeneratedContent {",
        "var servings: Int.PartiallyGenerated?",
        "self.id = content.id ?? FoundationModels.GenerationID()",
    ] {
        assert!(members.contains(line), "{line}\n{members}");
    }
    assert!(!members.contains("total"), "{members}");
    assert!(!members.contains("kind"), "{members}");
    let mut message = attached(
        "FoundationModelsMacros",
        "GenerableMacro",
        "extension",
        "@Generable",
        decl,
    );
    message["expandAttachedMacro"]["extendedTypeSyntax"] =
        json!({"kind": "type", "source": "Recipe", "location": location()});
    message["expandAttachedMacro"]["conformanceListSyntax"] = json!({
        "kind": "type",
        "source": "struct Placeholder: FoundationModels.Generable {}",
        "location": location(),
    });
    let conformance = expanded(&exchange(&[message])[0]).to_owned();
    assert!(conformance.starts_with("extension Recipe: nonisolated FoundationModels.Generable {"));
    assert!(conformance.contains("self.servings = try content.value(forProperty: \"servings\")"));
}

#[test]
fn a_generable_structs_conditional_properties_keep_their_conditions() {
    let members = generable(
        "member",
        "struct R {\n    var a: Int\n    #if DEBUG\n    var b: Int\n    #endif\n}",
    );
    assert!(
        members.contains("var properties = [FoundationModels.GenerationSchema.Property]()"),
        "{members}"
    );
    assert!(
        members.contains("    #if DEBUG\n    properties.append(FoundationModels.GenerationSchema.Property(name: \"b\", type: Int.self))\n    #endif"),
        "{members}"
    );
}

#[test]
fn a_generable_enum_is_one_of_its_cases() {
    let plain = generable("member", "enum Size { case small, medium\n case large }");
    assert!(
        plain.contains("anyOf: [\"small\", \"medium\", \"large\"]"),
        "{plain}"
    );
    assert!(
        plain.contains("case .medium:\n        \"medium\".generatedContent"),
        "{plain}"
    );
    let raw = generable("member", "enum Diet: String { case vegan, omnivore }");
    assert!(
        raw.contains("anyOf: [vegan.rawValue, omnivore.rawValue]"),
        "{raw}"
    );
    assert!(raw.contains("rawValue.generatedContent"), "{raw}");
    let payload = generable(
        "member",
        "enum Step {\n    case wait(minutes: Int)\n    case mix(String, _ second: String)\n    case serve\n}",
    );
    for line in [
        "case wait(minutes: Int.PartiallyGenerated?)",
        "DiscriminatedWait.self",
        "private nonisolated struct DiscriminatedMix: nonisolated FoundationModels.Generable {",
        "let value: String",
        "let second: String",
        "guides: [.constant(\"mix\")]",
        "case .mix(let value, let second):\n        FoundationModels.GeneratedContent(properties: [\"type\": \"mix\", \"value\": value, \"second\": second])",
        "self = .wait(minutes: try content.value(forProperty: \"minutes\"))",
    ] {
        assert!(payload.contains(line), "{line}\n{payload}");
    }
}

#[test]
fn a_type_that_conforms_already_is_no_generable_of_the_macros() {
    let reply = exchange(&[attached(
        "FoundationModelsMacros",
        "GenerableMacro",
        "member",
        "@Generable",
        "struct R: Generable { var a: Int }",
    )]);
    assert!(reply[0]["expandMacroResult"]["diagnostics"][0]["message"]
        .as_str()
        .unwrap()
        .contains("already conforms"));
}

#[test]
fn a_session_property_entry_is_stored_under_its_key() {
    let mut message = attached(
        "FoundationModelsMacros",
        "SessionPropertyEntryMacro",
        "peer",
        "@SessionPropertyEntry ",
        "@SessionPropertyEntry var topic: String = \"food\"",
    );
    message["expandAttachedMacro"]["lexicalContext"] = json!([
        {"kind": "declaration", "source": "extension SessionPropertyValues {}", "location": location()}
    ]);
    assert_eq!(
        expanded(&exchange(&[message])[0]),
        "private struct __Key_topic: FoundationModels.SessionPropertyKey {\n    @FoundationModels.__SessionPropertyEntryDefaultValue\n    static var defaultValue: String = \"food\"\n}"
    );
}

#[test]
fn reportable_metadata_reports_its_stored_properties() {
    let members = expand(
        "StateReportingMacros",
        "ReportableMetadata",
        "member",
        "@ReportableMetadata",
        "public struct Playback {\n    var track: String\n    @ReportableMetadataKey(\"position_s\")\n    var position: Double\n    var started: Date?\n    @ReportableMetadataIgnored\n    var secret: String\n    static let shared = 0\n    var label: String { track }\n}",
    );
    assert_eq!(
        members,
        "public var metadataDictionary: [Swift.String: StateReporting.ReportableMetadataValue] {\n    var metadata: [Swift.String: StateReporting.ReportableMetadataValue] = [:]\n    metadata[\"track\"] = StateReporting.ReportableMetadataValue(self.track)\n    metadata[\"position_s\"] = StateReporting.ReportableMetadataValue(self.position)\n    if let value = self.started {\n        metadata[\"started\"] = StateReporting.ReportableMetadataValue(value)\n    }\n    return metadata\n}"
    );
}
