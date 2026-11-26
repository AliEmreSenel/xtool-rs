//! `FoundationMacros`: `#Predicate`, `#Expression` and the rest of
//! Foundation's macros.
//!
//! The user's Swift toolchain carries these as an open-source plugin, built
//! for the Foundation of Linux, whose declarations live in the module
//! `FoundationEssentials`, and its expansions name that module:
//! `PredicateExpressions.FoundationEssentials::build_Equal(...)`. An Apple
//! platform's SDK declares the same functions in `Foundation`, so the
//! toolchain's expansions do not compile against it. xtool's server hands
//! each expansion to the toolchain's own plugin server, and names the SDK's
//! module in what comes back; Xcode's plugin, built for Apple's Foundation,
//! names it the same way.

use std::io::{Read, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::Mutex;

use serde_json::{json, Value};

use super::syntax::{Kind, Tokens};

/// The module Linux's Foundation declares its predicate functions in, and
/// the one an Apple SDK declares them in.
const LINUX_MODULE: &str = "FoundationEssentials";
const SDK_MODULE: &str = "Foundation";

/// The toolchain's plugin server, once an expansion has asked for it.
static UPSTREAM: Mutex<Option<Upstream>> = Mutex::new(None);

struct Upstream {
    child: Child,
    stdin: ChildStdin,
    stdout: ChildStdout,
}

impl Drop for Upstream {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// The toolchain's prefix: `/usr/lib/swift/usr` for a `swift` at
/// `/usr/lib/swift/usr/bin/swift`. The compiler starts a plugin server
/// with an empty environment, so the server script names the toolchain in
/// `XTOOL_SWIFT`.
fn toolchain_prefix() -> Result<PathBuf, String> {
    let swift = crate::toolchain::swift_binary().map_err(|e| e.to_string())?;
    let swiftc = crate::toolchain::driver(&swift, "swiftc").map_err(|e| e.to_string())?;
    swiftc
        .parent()
        .and_then(std::path::Path::parent)
        .map(std::path::Path::to_path_buf)
        .ok_or_else(|| format!("cannot find the toolchain of {}", swiftc.display()))
}

fn write_message(out: &mut impl Write, message: &Value) -> Result<(), String> {
    let bytes = serde_json::to_vec(message).map_err(|e| e.to_string())?;
    out.write_all(&(bytes.len() as u64).to_le_bytes())
        .and_then(|()| out.write_all(&bytes))
        .and_then(|()| out.flush())
        .map_err(|e| format!("cannot write to the toolchain's plugin server: {e}"))
}

fn read_message(input: &mut impl Read) -> Result<Value, String> {
    let mut header = [0u8; 8];
    input
        .read_exact(&mut header)
        .map_err(|e| format!("the toolchain's plugin server did not answer: {e}"))?;
    let mut body = vec![0u8; u64::from_le_bytes(header) as usize];
    input
        .read_exact(&mut body)
        .map_err(|e| format!("the toolchain's plugin server did not answer: {e}"))?;
    serde_json::from_slice(&body).map_err(|e| e.to_string())
}

impl Upstream {
    /// Start the toolchain's plugin server and load its Foundation macros.
    fn spawn() -> Result<Upstream, String> {
        let prefix = toolchain_prefix()?;
        let server = prefix.join("bin/swift-plugin-server");
        let library = prefix.join("lib/swift/host/plugins/libFoundationMacros.so");
        if !library.is_file() {
            return Err(format!(
                "the Swift toolchain has no Foundation macros at {}",
                library.display()
            ));
        }
        let mut child = Command::new(&server)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .map_err(|e| format!("cannot run {}: {e}", server.display()))?;
        let (Some(stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
            return Err("cannot talk to the toolchain's plugin server".to_owned());
        };
        let mut upstream = Upstream {
            child,
            stdin,
            stdout,
        };
        upstream.ask(
            &json!({"getCapability": {"capability": {"protocolVersion": super::PROTOCOL_VERSION}}}),
        )?;
        let loaded = upstream.ask(&json!({"loadPluginLibrary": {
            "libraryPath": library.to_string_lossy(),
            "moduleName": "FoundationMacros",
        }}))?;
        if loaded["loadPluginLibraryResult"]["loaded"] != json!(true) {
            return Err(format!(
                "the toolchain's plugin server cannot load {}",
                library.display()
            ));
        }
        Ok(upstream)
    }

    fn ask(&mut self, message: &Value) -> Result<Value, String> {
        write_message(&mut self.stdin, message)?;
        read_message(&mut self.stdout)
    }
}

/// Ask the toolchain's plugin server, starting it the first time. A server
/// that stops answering is started again for the next question.
fn ask(message: &Value) -> Result<Value, String> {
    let mut upstream = UPSTREAM.lock().unwrap_or_else(|e| e.into_inner());
    if upstream.is_none() {
        *upstream = Some(Upstream::spawn()?);
    }
    let answer = upstream.as_mut().map(|u| u.ask(message));
    match answer {
        Some(Ok(answer)) => Ok(answer),
        Some(Err(e)) => {
            *upstream = None;
            Err(e)
        }
        None => Err("the toolchain's plugin server is not running".to_owned()),
    }
}

/// `source` with each `FoundationEssentials.` and `FoundationEssentials::`
/// naming `Foundation` instead. String literals are left as they are.
pub fn sdk_module(source: &str) -> String {
    let t = Tokens::new(source);
    let mut out = String::with_capacity(source.len());
    let mut copied = 0;
    for i in 0..t.len() {
        let tok = t.toks[i];
        let qualifies = t.is(i + 1, ".") || (t.is(i + 1, ":") && t.is(i + 2, ":"));
        if tok.kind == Kind::Ident && t.text(i) == LINUX_MODULE && qualifies {
            out.push_str(&source[copied..tok.start]);
            out.push_str(SDK_MODULE);
            copied = tok.end;
        }
    }
    out.push_str(&source[copied..]);
    out
}

/// Hand a `FoundationMacros` expansion to the toolchain's plugin, and name
/// the SDK's module in its answer.
pub fn forward(message: &Value, file: &str, offset: u64) -> Value {
    let expansion = &message["expandFreestandingMacro"];
    if matches!(
        expansion["macro"]["typeName"].as_str(),
        Some("PredicateMacro" | "ExpressionMacro")
    ) {
        if let Some(reply) = darwin_functions(message, file, offset) {
            return reply;
        }
    }
    match ask(message) {
        Ok(mut answer) => {
            // Only the keys the answer carries: a missing one indexed for
            // writing would be added, and the compiler reads one key alone.
            let sources = answer
                .as_object_mut()
                .into_iter()
                .flat_map(|reply| reply.values_mut())
                .filter_map(Value::as_object_mut)
                .flat_map(|result| {
                    result
                        .iter_mut()
                        .filter(|(key, _)| {
                            key.as_str() == "expandedSource" || key.as_str() == "expandedSources"
                        })
                        .map(|(_, value)| value)
                });
            for value in sources {
                match value {
                    Value::String(text) => *text = sdk_module(text),
                    Value::Array(items) => {
                        for item in items {
                            if let Value::String(text) = item {
                                *text = sdk_module(text);
                            }
                        }
                    }
                    _ => {}
                }
            }
            answer
        }
        Err(e) => super::failure(file, offset, &e),
    }
}

/// A `#Predicate` or `#Expression` whose body calls the string functions
/// only Apple's Foundation has, built with those calls set aside: the
/// toolchain's macro builds the rest. `None` for a body that calls none,
/// which the toolchain's macro builds whole.
fn darwin_functions(message: &Value, file: &str, offset: u64) -> Option<Value> {
    let source = message["expandFreestandingMacro"]["syntax"]["source"].as_str()?;
    let t = Tokens::new(source);
    let open = (0..t.len()).find(|&i| t.is(i, "{"))?;
    let close = t.closing(open);
    let (header, body) = super::predicate::closure_parts(&t, open, close);
    let mut rewriter = super::predicate::Rewriter::new(header, file, offset, false);
    let rewritten = match rewriter.extract(body) {
        Ok(rewritten) => rewritten,
        Err(reply) => return Some(reply),
    };
    if !rewriter.has_calls() {
        return None;
    }
    // The body's own span in the source, replaced.
    let start = body.as_ptr() as usize - source.as_ptr() as usize;
    let mut changed = source.to_owned();
    changed.replace_range(start..start + body.len(), &rewritten);
    let mut message = message.clone();
    message["expandFreestandingMacro"]["syntax"]["source"] = json!(changed);
    let mut answer = forward(&message, file, offset);
    let Some(expanded) = answer["expandMacroResult"]["expandedSource"].as_str() else {
        return Some(answer);
    };
    match rewriter.substitute(expanded.to_owned()) {
        Ok(built) => {
            answer["expandMacroResult"]["expandedSource"] = json!(built);
            Some(answer)
        }
        Err(reply) => Some(reply),
    }
}

/// What the toolchain's `#Predicate` makes of `closure`: the closure it
/// builds the predicate's expression with, in the SDK's module - or the
/// toolchain's diagnostics, as an expansion reply.
pub fn predicate(closure: &str, file: &str, offset: u64) -> Result<String, Value> {
    let source = format!("#Predicate {closure}");
    let location =
        json!({"fileID": file, "fileName": file, "offset": offset, "line": 1, "column": 1});
    let message = json!({"expandFreestandingMacro": {
        "macro": {"moduleName": "FoundationMacros", "typeName": "PredicateMacro", "name": "Predicate"},
        "macroRole": "expression",
        "discriminator": "$sxtoolRule",
        "syntax": {"kind": "expression", "source": source, "location": location},
        "lexicalContext": [],
    }});
    let answer = ask(&message).map_err(|e| super::failure(file, offset, &e))?;
    let result = &answer["expandMacroResult"];
    let Some(expanded) = result["expandedSource"].as_str() else {
        return Err(json!({"expandMacroResult": {
            "expandedSource": null,
            "diagnostics": result["diagnostics"].clone(),
        }}));
    };
    // `FoundationEssentials.Predicate({ ... })`: the closure is the call's
    // one argument.
    let t = Tokens::new(expanded);
    let open = (0..t.len())
        .find(|&i| t.is(i, "(") && i > 0 && t.is(i - 1, "Predicate"))
        .ok_or_else(|| super::failure(file, offset, "unexpected #Predicate expansion"))?;
    let close = t.closing(open);
    Ok(sdk_module(t.span(open + 1, close).trim()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn foundations_linux_module_becomes_the_sdks() {
        assert_eq!(
            sdk_module(
                "FoundationEssentials.Predicate({\n    PredicateExpressions.FoundationEssentials::build_Arg($0) == \"FoundationEssentials.x\"\n})"
            ),
            "Foundation.Predicate({\n    PredicateExpressions.Foundation::build_Arg($0) == \"FoundationEssentials.x\"\n})"
        );
        // A name that merely starts the same is left alone.
        assert_eq!(
            sdk_module("FoundationEssentialsX.y"),
            "FoundationEssentialsX.y"
        );
    }
}
