//! macOS's tool paths for the scripts a build runs.
//!
//! A project's script phases run on macOS, where Xcode's tools answer at
//! fixed paths: a build-number script calls `/usr/libexec/PlistBuddy`, a
//! version script `/usr/bin/xcrun`. A phase's own text is rewritten to
//! name the build's shims, but a script the phase runs - Signal's
//! `Scripts/update_plist_info.sh` - is the project's file, and stays as it
//! is. So a script runs where those paths answer: in a mount namespace of
//! its own, where `/usr` is an overlay of the host's, whose upper layer
//! adds each shim the host does not carry at that name - in `bin` and in
//! `libexec`. The host's own tools keep their paths: on a Mac, too,
//! `/usr/bin/clang` builds for the host. The script runs as the user it
//! always ran as, and nothing outside its namespace changes.
//!
//! A host whose kernel does not let an unprivileged user create the
//! namespace, or mount the overlay in it, runs scripts as before.

use std::ffi::CString;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;

/// The overlay a build's scripts see `/usr` through.
#[derive(Debug, Clone)]
pub struct MacPaths {
    upper: PathBuf,
    work: PathBuf,
    /// Mount with `userxattr`, and without the index and inode numbers a
    /// btrfs `/usr` cannot back: an overlay a user namespace mounts keeps
    /// its bookkeeping in `user.` attributes, and a kernel that has the
    /// option logs a line for each feature it turns off unasked.
    userxattr: bool,
}

/// The directories under `/usr` the overlay adds shims to.
const DIRS: [&str; 2] = ["bin", "libexec"];

impl MacPaths {
    /// Lay out the overlay's upper layer under `root`, from the shims in
    /// `shims`, and check that this host can mount it. `None` when it
    /// cannot: scripts then run in the host's own namespace.
    pub fn prepare(shims: &Path, root: &Path) -> Option<MacPaths> {
        if !cfg!(target_os = "linux") || submounts_under_usr() {
            return None;
        }
        let upper = root.join("upper");
        let work = root.join("work");
        clear(root);
        for dir in DIRS {
            std::fs::create_dir_all(upper.join(dir)).ok()?;
        }
        std::fs::create_dir_all(&work).ok()?;
        for entry in std::fs::read_dir(shims).ok()?.flatten() {
            let path = entry.path();
            let is_tool = std::fs::metadata(&path).is_ok_and(|m| {
                use std::os::unix::fs::PermissionsExt;
                m.is_file() && m.permissions().mode() & 0o111 != 0
            });
            if !is_tool {
                continue;
            }
            let name = entry.file_name();
            for dir in DIRS {
                // The host's own tool keeps its path.
                if Path::new("/usr").join(dir).join(&name).exists() {
                    continue;
                }
                let link = upper.join(dir).join(&name);
                let _ = std::fs::remove_file(&link);
                std::os::unix::fs::symlink(&path, link).ok()?;
            }
        }
        // One probe: the namespace, the overlay, and a shim at its path -
        // with `userxattr` first, which a kernel before 5.11 refuses.
        let probe = std::fs::read_dir(upper.join("bin"))
            .ok()?
            .flatten()
            .next()
            .map(|e| format!("/usr/bin/{}", e.file_name().to_string_lossy()))
            .unwrap_or_else(|| "/usr/bin".to_owned());
        let paths = [true, false].into_iter().find_map(|userxattr| {
            let paths = MacPaths {
                upper: upper.clone(),
                work: work.clone(),
                userxattr,
            };
            let mut cmd = Command::new("/bin/sh");
            cmd.arg("-c").arg(format!("test -e '{probe}'"));
            paths.apply(&mut cmd).ok()?;
            cmd.status().is_ok_and(|s| s.success()).then_some(paths)
        });
        tracing::debug!(
            "macOS tool paths for scripts: {}",
            match &paths {
                Some(p) if p.userxattr => "on",
                Some(_) => "on, without userxattr",
                None => "off",
            }
        );
        paths
    }

