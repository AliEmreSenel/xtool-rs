//! xtool's compiler plugin server: the macros of Apple's SDK frameworks
//! whose implementations ship only inside Xcode, as macOS binaries.
//!
//! swiftc finds a platform's macro plugins in the platform's
//! `Developer/usr/lib/swift/host/plugins`, and runs the platform's
//! `Developer/usr/bin/swift-plugin-server` to load and expand them. xtool's
//! SDK puts an empty `lib<Module>.so` there for each module in [`MODULES`],
//! so the compiler registers the module, and makes the server a script that
//! runs `xtool` [`SERVER_COMMAND`], which answers with [`serve_stdio`]. The
//! compiler resolves a link before it spawns the server, so a link would
//! not carry the name it was invoked by. The macros the
//! user's Swift toolchain carries - Observation and friends - keep loading
//! from the toolchain's own plugin directory.
//!
//! The wire format is swift-syntax's plugin protocol: each message is a
//! little-endian 64-bit length and that many bytes of JSON.

mod animatable;
mod appintents;
mod foundation;
mod foundationmodels;
mod predicate;
mod statereporting;
mod swiftdata;
mod swiftui;
pub mod syntax;
mod tipkit;

use std::io::{Read, Write};

use serde_json::{json, Value};

/// The hidden `xtool` command that serves the compiler.
pub const SERVER_COMMAND: &str = "__swift-plugin-server";

/// The `swift-plugin-server` script that runs `exe`'s server. The
/// compiler starts the server with an empty environment, so the script
/// names the Swift toolchain, whose own plugin server answers Foundation's
/// macros.
pub fn server_script(exe: &std::path::Path, swift: Option<&std::path::Path>) -> String {
    let quote = |path: &std::path::Path| path.to_string_lossy().replace('\'', "'\\''");
    let toolchain = swift
        .map(|swift| format!("XTOOL_SWIFT='{}'\nexport XTOOL_SWIFT\n", quote(swift)))
        .unwrap_or_default();
    format!(
        "#!/bin/sh\n{toolchain}exec '{}' {SERVER_COMMAND} \"$@\"\n",
        quote(exe)
    )
}

/// The macro modules this server answers.
pub const MODULES: [&str; 8] = [
    "AppIntentsMacros",
    "FoundationMacros",
    "FoundationModelsMacros",
    "PreviewsMacros",
    "StateReportingMacros",
    "SwiftDataMacros",
    "SwiftUIMacros",
    "TipKitMacros",
];

/// The plugin protocol version this server speaks: swift-syntax's current,
/// the one the toolchain's own `swift-plugin-server` answers with.
const PROTOCOL_VERSION: u64 = 8;

/// One macro expansion the compiler asks for.
pub struct Request {
    pub module: String,
    pub type_name: String,
    /// `peer`, `accessor`, `extension`, `declaration` and the rest.
    pub role: String,
    /// The mangled name of this expansion, which unique names start with.
    pub discriminator: String,
    /// The attribute's source, for an attached macro.
    pub attribute: String,
    /// The declaration an attached macro is attached to, or a freestanding
    /// macro's own expansion syntax.
    pub decl: String,
    pub extended_type: Option<String>,
    /// The protocols of an extension macro's list the type does not conform
    /// to yet, as written in an inheritance clause.
    pub conformances: Option<String>,
    /// The declarations around the expansion, innermost first, each as
    /// source with an empty body: `extension EnvironmentValues {}`.
    pub lexical: Vec<String>,
    /// The file of the expansion, as `#file` spells it, and the line the
    /// declaration (or a freestanding macro) starts on.
    pub file: String,
    pub line: u64,
    /// Where a diagnostic about the expansion points.
    offset: u64,
}

/// What a macro produces: one item per declaration, accessor, attribute or
/// extension, or an error to report in their place.
pub struct Expansion {
    items: Vec<String>,
    error: Option<String>,
}

