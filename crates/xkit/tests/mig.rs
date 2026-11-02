//! The Mach Interface Generator, checked the only way that counts: the C it
//! writes is compiled for a device, from the definitions Apple's own SDK ships.

use std::path::{Path, PathBuf};
use std::process::Command;

use xkit::{mig, sdk, toolchain, xcodebuild};

/// The Mach exception interface, as the macOS SDK's own defs spell it. An iOS
/// SDK ships no definitions, so a project's `.defs` build rule reads this file.
fn mach_exc_defs(bundle: &Path) -> PathBuf {
    bundle
        .join("Developer/Platforms/MacOSX.platform/Developer/SDKs/MacOSX.sdk")
        .join("usr/include/mach/mach_exc.defs")
}

/// The app's side of the interface: the implementations `app/hook.c` writes,
/// and the server loop it runs. This file compiles against the generated header
/// alone, which is the test's whole point - a prototype the app cannot be
/// written against is a broken generator, however well the C reads.
const CATCH: &str = r#"
#include "mach_excServer.h"

kern_return_t catch_mach_exception_raise(
    mach_port_t exception_port,
    mach_port_t thread,
    mach_port_t task,
    exception_type_t exception,
    mach_exception_data_t code,
    mach_msg_type_number_t codeCnt) {
    (void)exception_port; (void)thread; (void)task;
    (void)exception; (void)code; (void)codeCnt;
    return KERN_FAILURE;
}

kern_return_t catch_mach_exception_raise_state(
    mach_port_t exception_port,
    exception_type_t exception,
    const mach_exception_data_t code,
    mach_msg_type_number_t codeCnt,
    int *flavor,
    const thread_state_t old_state,
    mach_msg_type_number_t old_stateCnt,
    thread_state_t new_state,
    mach_msg_type_number_t *new_stateCnt) {
    (void)exception_port; (void)exception; (void)code; (void)codeCnt;
    (void)flavor; (void)old_state; (void)old_stateCnt;
    (void)new_state; (void)new_stateCnt;
    return KERN_FAILURE;
}

kern_return_t catch_mach_exception_raise_state_identity(
    mach_port_t exception_port,
    mach_port_t thread,
    mach_port_t task,
    exception_type_t exception,
    mach_exception_data_t code,
    mach_msg_type_number_t codeCnt,
    int *flavor,
    const thread_state_t old_state,
    mach_msg_type_number_t old_stateCnt,
    thread_state_t new_state,
    mach_msg_type_number_t *new_stateCnt) {
    (void)exception_port; (void)thread; (void)task; (void)exception;
    (void)code; (void)codeCnt; (void)flavor; (void)old_state;
    (void)old_stateCnt; (void)new_state; (void)new_stateCnt;
    return KERN_FAILURE;
}

/* The line app/hook.c runs. It compiles only if the server has the signature
   `mach_msg_server` asks for, and only if the request union is the complete
   type a buffer size is taken from. */
void run_server(mach_port_t server) {
    mach_msg_server(mach_exc_server,
                    sizeof(union __RequestUnion__catch_mach_exc_subsystem),
                    server,
                    MACH_MSG_OPTION_NONE);
}
"#;

/// Generate from the SDK's real `mach_exc.defs` and compile what comes out for
/// arm64 iOS: the server, and an app written against the header. The host
/// needs the installed SDK and clang; without them the test says so.
#[test]
fn the_sdk_definitions_generate_c_that_compiles_for_a_device() {
    let installed = sdk::DarwinSDK::current().expect("the SDK's own record is readable");
    let Some(installed) = installed else {
        eprintln!("skipped: no Darwin SDK installed; run `xtool sdk install <Xcode.xip>`");
        return;
    };
    let defs = mach_exc_defs(&installed.bundle);
    assert!(defs.is_file(), "{} is not there", defs.display());
    let ios = sdk::SdkPaths::for_triple(&installed.bundle, toolchain::IOS_TRIPLE).unwrap();
    let Ok(tools) = xcodebuild::Tools::find() else {
        eprintln!("skipped: clang is not on this host's PATH");
        return;
    };
    let out = tempfile::tempdir().unwrap();

    // Exactly what a project's build rule asks of `mig`.
    let header = out.path().join("mach_excServer.h");
    let server = out.path().join("mach_excServer.c");
    mig::run(&[
        "-sheader".to_owned(),
        header.display().to_string(),
        "-server".to_owned(),
        server.display().to_string(),
        defs.display().to_string(),
    ])
    .expect("generate the stubs");
    std::fs::write(out.path().join("catch.c"), CATCH).unwrap();

    for name in ["mach_excServer.c", "catch.c"] {
        let status = Command::new(&tools.clang)
            .arg(format!("--target={}", toolchain::IOS_TRIPLE))
            .arg("-isysroot")
            .arg(&ios.sdk)
            .arg("-c")
            .arg(out.path().join(name))
            .arg("-o")
            .arg(out.path().join(name.replace(".c", ".o")))
            .status()
            .expect("run clang");
        assert!(status.success(), "clang failed on {name}");
    }

    // The server answers the calls and asks the app for the implementations.
    let listing = Command::new(tools.toolchain_bin.join("llvm-nm"))
        .arg(out.path().join("mach_excServer.o"))
        .output()
        .expect("run llvm-nm");
    let symbols = String::from_utf8_lossy(&listing.stdout);
    assert!(symbols.contains(" T _mach_exc_server"), "{symbols}");
    for name in [
        "catch_mach_exception_raise",
        "catch_mach_exception_raise_state",
        "catch_mach_exception_raise_state_identity",
    ] {
        assert!(symbols.contains(&format!(" U _{name}")), "{symbols}");
    }
}
