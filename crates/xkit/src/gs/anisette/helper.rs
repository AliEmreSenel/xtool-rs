//! The local sandbox: verified pins, Bubblewrap, one mint.
//!
//! [`prepare`] runs in xtool's own process: it checks the server and the
//! Apple-signed ADI binary against their SHA-256 pins, requires a private,
//! provisioned state directory, takes that directory's lock and builds the
//! Bubblewrap argv. [`worker`] runs inside the sandbox as
//! `xtool anisette-worker`: it starts the server, mints exactly one
//! password and prints it as JSON — that stdout is the only channel out,
//! and the sandbox has no network, home, inherited environment or agent
//! sockets. No fallback: a sandbox that fails to build runs nothing.

use std::fs::OpenOptions;
use std::io::Write as _;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::Stdio;

use sha2::{Digest, Sha256};

use crate::paths;
use crate::{Error, Result};

/// The Apple-signed ADI daemon the reviewed server drives.
pub const ADI_SHA256: &str = "4b6b320f08edcf5d65ed1141399b76a8d9323fee2045c577c5d2f30f35a5dae1";

const BWRAP: &str = "/usr/bin/bwrap";
const SERVER: &str = "/input/server";
const ADI: &str = "/input/adid";
const WORKER: &str = "/input/worker";
const STATE: &str = "/state";
const LISTEN: &str = "127.0.0.1:16969";

fn verify(path: &Path, expected: &str, what: &str) -> Result<PathBuf> {
    let path = path
        .canonicalize()
        .map_err(|e| Error::msg(format!("cannot read the {what} at {}: {e}", path.display())))?;
    let bytes = std::fs::read(&path)
        .map_err(|e| Error::msg(format!("cannot read the {what} at {}: {e}", path.display())))?;
    let hex: String = Sha256::digest(&bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    if hex != expected {
        return Err(Error::msg(format!(
            "SHA-256 mismatch for the {what} at {}; review the new build first",
            path.display()
        )));
    }
    Ok(path)
}

/// Held for the sandbox's whole life: one helper per state directory.
#[derive(Debug)]
pub struct Lock(std::fs::File);

impl Drop for Lock {
    fn drop(&mut self) {
        // SAFETY: 0 owns the descriptor for the object's whole life.
        unsafe { libc::flock(self.0.as_raw_fd(), libc::LOCK_UN) };
    }
}

/// Verify pins, require a private provisioned state directory, take its
/// lock, and build the Bubblewrap argv that runs this binary as the worker.
pub fn prepare(config: &paths::LocalAnisette) -> Result<(Vec<String>, Lock)> {
    prepare_with(config, ADI_SHA256)
}

/// [`prepare`] with the ADI binary's expected digest passed in: production
/// uses the pinned constant; tests mint their own binary.
fn prepare_with(config: &paths::LocalAnisette, binary_sha256: &str) -> Result<(Vec<String>, Lock)> {
    let server = verify(&config.server, &config.server_sha256, "ADI server")?;
    let binary = verify(&config.binary, binary_sha256, "ADI binary")?;
    let meta = std::fs::symlink_metadata(&config.state_dir).map_err(|e| {
        Error::msg(format!(
            "cannot read the state directory {}: {e}",
            config.state_dir.display()
        ))
    })?;
    if !meta.is_dir() || meta.uid() != unsafe { libc::getuid() } || meta.mode() & 0o077 != 0 {
        return Err(Error::msg(format!(
            "the state directory {} must be a private directory owned by this user (chmod 700)",
            config.state_dir.display()
        )));
    }
    let state = config
        .state_dir
        .canonicalize()
        .map_err(|e| Error::msg(format!("cannot open the state directory: {e}")))?;
    if !state.join("identity.json").is_file() {
        return Err(Error::msg(format!(
            "missing provisioned macOS identity in {}; offline mode cannot provision",
            state.display()
        )));
    }
    let lock = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW)
        .open(state.join("xtool-helper.lock"))?;
    // SAFETY: lock owns the descriptor.
    if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX) } != 0 {
        return Err(Error::msg(format!(
            "cannot lock the state directory: {}",
            std::io::Error::last_os_error()
        )));
    }
    let exe = std::env::current_exe()?;
    let argv = vec![
        BWRAP.to_owned(),
        "--unshare-all".into(),
        "--die-with-parent".into(),
        "--new-session".into(),
        "--cap-drop".into(),
        "ALL".into(),
        "--ro-bind".into(),
        "/usr".into(),
        "/usr".into(),
        "--symlink".into(),
        "usr/lib".into(),
        "/lib".into(),
        "--symlink".into(),
        "usr/lib64".into(),
        "/lib64".into(),
        "--proc".into(),
        "/proc".into(),
        "--dev".into(),
        "/dev".into(),
        "--tmpfs".into(),
        "/tmp".into(),
        "--dir".into(),
        "/input".into(),
        "--ro-bind".into(),
        server.display().to_string(),
        SERVER.into(),
        "--ro-bind".into(),
        binary.display().to_string(),
        ADI.into(),
        "--ro-bind".into(),
        exe.display().to_string(),
        WORKER.into(),
        "--bind".into(),
        state.display().to_string(),
        STATE.into(),
        "--clearenv".into(),
        "--setenv".into(),
        "PATH".into(),
        "/usr/bin".into(),
        "--setenv".into(),
        "HOME".into(),
        "/nonexistent".into(),
        "--chdir".into(),
        "/".into(),
        WORKER.into(),
        "anisette-worker".into(),
        "--listen".into(),
        LISTEN.into(),
    ];
    Ok((argv, Lock(lock)))
}

