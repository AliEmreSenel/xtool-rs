//! Apple's linker, for the architectures LLVM's Mach-O linker lacks.
//!
//! `ld64.lld` links arm64 and x86_64 Mach-O and nothing 32-bit: its ARM
//! support was an experiment LLVM removed. An app for an armv7 device (an
//! iPad 1, an iPhone 4S, anything that stops at iOS 10) is linked by ld64,
//! the linker Xcode shipped, which Apple publishes under its own licence
//! (APSL 2.0) and cctools-port builds for Linux. That licence does not mix
//! with this project's, so xtool carries no copy: [`find`] looks for the
//! one the user has, and [`build`] fetches one pinned commit of cctools-port
//! and compiles it on this machine, at the user's request.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::{Error, Result};

/// Where [`build`] fetches the source, and the one commit it accepts.
pub const SOURCE: &str = "https://github.com/tpoechtrager/cctools-port.git";
pub const BRANCH: &str = "1035.1.102-ld64-957.1";
pub const COMMIT: &str = "ef969083aecf77dee1814d6961a06b88af23edef";

/// The architectures only ld64 links.
pub fn needs_ld64(arch: &str) -> bool {
    matches!(arch, "armv6" | "armv7" | "armv7s")
}

/// A linker that answered `-v` as ld64.
#[derive(Debug, Clone)]
pub struct Ld64 {
    pub path: PathBuf,
    /// The ld64 version, `957.1`: what clang's `-mlinker-version` wants,
    /// since the driver picks the flags it passes by it.
    pub version: String,
    pub archs: Vec<String>,
    /// Whether it reads `.tbd` stubs, which every SDK since iOS 9 has in
    /// place of Mach-O stub libraries.
    pub tapi: bool,
}

impl Ld64 {
    /// Ask `path` who it is. Anything but ld64 answers `None`.
    pub fn probe(path: &Path) -> Option<Ld64> {
        let out = Command::new(path)
            .arg("-v")
            .stdin(Stdio::null())
            .output()
            .ok()?;
        parse_version(&format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        ))
        .map(|(version, archs, tapi)| Ld64 {
            path: path.to_path_buf(),
            version,
            archs,
            tapi,
        })
    }

    pub fn supports(&self, arch: &str) -> bool {
        self.archs.iter().any(|a| a == arch)
    }
}

/// `ld -v`'s answer: `PROJECT:ld64-957.1`, the archs it was configured for,
/// and a TAPI line when it was built with libtapi.
fn parse_version(text: &str) -> Option<(String, Vec<String>, bool)> {
    let version = text
        .split_whitespace()
        .find_map(|word| word.strip_prefix("PROJECT:ld64-"))?
        .to_owned();
    let archs = text
        .lines()
        .find_map(|line| line.trim().strip_prefix("configured to support archs:"))
        .map(|list| {
            list.split_whitespace()
                .take_while(|word| !word.starts_with('('))
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let tapi = text.lines().any(|line| line.starts_with("TAPI support"));
    Some((version, archs, tapi))
}

/// Where [`build`] installs ld64: `ld64/ld64` under xtool's tools directory.
pub fn installed_path() -> Result<PathBuf> {
    Ok(crate::paths::tools_dir()?.join("ld64/ld64"))
}

/// The ld64 a build uses: `$XTOOL_LD64`, the one [`build`] installed, `ld64`
/// on `PATH`, then a cross-prefixed `*-apple-darwin*-ld` there.
pub fn find() -> Option<Ld64> {
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Some(path) = std::env::var_os("XTOOL_LD64") {
        // A user's explicit choice is the answer or an error, never skipped.
        return Ld64::probe(Path::new(&path));
    }
    if let Ok(path) = installed_path() {
        candidates.push(path);
    }
    if let Some(path) = crate::toolchain::which("ld64") {
        candidates.push(path);
    }
    if let Some(dirs) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&dirs) {
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            let mut found: Vec<PathBuf> = entries
                .flatten()
                .map(|e| e.path())
                .filter(|p| {
                    p.file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|n| n.contains("-apple-darwin") && n.ends_with("-ld"))
                })
                .collect();
            found.sort();
            candidates.extend(found);
        }
    }
    candidates
        .into_iter()
        .filter(|p| p.is_file())
        .find_map(|p| Ld64::probe(&p))
}

/// The ld64 for `arch`, or the error that says how to get one.
pub fn for_arch(arch: &str) -> Result<Ld64> {
    let found = find().ok_or_else(|| {
        Error::msg(format!(
            "{arch} links need Apple's ld64, which LLVM's linker does not replace; \
             run `xtool sdk ld64` to build it here, or set XTOOL_LD64 to one you have"
        ))
    })?;
    if !found.supports(arch) {
        return Err(Error::msg(format!(
            "{} is ld64-{} but links no {arch}",
            found.path.display(),
            found.version
        )));
    }
    Ok(found)
}

