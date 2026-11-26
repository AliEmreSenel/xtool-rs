# Local anisette on Linux

Apple rejects the identity class an in-process Linux provider can provision:
Grand Slam login with those account tokens returns HTTP 503. xtool therefore
never mints attestation headers in-process. The local provider is a reviewed
ADI server driving the supported Apple-signed `adid` binary, run by xtool
itself inside a Bubblewrap sandbox. It requires Bubblewrap, a reviewed server
build, the supported Apple-signed `adid` binary, and an existing provisioned
identity.

xtool does not ship, download or build either of them. Build the server from
source as described below rather than using a prebuilt image that bundles
Apple binaries, and take `adid` only from a macOS installation you are
licensed to use. Running Apple software outside the terms of its license is
your responsibility; see [Legal](../README.md#legal).

The sandbox (`xkit::gs::anisette::helper`) gives the server a new user, PID
and network namespace. It mounts system files and executables read-only and
makes only the device-state directory writable; the sandboxed worker is xtool
itself (`xtool anisette-worker`, a hidden subcommand), bound read-only. The
user's home, SSH/GPG/session sockets and environment are absent. The
namespace has no internet access. xtool checks the server's configured
SHA-256 and the pinned Apple binary SHA-256 before execution. Sandbox
failure is an error; there is no fallback to an unconfined process. Headers
are generated on demand, without a background service or a host-visible
listener.

## Configuration

Store the pins in `$XTOOL_HOME/anisette.json` (by default,
`~/.config/xtool/anisette.json`) as a `local` block:

```json
{
  "local": {
    "server": "/absolute/path/to/reviewed/anisette-server",
    "server_sha256": "SHA256_OF_THE_REVIEWED_EXECUTABLE",
    "binary": "/absolute/path/to/adid.x86_64",
    "state_dir": "/absolute/path/to/private/provisioned/state"
  }
}
```

The state directory must be owned by the user with mode 0700. Its existing
`identity.json` holds device provisioning, not an Apple Account password.
The sandbox cannot provision an absent identity while offline. Initial
anonymous provisioning must be done separately with a reviewed provider in
an isolated environment that has network access to Apple. Do not copy an
Android provisioning record into the macOS provider.

The reviewed backend is
[anisette-server-rs at 6a4b0fbb9e83e43e1011aa636b73c06050ede14d](https://github.com/fdkevin0/anisette-server-rs/tree/6a4b0fbb9e83e43e1011aa636b73c06050ede14d).
It is a separate executable under GPL-2.0-only, never linked into xtool — the
sandbox runs it as its own process. Its supported guest hash is
`4b6b320f08edcf5d65ed1141399b76a8d9323fee2045c577c5d2f30f35a5dae1`. For the
binary used in this session, OpenSSL verified the code-signing CMS against
Apple's bundled root; all 887 code pages and signed requirements and
entitlements matched. Matching a checksum alone is not provenance validation.

To (re)build the server, check out the pinned commit and build it with the
toolchain the repository's `rust-toolchain.toml` pins:

```sh
git clone https://github.com/fdkevin0/anisette-server-rs && cd anisette-server-rs
git checkout 6a4b0fbb9e83e43e1011aa636b73c06050ede14d
cargo build
sha256sum target/debug/anisette-server
```

Put the printed digest in `server_sha256`. The digest is specific to the
build (debug info embeds the build path), so rebuilds that move the tree
need the new digest; source and Cargo build hooks must be reviewed before
building another version.

`xtool` reads `local` from the JSON file. A `command` in the same file (an
absolute argv) is invoked instead when present, without a shell, inherited
environment, or stdin; its output must be one JSON object containing the
anisette headers and its matching `User-Agent`, `X-MMe-Client-Info`, device
ID, local user ID and timestamp. An incomplete identity is rejected. stdout
is bounded to 1 MiB and execution to 30 seconds. A provider receives no
Apple Account name, password, session token, or verification code from xtool.

`XTOOL_ANISETTE_COMMAND=/absolute/program` overrides the saved file for a
single executable without arguments. `XTOOL_ANISETTE_URL` takes precedence
over all of it: a running server answers instead of the sandbox.

The configuration is read by authentication and developer services,
including signing and provisioning. Retain the same state directory for the
session's lifetime. Changing provider or device state requires a new login.
Successful login saves the Xcode application token with mode 0600 before
team discovery, so a later portal error does not discard authentication.

Once configured, no `XTOOL_ANISETTE_URL` export or separate server startup is
needed.