    /// Run `cmd` in a namespace of its own, `/usr` overlaid.
    pub fn apply(&self, cmd: &mut Command) -> std::io::Result<()> {
        // Everything the child needs is made before the fork: between the
        // fork and the exec, a multi-threaded parent's child may not
        // allocate.
        let uid = unsafe { libc::getuid() };
        let gid = unsafe { libc::getgid() };
        let uid_map = format!("{uid} {uid} 1");
        let gid_map = format!("{gid} {gid} 1");
        let mut options = b"lowerdir=/usr,upperdir=".to_vec();
        options.extend_from_slice(self.upper.as_os_str().as_bytes());
        options.extend_from_slice(b",workdir=");
        options.extend_from_slice(self.work.as_os_str().as_bytes());
        if self.userxattr {
            options.extend_from_slice(b",userxattr,index=off,xino=off");
        }
        let options = CString::new(options).map_err(std::io::Error::other)?;
        let usr = c"/usr";
        let overlay = c"overlay";
        let root = c"/";
        unsafe {
            cmd.pre_exec(move || {
                if libc::unshare(libc::CLONE_NEWUSER | libc::CLONE_NEWNS) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                write_proc(c"/proc/self/setgroups", b"deny")?;
                write_proc(c"/proc/self/uid_map", uid_map.as_bytes())?;
                write_proc(c"/proc/self/gid_map", gid_map.as_bytes())?;
                if libc::mount(
                    std::ptr::null(),
                    root.as_ptr(),
                    std::ptr::null(),
                    libc::MS_REC | libc::MS_PRIVATE,
                    std::ptr::null(),
                ) != 0
                {
                    return Err(std::io::Error::last_os_error());
                }
                if libc::mount(
                    overlay.as_ptr(),
                    usr.as_ptr(),
                    overlay.as_ptr(),
                    0,
                    options.as_ptr().cast(),
                ) != 0
                {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        Ok(())
    }
}

/// Remove a previous build's overlay. The overlay leaves its own work
/// directory unreadable - mode 0 - so each directory is opened up first.
fn clear(root: &Path) {
    use std::os::unix::fs::PermissionsExt;
    fn open_up(dir: &Path) {
        if !std::fs::symlink_metadata(dir).is_ok_and(|m| m.is_dir()) {
            return;
        }
        let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
        for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            open_up(&entry.path());
        }
    }
    open_up(root);
    let _ = std::fs::remove_dir_all(root);
}

/// Write `bytes` to a `/proc` file with system calls alone.
unsafe fn write_proc(path: &std::ffi::CStr, bytes: &[u8]) -> std::io::Result<()> {
    let fd = libc::open(path.as_ptr(), libc::O_WRONLY | libc::O_CLOEXEC);
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let written = libc::write(fd, bytes.as_ptr().cast(), bytes.len());
    libc::close(fd);
    if written != bytes.len() as isize {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// Whether anything is mounted below `/usr`: the overlay would hide it.
fn submounts_under_usr() -> bool {
    std::fs::read_to_string("/proc/self/mountinfo").is_ok_and(|info| {
        info.lines().any(|line| {
            line.split(' ')
                .nth(4)
                .is_some_and(|point| point.starts_with("/usr/"))
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A script that calls `/usr/libexec/PlistBuddy` reaches the shim, and
    /// the host's tools keep theirs. A host that cannot make the namespace
    /// skips the check.
    #[test]
    fn a_script_finds_the_shims_at_macos_paths() {
        let dir = tempfile::tempdir().unwrap();
        let shims = dir.path().join("bin");
        std::fs::create_dir_all(&shims).unwrap();
        let tool = shims.join("PlistBuddy");
        std::fs::write(&tool, "#!/bin/sh\necho \"shim $*\"\n").unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755)).unwrap();
        // Twice over one directory: a second build reuses the first's, whose
        // overlay left its work directory unreadable.
        for run in 0..2 {
            let Some(paths) = MacPaths::prepare(&shims, &dir.path().join("usr")) else {
                assert_eq!(run, 0, "a second build lost the overlay");
                eprintln!("skipping: this host cannot overlay /usr for a script");
                return;
            };
            let mut cmd = Command::new("/bin/sh");
            cmd.arg("-c").arg(
                "/usr/libexec/PlistBuddy -c Print && /usr/bin/PlistBuddy x && id -u && test -x /usr/bin/env",
            );
            paths.apply(&mut cmd).unwrap();
            let out = cmd.output().unwrap();
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
            let text = String::from_utf8_lossy(&out.stdout);
            let uid = unsafe { libc::getuid() };
            assert_eq!(text, format!("shim -c Print\nshim x\n{uid}\n"));
        }
        // Outside the namespace, nothing changed.
        assert!(!Path::new("/usr/bin/PlistBuddy").exists());
    }
}
