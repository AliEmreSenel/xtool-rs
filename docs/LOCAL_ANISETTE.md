# Local anisette on Linux

Apple currently rejects the Android identity used by the in-process provider
for Grand Slam login. Provisioning and OTP generation alone can succeed while
login returns HTTP 503. A local macOS ADI provider works through the command
interface below. It requires Python 3.11+, Bubblewrap, a reviewed server build,
the supported Apple-signed `adid` binary, and an existing provisioned identity.

`scripts/local_anisette.py` runs the server inside a new user, PID and network
namespace. It mounts system files and executables read-only and makes only
the device-state directory writable. The user's home, SSH/GPG/session sockets
and environment are absent. The namespace has no internet access. The wrapper
checks the server's configured SHA-256 and the pinned Apple binary SHA-256
before execution. Sandbox failure is an error; there is no fallback to an
unconfined process. Headers are generated on demand, without a background
service or a host-visible listener.

## Configuration

Store the exact command as JSON in `$XTOOL_HOME/anisette.json` (by default,
`~/.config/xtool/anisette.json`):

```json
{
  "command": [
    "/usr/bin/python3", "-I", "-S", "/absolute/path/to/xtool/scripts/local_anisette.py",
    "--server", "/absolute/path/to/reviewed/anisette-server",
    "--server-sha256", "SHA256_OF_THE_REVIEWED_EXECUTABLE",
    "--binary", "/absolute/path/to/adid.x86_64",
    "--state-dir", "/absolute/path/to/private/provisioned/state"
  ]
}
```

The state directory must be owned by the user with mode 0700. Its existing
`identity.json` holds device provisioning, not an Apple Account password.
The wrapper cannot provision an absent identity while offline. Initial
anonymous provisioning must be done separately with a reviewed provider in
an isolated environment that has network access to Apple. Do not copy an
Android provisioning record into the macOS provider.

The reviewed backend is
[anisette-server-rs at 6a4b0fbb9e83e43e1011aa636b73c06050ede14d](https://github.com/fdkevin0/anisette-server-rs/tree/6a4b0fbb9e83e43e1011aa636b73c06050ede14d).
It is a separate GPL executable, not linked into xtool. Its supported guest
hash is `4b6b320f08edcf5d65ed1141399b76a8d9323fee2045c577c5d2f30f35a5dae1`.
For the binary used in this session, OpenSSL verified the code-signing CMS
against Apple's bundled root; all 887 code pages and signed requirements and
entitlements matched. Matching a checksum alone is not provenance validation.
Source and Cargo build hooks must be reviewed before building another version;
an executable hash is specific to that build.

`xtool` invokes the configured argv directly, without a shell, inherited
environment, or stdin. Output must be one JSON object containing the anisette
headers and its matching `User-Agent`, `X-MMe-Client-Info`, device ID, local
user ID and timestamp. An incomplete identity is rejected. stdout is bounded
to 1 MiB and execution to 30 seconds. A helper receives no Apple Account name,
password, session token, or verification code from xtool.

`XTOOL_ANISETTE_COMMAND=/absolute/program` overrides the saved command for a
single executable without arguments. `XTOOL_ANISETTE_URL` takes precedence
over both command settings and deliberately selects an HTTP provider instead.

## Login and signing

```sh
xtool ds anisette
xtool auth login --username you@example.com --sms
xtool auth status
xtool ds teams
```

`--sms` reads the account's trusted phone numbers from Apple's auth page,
retains that page's session cookies, and uses the JSON SMS request and
validation endpoints with the selected numeric phone ID. HTML landing pages
and JSON service errors are rejected even when HTTP status is 200.
Omit it for trusted-device verification. Password and verification
prompts are masked. `ds anisette` prints attestation values for diagnostics;
keep its output private.

The command configuration is read by authentication and developer services,
including signing and provisioning. Retain the same state directory for the
session's lifetime. Changing provider or device state requires a new login.
Successful login saves the Xcode application token with mode 0600 before
team discovery, so a later portal error does not discard authentication.

Once configured, no `XTOOL_ANISETTE_URL` export or separate server startup is
needed.