impl Expansion {
    pub fn of(items: Vec<String>) -> Self {
        Expansion { items, error: None }
    }

    pub fn error(message: &str) -> Self {
        Expansion {
            items: Vec::new(),
            error: Some(message.to_owned()),
        }
    }

    pub fn unsupported(req: &Request) -> Self {
        Expansion::error(&format!(
            "xtool does not implement the {} role of macro '{}.{}' yet",
            req.role, req.module, req.type_name
        ))
    }
}

/// Answer the compiler on standard input and output until it hangs up.
pub fn serve_stdio() -> std::io::Result<()> {
    let stdin = std::io::stdin();
    let stdout = std::io::stdout();
    serve(stdin.lock(), stdout.lock())
}

/// Answer one compiler's messages from `input` on `output`.
pub fn serve(mut input: impl Read, mut output: impl Write) -> std::io::Result<()> {
    loop {
        let mut header = [0u8; 8];
        match input.read_exact(&mut header) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(()),
            Err(e) => return Err(e),
        }
        let mut body = vec![0u8; u64::from_le_bytes(header) as usize];
        input.read_exact(&mut body)?;
        let reply = match serde_json::from_slice::<Value>(&body) {
            Ok(message) => handle(&message),
            Err(e) => failure("", 0, &format!("unreadable plugin message: {e}")),
        };
        let bytes = serde_json::to_vec(&reply).map_err(std::io::Error::other)?;
        output.write_all(&(bytes.len() as u64).to_le_bytes())?;
        output.write_all(&bytes)?;
        output.flush()?;
    }
}

fn handle(message: &Value) -> Value {
    let Some((kind, body)) = message.as_object().and_then(|m| m.iter().next()) else {
        return failure("", 0, "empty plugin message");
    };
    match kind.as_str() {
        "getCapability" => json!({
            "getCapabilityResult": {
                "capability": {
                    "protocolVersion": PROTOCOL_VERSION,
                    "features": ["load-plugin-library"],
                }
            }
        }),
        "loadPluginLibrary" => {
            let module = body["moduleName"].as_str().unwrap_or("");
            if MODULES.contains(&module) {
                json!({"loadPluginLibraryResult": {"loaded": true, "diagnostics": []}})
            } else {
                json!({"loadPluginLibraryResult": {
                    "loaded": false,
                    "diagnostics": [diagnostic("", 0, &format!(
                        "xtool's macro server has no macros for module '{module}'"
                    ))],
                }})
            }
        }
        "expandFreestandingMacro" | "expandAttachedMacro" => {
            let req = match kind.as_str() {
                "expandFreestandingMacro" => request(body, &body["syntax"], None),
                _ => request(body, &body["attributeSyntax"], Some(&body["declSyntax"])),
            };
            match (req.module.as_str(), req.type_name.as_str()) {
                ("FoundationMacros", _) => foundation::forward(message, &req.file, req.offset),
                ("TipKitMacros", "RuleMacro") => match tipkit::rule(&req) {
                    Ok(rule) => json!({"expandMacroResult": {
                        "expandedSource": rule,
                        "diagnostics": [],
                    }}),
                    Err(reply) => reply,
                },
                _ => expand(req),
            }
        }
        other => failure("", 0, &format!("unknown plugin message '{other}'")),
    }
}

