//! The tool binaries `cargo install` puts on `PATH`, and the `xcrun` that
//! answers them: every Xcode tool xtool implements lives at its own name,
//! and xcrun finds and runs the tool it names beside itself.

use std::process::Command;

fn stdout(program: &str, args: &[&str]) -> String {
    let out = Command::new(program)
        .args(args)
        .output()
        .expect("the binary runs");
    assert!(
        out.status.success(),
        "{program} {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

#[test]
fn xcrun_finds_every_tool_binary_beside_it() {
    for tool in xtool::TOOLS {
        let path = stdout(env!("CARGO_BIN_EXE_xcrun"), &["--find", tool]);
        assert!(
            path.trim_end().ends_with(&format!("/{tool}")),
            "{tool} found at {path}"
        );
    }
}

#[test]
fn xcrun_runs_the_tool_it_names() {
    // The SDK flag is taken and not consulted: xtool has one SDK.
    let out = stdout(
        env!("CARGO_BIN_EXE_xcrun"),
        &["-sdk", "iphoneos", "xcstringstool", "--version"],
    );
    assert!(out.starts_with("xcstringstool version xtool-"), "{out}");
}

#[test]
fn the_tool_binaries_answer_at_their_own_names() {
    for (program, version) in [
        (env!("CARGO_BIN_EXE_actool"), "actool version"),
        (env!("CARGO_BIN_EXE_ibtool"), "ibtool version"),
        (
            env!("CARGO_BIN_EXE_xcstringstool"),
            "xcstringstool version xtool-",
        ),
    ] {
        let out = stdout(program, &["--version"]);
        assert!(out.starts_with(version), "{out}");
    }
}

#[test]
fn xcrun_fails_a_tool_xtool_does_not_carry() {
    let out = Command::new(env!("CARGO_BIN_EXE_xcrun"))
        .args(["--find", "definitely-not-a-tool"])
        .output()
        .expect("xcrun runs");
    assert!(!out.status.success(), "a tool nobody carries is not found");
}

#[test]
fn xcrun_runs_the_toolchain_tools_it_does_not_implement() {
    if xkit::toolchain::which("swift").is_none() {
        eprintln!("no Swift toolchain on this host; nothing to forward to");
        return;
    }
    // clang is the toolchain's: --find names it beside the swift driver,
    // and a run is the compiler's own answer.
    let path = stdout(env!("CARGO_BIN_EXE_xcrun"), &["--find", "clang"]);
    assert!(path.trim_end().ends_with("/clang"), "{path}");
    let out = stdout(env!("CARGO_BIN_EXE_xcrun"), &["clang", "--version"]);
    assert!(out.contains("clang version"), "{out}");
}