/// Run inside the sandbox (`xtool anisette-worker`): start the server, mint
/// exactly one password, print it.
pub async fn worker(listen: &str) -> Result<()> {
    if Path::new("/home").exists() || Path::new("/run/user").exists() {
        return Err(Error::msg(
            "the anisette worker runs inside the sandbox; ask for headers with `xtool ds anisette`",
        ));
    }
    let mut child = tokio::process::Command::new(SERVER)
        .args([
            "--backend",
            "macos",
            "--binary",
            ADI,
            "--state-dir",
            STATE,
            "--listen",
            listen,
        ])
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()?;
    let http = reqwest::Client::new();
    let info = format!("http://{listen}/v3/client_info");
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(15);
    loop {
        if let Some(status) = child.try_wait()? {
            let mut stderr = Vec::new();
            if let Some(pipe) = child.stderr.take() {
                use tokio::io::AsyncReadExt;
                let _ = pipe.take(4097).read_to_end(&mut stderr).await;
            }
            let _ = child.wait().await;
            let tail = String::from_utf8_lossy(&stderr[..stderr.len().min(4096)]);
            return Err(Error::msg(format!(
                "local provider exited ({status}): {}",
                tail.trim()
            )));
        }
        match http
            .get(&info)
            .timeout(std::time::Duration::from_secs(1))
            .send()
            .await
        {
            // Any answer means the server is up; 4xx/5xx is its answer that
            // it is up for something else.
            Ok(response) if response.status().is_success() => break,
            Ok(response) => {
                return Err(Error::msg(format!(
                    "local provider returned HTTP {}",
                    response.status().as_u16()
                )))
            }
            Err(e) if e.is_connect() || e.is_timeout() => {}
            Err(e) => return Err(e.into()),
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(Error::msg("local provider did not start within 15 seconds"));
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    // OTP generation is slower than readiness; request it exactly once.
    let response = http
        .get(format!("http://{listen}/"))
        .timeout(std::time::Duration::from_secs(10))
        .send()
        .await?;
    let status = response.status();
    if !status.is_success() {
        return Err(Error::msg(format!(
            "local provider returned HTTP {}",
            status.as_u16()
        )));
    }
    let bytes = response.bytes().await?;
    if bytes.len() > 1024 * 1024 {
        return Err(Error::msg("local provider returned too much data"));
    }
    let json: serde_json::Value = serde_json::from_slice(&bytes)
        .map_err(|e| Error::msg(format!("local provider returned invalid JSON: {e}")))?;
    if json
        .get("X-Apple-I-MD")
        .and_then(serde_json::Value::as_str)
        .is_none()
    {
        return Err(Error::msg("local provider returned no OTP"));
    }
    let mut stdout = std::io::stdout().lock();
    stdout.write_all(&bytes)?;
    stdout.write_all(b"\n")?;
    // Stop the server: SIGTERM, SIGKILL after three seconds.
    if let Some(pid) = child.id() {
        // SAFETY: pid is this child's, valid until reaped below.
        unsafe { libc::kill(pid as libc::pid_t, libc::SIGTERM) };
    }
    match tokio::time::timeout(std::time::Duration::from_secs(3), child.wait()).await {
        Ok(_) => Ok(()),
        Err(_) => {
            let _ = child.kill().await;
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt as _;

    fn hex(bytes: &[u8]) -> String {
        Sha256::digest(bytes)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    }

    fn fixture(dir: &Path, sha: &str) -> paths::LocalAnisette {
        std::fs::write(dir.join("server"), b"server").unwrap();
        std::fs::write(dir.join("adid"), b"adi").unwrap();
        let state = dir.join("state");
        std::fs::create_dir_all(&state).unwrap();
        std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::write(state.join("identity.json"), b"{}").unwrap();
        paths::LocalAnisette {
            server: dir.join("server"),
            server_sha256: sha.to_owned(),
            binary: dir.join("adid"),
            state_dir: state,
        }
    }

    #[test]
    fn prepare_verifies_pins_and_builds_the_sandbox_argv() {
        let dir = tempfile::tempdir().unwrap();
        let config = fixture(dir.path(), &hex(b"server"));
        let (argv, lock) = prepare_with(&config, &hex(b"adi")).unwrap();
        assert_eq!(argv[0], BWRAP);
        assert!(argv
            .windows(2)
            .any(|w| w == ["--unshare-all", "--die-with-parent"]));
        assert!(argv.windows(3).any(|w| w
            == [
                "--ro-bind",
                SERVER.trim_start_matches("/input/").to_string().as_str(),
                SERVER
            ]
            || (w[0] == "--ro-bind" && w[2] == SERVER)));
        assert_eq!(
            &argv[argv.len() - 4..],
            [WORKER, "anisette-worker", "--listen", LISTEN]
        );
        drop(lock);
    }

    #[test]
    fn prepare_refuses_a_tampered_server_and_a_public_state_dir() {
        let dir = tempfile::tempdir().unwrap();
        let config = fixture(dir.path(), &hex(b"server"));
        std::fs::write(dir.path().join("server"), b"tampered").unwrap();
        let error = prepare_with(&config, &hex(b"adi")).unwrap_err().to_string();
        assert!(error.contains("SHA-256 mismatch"), "{error}");

        let config = fixture(dir.path(), &hex(b"server"));
        std::fs::set_permissions(&config.state_dir, std::fs::Permissions::from_mode(0o755))
            .unwrap();
        let error = prepare_with(&config, &hex(b"adi")).unwrap_err().to_string();
        assert!(error.contains("private directory"), "{error}");
    }

    #[test]
    fn prepare_refuses_an_unprovisioned_state_dir() {
        let dir = tempfile::tempdir().unwrap();
        let config = fixture(dir.path(), &hex(b"server"));
        std::fs::remove_file(config.state_dir.join("identity.json")).unwrap();
        let error = prepare_with(&config, &hex(b"adi")).unwrap_err().to_string();
        assert!(
            error.contains("missing provisioned macOS identity"),
            "{error}"
        );
    }
}