/// Read an expansion request. `syntax` is the node diagnostics point at:
/// an attached macro's attribute, with `decl` the declaration it is attached
/// to, or a freestanding macro's own expansion.
fn request(body: &Value, syntax: &Value, decl: Option<&Value>) -> Request {
    let text = |v: &Value| v.as_str().map(str::to_owned);
    let source = |node: &Value| text(&node["source"]).unwrap_or_default();
    let (attribute, decl_source) = match decl {
        Some(decl) => (source(syntax), source(decl)),
        None => (String::new(), source(syntax)),
    };
    Request {
        module: text(&body["macro"]["moduleName"]).unwrap_or_default(),
        type_name: text(&body["macro"]["typeName"]).unwrap_or_default(),
        role: text(&body["macroRole"]).unwrap_or_default(),
        discriminator: text(&body["discriminator"]).unwrap_or_default(),
        attribute,
        decl: decl_source,
        extended_type: text(&body["extendedTypeSyntax"]["source"]),
        conformances: text(&body["conformanceListSyntax"]["source"]),
        lexical: body["lexicalContext"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|node| text(&node["source"]))
            .collect(),
        file: text(&syntax["location"]["fileName"]).unwrap_or_default(),
        line: decl
            .map(|decl| &decl["location"])
            .unwrap_or(&syntax["location"])["line"]
            .as_u64()
            .unwrap_or(0),
        offset: syntax["location"]["offset"].as_u64().unwrap_or(0),
    }
}

fn expand(req: Request) -> Value {
    let expansion = match req.module.as_str() {
        "SwiftUIMacros" => swiftui::expand(&req),
        "AppIntentsMacros" => appintents::expand(&req),
        "SwiftDataMacros" => swiftdata::expand(&req),
        "TipKitMacros" => tipkit::expand(&req),
        "FoundationModelsMacros" => foundationmodels::expand(&req),
        "StateReportingMacros" => statereporting::expand(&req),
        // Previews show in Xcode's canvas alone: `#Preview` and
        // `@Previewable` contribute nothing to a build, and their
        // arguments are type-checked all the same.
        "PreviewsMacros" => Expansion::of(Vec::new()),
        _ => Expansion::error(&format!("plugin not loaded for module '{}'", req.module)),
    };
    match expansion.error {
        Some(message) => failure(&req.file, req.offset, &message),
        None => json!({"expandMacroResult": {
            "expandedSource": collapse(expansion.items, &req.role, &req.decl),
            "diagnostics": [],
        }}),
    }
}

/// Join a macro's items into the one source text the compiler reads back,
/// the way swift-syntax's `collapse(expansions:for:attachedTo:)` does:
/// accessors for a property with no accessor block are wrapped in one,
/// attributes stand on one line, the rest are blank-line separated.
fn collapse(mut items: Vec<String>, role: &str, decl: &str) -> String {
    if items.is_empty() {
        return String::new();
    }
    let bare_property = || {
        syntax::var(&syntax::Tokens::new(decl))
            .and_then(|v| v.bindings.last().map(|b| !b.accessors))
            .unwrap_or(false)
    };
    let separator = match role {
        "accessor" if bare_property() => wrap_in_braces(&mut items),
        "body" => wrap_in_braces(&mut items),
        "memberAttribute" => " ",
        "preamble" => "\n",
        _ => "\n\n",
    };
    let mut collapsed = String::new();
    for item in items {
        if collapsed.is_empty() || collapsed.ends_with(separator) || item.starts_with(separator) {
            collapsed.push_str(&item);
        } else {
            collapsed.push_str(separator);
            collapsed.push_str(&item);
        }
    }
    collapsed
}

/// Indent each item and wrap them all in one pair of braces; the items
/// then stand one per line.
fn wrap_in_braces(items: &mut [String]) -> &'static str {
    for item in items.iter_mut() {
        *item = indent(item);
    }
    items[0] = format!("{{\n{}", items[0]);
    if let Some(last) = items.last_mut() {
        last.push_str("\n}");
    }
    "\n"
}

fn indent(text: &str) -> String {
    text.lines()
        .map(|line| {
            if line.is_empty() {
                String::new()
            } else {
                format!("    {line}")
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn diagnostic(file: &str, offset: u64, message: &str) -> Value {
    json!({
        "message": message,
        "severity": "error",
        "position": {"fileName": file, "offset": offset},
        "highlights": [],
        "notes": [],
        "fixIts": [],
    })
}

fn failure(file: &str, offset: u64, message: &str) -> Value {
    json!({"expandMacroResult": {"diagnostics": [diagnostic(file, offset, message)]}})
}

#[cfg(test)]
mod tests;
