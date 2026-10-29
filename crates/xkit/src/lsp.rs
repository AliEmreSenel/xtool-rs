//! Editor integration: how sourcekit-lsp learns the iOS build settings.
//!
//! Two shapes, picked by the toolchain version. Swift 6.4 and later run a Build
//! Server Protocol server (`xtool dev build-server`) that `.bsp/xtool.json`
//! points at; older toolchains read the Swift SDK name out of
//! `.sourcekit-lsp/config.json`.

use std::path::{Path, PathBuf};

use crate::Result;

pub const BSP_PATH: &str = ".bsp/xtool.json";
pub const LSP_PATH: &str = ".sourcekit-lsp/config.json";

/// A BSP entry point: the editor runs `argv` and speaks BSP on its stdio.
pub fn bsp_text() -> String {
    "{\n\
     \x20   \"name\": \"xtool\",\n\
     \x20   \"version\": \"1.0\",\n\
     \x20   \"bspVersion\": \"2.2.0\",\n\
     \x20   \"languages\": [\"c\", \"cpp\", \"objective-c\", \"objective-cpp\", \"swift\"],\n\
     \x20   \"argv\": [\"/usr/bin/env\", \"xtool\", \"dev\", \"build-server\"]\n\
     }\n"
    .to_owned()
}

pub fn lsp_text(triple: &str) -> String {
    format!(
        "{{\n\
         \x20   \"swiftPM\": {{\n\
         \x20       \"swiftSDK\": \"{triple}\"\n\
         \x20   }}\n\
         }}\n"
    )
}

/// Write the configuration this toolchain wants and remove the one it does not.
///
/// A file the user wrote is never touched, and an existing primary file is left
/// alone: `Ok(None)` means nothing changed. `skip` is `skipLSP` from `xtool.yml`.
pub fn ensure(dir: &Path, triple: &str, bsp: bool, skip: bool) -> Result<Option<PathBuf>> {
    if skip {
        return Ok(None);
    }
    let (primary, secondary) = if bsp {
        (BSP_PATH, LSP_PATH)
    } else {
        (LSP_PATH, BSP_PATH)
    };
    let primary_path = dir.join(primary);
    if primary_path.exists() {
        return Ok(None);
    }
    crate::paths::write_atomic(&primary_path, bsp_text_for(bsp, triple).as_bytes())?;

    // Retire the obsolete file only if it is exactly what xtool wrote.
    let obsolete = if bsp {
        lsp_text(triple)
    } else {
        bsp_text()
    };
    let secondary_path = dir.join(secondary);
    if let Ok(existing) = std::fs::read_to_string(&secondary_path) {
        if existing.trim() == obsolete.trim() {
            let _ = std::fs::remove_file(&secondary_path);
        }
    }
    Ok(Some(primary_path))
}

fn bsp_text_for(bsp: bool, triple: &str) -> String {
    if bsp {
        bsp_text()
    } else {
        lsp_text(triple)
    }
}