/// Fetch the pinned cctools-port, build it in `work`, and install its ld64
/// at [`installed_path`] with Apple's licence beside it. `log` hears each
/// step; the compilers' own output goes to `work/build.log`.
pub fn build(work: &Path, mut log: impl FnMut(&str)) -> Result<Ld64> {
    for tool in ["git", "clang", "clang++", "make"] {
        if crate::toolchain::which(tool).is_none() {
            return Err(Error::msg(format!("building ld64 needs `{tool}` on PATH")));
        }
    }
    std::fs::create_dir_all(work)?;
    let source = work.join("cctools-port");
    let _ = std::fs::remove_dir_all(&source);
    let record = work.join("build.log");
    log(&format!("fetching cctools-port {BRANCH}"));
    step(
        Command::new("git")
            .args([
                "clone", "--quiet", "--depth", "1", "--branch", BRANCH, SOURCE,
            ])
            .arg(&source),
        &record,
        "git clone",
    )?;
    let head = Command::new("git")
        .arg("-C")
        .arg(&source)
        .args(["rev-parse", "HEAD"])
        .output()?;
    let head = String::from_utf8_lossy(&head.stdout).trim().to_owned();
    if head != COMMIT {
        return Err(Error::msg(format!(
            "cctools-port's {BRANCH} is at {head}, not the commit xtool pins ({COMMIT}); \
             refusing to build it"
        )));
    }
    let cctools = source.join("cctools");
    let mut configure = Command::new("./configure");
    configure
        .current_dir(&cctools)
        .arg(format!("--prefix={}", work.join("prefix").display()))
        .arg("--target=arm-apple-darwin11")
        .env("CC", "clang")
        .env("CXX", "clang++");
    // ld64 needs the Blocks runtime and libdispatch. The Swift toolchain
    // carries static copies of both, so a host without the system packages
    // builds with those.
    if let Some(statics) = toolchain_statics() {
        configure
            .env("CPPFLAGS", format!("-I{0}/Block -I{0}", statics.display()))
            .env("LDFLAGS", format!("-L{}/linux", statics.display()))
            .env("LIBS", "-lBlocksRuntime -lpthread -lstdc++");
    }
    log("configuring");
    step(&mut configure, &record, "configure")?;
    let jobs = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4);
    log(&format!("compiling with {jobs} jobs"));
    step(
        Command::new("make")
            .current_dir(&cctools)
            .arg(format!("-j{jobs}")),
        &record,
        "make",
    )?;
    let built = cctools.join("ld64/src/ld/ld");
    let found = Ld64::probe(&built)
        .ok_or_else(|| Error::msg("the build finished but its ld does not answer as ld64"))?;
    let dest = installed_path()?;
    let dir = dest.parent().expect("installed_path has a parent");
    std::fs::create_dir_all(dir)?;
    let staged = dir.join("ld64.new");
    std::fs::copy(&built, &staged)?;
    std::fs::rename(&staged, &dest)?;
    std::fs::copy(cctools.join("APPLE_LICENSE"), dir.join("APPLE_LICENSE"))?;
    std::fs::write(
        dir.join("SOURCE"),
        format!("{SOURCE}\nbranch {BRANCH}\ncommit {COMMIT}\n"),
    )?;
    log(&format!(
        "installed ld64-{} at {}",
        found.version,
        dest.display()
    ));
    Ld64::probe(&dest).ok_or_else(|| Error::msg("the installed ld64 does not answer"))
}

/// The Swift toolchain's static library directory, when it holds the Blocks
/// runtime and libdispatch: `<toolchain>/usr/lib/swift_static`.
fn toolchain_statics() -> Option<PathBuf> {
    let swift = crate::toolchain::swift_binary().ok()?;
    let swift = std::fs::canonicalize(swift).ok()?;
    let statics = swift.parent()?.parent()?.join("lib/swift_static");
    (statics.join("Block/Block.h").is_file()
        && statics.join("linux/libBlocksRuntime.a").is_file()
        && statics.join("linux/libdispatch.a").is_file())
    .then_some(statics)
}

/// Run one build step with its output appended to `record`, and name the
/// step and the log's last lines when it fails.
fn step(cmd: &mut Command, record: &Path, what: &str) -> Result<()> {
    let out = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(record)?;
    let status = cmd
        .stdin(Stdio::null())
        .stdout(out.try_clone()?)
        .stderr(out)
        .status()
        .map_err(|e| Error::msg(format!("cannot run {what}: {e}")))?;
    if status.success() {
        return Ok(());
    }
    let text = std::fs::read_to_string(record).unwrap_or_default();
    let tail: Vec<&str> = text.lines().rev().take(12).collect();
    Err(Error::msg(format!(
        "{what} failed ({status}); the end of {}:\n{}",
        record.display(),
        tail.into_iter().rev().collect::<Vec<_>>().join("\n")
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_version_answer_names_the_release_and_its_archs() {
        let text = "@(#)PROGRAM:ld  PROJECT:ld64-957.1\nBUILD 11:51:31 Nov 26 2026\n\
                    configured to support archs: armv6 armv7 armv7s arm64 riscv32 (tvOS)\n\
                    LTO support using: LLVM version 23.1.5\n";
        let (version, archs, tapi) = parse_version(text).unwrap();
        assert_eq!(version, "957.1");
        assert!(archs.iter().any(|a| a == "armv7"));
        assert!(!archs.iter().any(|a| a.starts_with('(')));
        assert!(!tapi);
        let with_tapi = format!("{text}TAPI support using: Apple TAPI version 16.0.0\n");
        assert!(parse_version(&with_tapi).unwrap().2);
    }

    #[test]
    fn a_linker_that_is_not_ld64_is_not_taken_for_one() {
        assert!(parse_version("LLD 21.0.0 (compatible with GNU linkers)").is_none());
    }

    #[test]
    fn only_the_32_bit_architectures_need_it() {
        assert!(needs_ld64("armv7"));
        assert!(needs_ld64("armv7s"));
        assert!(!needs_ld64("arm64"));
    }
}
