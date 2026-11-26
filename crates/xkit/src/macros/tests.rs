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
