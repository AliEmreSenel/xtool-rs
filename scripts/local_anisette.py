#!/usr/bin/python3
"""Mint local headers with a reviewed ADI server in an offline Linux sandbox.

The outer wrapper verifies the supplied executables. The sandbox sees only
read-only system/program files and one writable provisioning directory. It has
its own PID/network namespaces, no home directory, no inherited environment,
and no agent sockets. Only header JSON crosses stdout; no account credentials
are accepted. Initial anonymous provisioning must already have been completed.
"""

import argparse
import fcntl
import hashlib
import json
import os
from pathlib import Path
import stat
import subprocess
import sys
import time
import urllib.error
import urllib.request

ADI_SHA256 = "4b6b320f08edcf5d65ed1141399b76a8d9323fee2045c577c5d2f30f35a5dae1"


def verify(path, expected):
    path = Path(path).resolve(strict=True)
    with path.open("rb") as stream:
        actual = hashlib.file_digest(stream, "sha256").hexdigest()
    if actual != expected:
        raise ValueError(f"SHA-256 mismatch for {path.name}; review the new build first")
    return str(path)


def worker():
    assert not Path("/home").exists()
    assert not Path("/run/user").exists()
    process = subprocess.Popen(
        ["/input/server", "--backend", "macos", "--binary", "/input/adid",
         "--state-dir", "/state", "--listen", "127.0.0.1:16969"],
        stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
        stderr=subprocess.PIPE, env={},
    )
    try:
        deadline = time.monotonic() + 15
        while True:
            if process.poll() is not None:
                raise RuntimeError(process.stderr.read(4096).decode(errors="replace").strip())
            try:
                with urllib.request.urlopen("http://127.0.0.1:16969/v3/client_info", timeout=1) as response:
                    response.read(4096)
                break
            except urllib.error.HTTPError as error:
                raise RuntimeError(f"local provider returned HTTP {error.code}") from error
            except OSError:
                if time.monotonic() >= deadline:
                    raise RuntimeError("local provider did not start within 15 seconds")
                time.sleep(0.1)
        # OTP generation is slower than readiness; request it exactly once.
        with urllib.request.urlopen("http://127.0.0.1:16969/", timeout=10) as response:
            raw = response.read(1024 * 1024 + 1)
        if len(raw) > 1024 * 1024:
            raise ValueError("local provider returned too much data")
        headers = json.loads(raw)
        if not isinstance(headers, dict) or not headers.get("X-Apple-I-MD"):
            raise ValueError("local provider returned no OTP")
        print(json.dumps(headers))
    finally:
        process.terminate()
        try:
            process.wait(timeout=3)
        except subprocess.TimeoutExpired:
            process.kill()
            process.wait()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--worker", action="store_true", help=argparse.SUPPRESS)
    parser.add_argument("--server")
    parser.add_argument("--server-sha256")
    parser.add_argument("--binary")
    parser.add_argument("--state-dir")
    args = parser.parse_args()
    if args.worker:
        worker()
        return
    if not all((args.server, args.server_sha256, args.binary, args.state_dir)):
        parser.error("--server, --server-sha256, --binary and --state-dir are required")
    server = verify(args.server, args.server_sha256)
    binary = verify(args.binary, ADI_SHA256)
    state = Path(args.state_dir)
    metadata = state.lstat()
    if (not stat.S_ISDIR(metadata.st_mode) or metadata.st_uid != os.getuid()
            or stat.S_IMODE(metadata.st_mode) & 0o077):
        raise ValueError("state must be a private directory owned by this user")
    state = state.resolve(strict=True)
    if not (state / "identity.json").is_file():
        raise ValueError("missing provisioned macOS identity; offline mode cannot provision")
    lock_fd = os.open(state / "xtool-helper.lock",
                      os.O_CREAT | os.O_RDWR | os.O_CLOEXEC | os.O_NOFOLLOW, 0o600)
    with os.fdopen(lock_fd, "w") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        command = [
            "/usr/bin/bwrap", "--unshare-all", "--die-with-parent", "--new-session",
            "--cap-drop", "ALL", "--ro-bind", "/usr", "/usr",
            "--symlink", "usr/lib", "/lib", "--symlink", "usr/lib64", "/lib64",
            "--proc", "/proc", "--dev", "/dev", "--tmpfs", "/tmp",
            "--dir", "/input", "--ro-bind", server, "/input/server",
            "--ro-bind", binary, "/input/adid",
            "--ro-bind", str(Path(__file__).resolve()), "/input/helper.py",
            "--bind", str(state), "/state", "--clearenv",
            "--setenv", "PATH", "/usr/bin", "--setenv", "HOME", "/nonexistent",
            "--chdir", "/", "/usr/bin/python3", "-I", "-S",
            "/input/helper.py", "--worker",
        ]
        # No fallback: if namespaces or mounts fail, no ADI process runs.
        result = subprocess.run(command, env={}, stdin=subprocess.DEVNULL, timeout=25)
        if result.returncode:
            raise RuntimeError(f"anisette sandbox failed with status {result.returncode}")


if __name__ == "__main__":
    try:
        main()
    except (OSError, ValueError, RuntimeError, subprocess.TimeoutExpired) as error:
        print(f"local anisette: {error}", file=sys.stderr)
        sys.exit(1)
