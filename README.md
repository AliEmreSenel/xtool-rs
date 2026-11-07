# xtool

Build, sign, package and deploy iOS apps from Linux. No Xcode, no macOS, no Docker.

`xtool` is a command-line toolchain plus a Rust library (`xkit`). It compiles a
SwiftPM package for `arm64-apple-ios`, assembles a `.app` bundle, writes an
`.ipa`, talks to Apple's developer services for certificates, devices, bundle
identifiers and provisioning profiles, and installs and launches apps on a
physically attached iPhone over usbmuxd.

It is a clean-room Rust port of [Xtool](https://github.com/xtool-org/xtool),
which is written in Swift.

## What works today

| Area | State |
| --- | --- |
| `swift build` for iOS through a Swift SDK | works |
| `Info.plist` generation, `.app` assembly, `.ipa` writing | works |
| Apple ID sign-in (Grand Slam SRP-6a, 2FA by SMS or trusted device) | works |
| App Store Connect API (ES256 JWT) and the legacy portal (anisette) | works |
| Teams, certificates, devices, bundle ids, provisioning profiles | works |
| Device enumeration, pairing, lockdown sessions over TLS | works |
| File transfer (AFC), signed install/uninstall, CoreDevice launch | device verified |
| Personalized developer image mounting, developer-mode status | device verified |
| Debugger attach and local LLDB forwarding | works |
| Mach-O code signing: SuperBlob, code directory, CMS, nested code | works |
| Provisioning on sign: device, certificate, App ID, profile, `XTL-` ids | works |
| App extensions: built, packed into `PlugIns/`, signed under their own ids | works |
| Darwin SDK builder: toolset from the machine's tools, filtered Xcode tree, artifact bundle | works |
| Unpacking Apple's `.xip` installers (`xar` → `pbzx` → LZMA → cpio) | works |

## Requirements

- Linux. Built and tested on Arch Linux.
- A Rust toolchain (workspace edition 2021, `rust-version = 1.85`).
- A Swift toolchain with Swift SDK support (`swift --version`, `swift sdk list`)
  to compile iOS binaries. `xkit` shells out to `swift`; it does not embed a
  compiler.
- `lld` that links Mach-O, found as `ld64.lld` on `PATH`, for the SDK's
  links. The `ld64.lld` beside a Swift toolchain is built for ELF and refuses
  an Apple link; your distribution's is not (Arch, Fedora: `lld`).
  `XTOOL_LLD_MACHO` names a linker directly. `xtool sdk build` assembles its
  toolset from these tools and downloads nothing.
- `usbmuxd` running, listening on `/var/run/usbmuxd`, and your user in the
  group that may open the socket (usually `usbmux`).
- Network access to `gsa.apple.com`, for sign-in and for the built-in anisette
  provider: it provisions this machine once — anonymously, no Apple ID — and
  mints the one-time passwords Grand Slam and the legacy portal ask for. It
  runs Apple's own attestation code (`libstoreservicescore.so` +
  `libCoreADI.so`, from Apple's public download) in-process, fetched on first
  use. `XTOOL_ANISETTE_URL` hands the job to an anisette server instead;
  `XTOOL_ANISETTE_LIBS` names a directory that already holds both libraries.
  Grand Slam's certificate chain is signed with SHA-1, which rustls refuses,
  so it is verified through the system OpenSSL with Apple's public roots added;
  every other connection stays on rustls.

For current Apple ID login on Linux, configure the
[local macOS ADI helper](docs/LOCAL_ANISETTE.md). Apple's service currently
rejects the in-process Android provider during login even though it can still
provision and generate OTPs. The saved helper configuration is shared by login
and signing requests. Accounts without a trusted Apple device use
`xtool auth login --sms`.

No libimobiledevice, no libimobiledevice-glue: the usbmuxd, lockdownd, AFC,
installation_proxy, mobile_image_mounter, misagent and debugserver protocols are
implemented in Rust in `crates/xkit/src/mobdev/`. The only FFI in the port is
the built-in anisette provider, which is Apple's attestation code and exists in
Apple's binaries alone.

## Quick start

```sh
cargo build --release
target/release/xtool --help

# Check the toolchain, SDK, usbmuxd and credentials
target/release/xtool setup

# Sign in (Apple ID with 2FA, or an App Store Connect API key)
target/release/xtool auth login
target/release/xtool auth login --sms  # accounts with SMS verification only
target/release/xtool auth login --key AuthKey_XXXXXXXXXX.p8 --issuer <issuer> --key-id <key-id>

# Build and install the Darwin Swift SDK from an Xcode installer
# (an unpacked Xcode.app works too, and --slim uses less disk space)
target/release/xtool sdk install /path/to/Xcode_26.xip

# New project, build, install, launch
target/release/xtool new Hello
cd Hello
target/release/xtool dev build --ipa
target/release/xtool devices
target/release/xtool install xtool/Hello.ipa
target/release/xtool launch com.example.Hello
```

## Commands

```
xtool setup                       check toolchain, SDK, usbmuxd, credentials
xtool install-links [--remove]    put the Xcode tool names on PATH beside xtool
xtool auth login|logout|status    Apple ID, or an App Store Connect API key
xtool sdk install|update|remove|build|status|list
                                  build and manage the Darwin Swift SDK
xtool new [name]                  create a SwiftPM iOS project
xtool dev build|run|build-server  build (and package) / build+install / editor build server
xtool dev generate-xcode-project  write the Xcode project an editor opens
xtool project list|info|build [path]   read and build a real .xcodeproj
xtool xcodebuild -project <proj> [-scheme <s>] <action>
                                  build an .xcodeproj, as xcodebuild
xtool xcrun [-sdk <sdk>] [--find <tool>] <tool> [args…]
                                  run an Xcode tool by name, as xcrun
xtool devices [--usb|--network] [--no-wait]
xtool install <path.ipa|.app>     upload through AFC and install
xtool uninstall <bundleID>
xtool launch <bundleID> [args…]   launch through CoreDevice on iOS 17+
xtool debug attach <pid>         read ARM64 registers and detach
xtool debug server --launch <bundleID> [--port 12345]
xtool debug server --attach <pid> [--port 12345]
xtool ds teams|certificates|identifiers|devices|register|profiles|anisette
xtool ddi status|mount|mount-personalized|unmount
xtool profile list|install|remove provisioning profiles on the device
xtool unpair [--udid <udid>]      forget this computer's pairing record
```

Like upstream, `xtool auth`, `xtool sdk` and `xtool dev` run `login`, `install`
and `run` when the subcommand is left off.

`cargo install` installs the single `xtool` binary, and `xtool install-links`
puts the Xcode tools xtool implements on `PATH` as links beside it —
`xcodebuild`, `actool`, `metal`, `metallib`, `ibtool`, `mig`, `xcstringstool`,
`xcrun`, `xcode-select`, `sw_vers`, `plistbuddy` — each answering the way
`xtool <tool>` does, so a build script that runs
`xcodebuild -project App.xcodeproj` runs xtool's build.
`xcrun` carries `-sdk`, `--find`, the SDK answers and the tool run: `xcrun
-sdk iphoneos actool …` compiles, `xcrun --find xcodebuild` answers the link
beside it — a path a script can run — and a tool xtool does not implement —
`clang`, `swiftc`,
`libtool` — is resolved beside the Swift driver and run there, so a script that
builds with `xcrun clang` and `$(xcrun --show-sdk-path --sdk iphoneos)` builds
here too. clang runs carry the toolchain's defaults: the `-sdk` named becomes
clang's `-target` and `-isysroot`, with the SDK's own linker at the link, so
`xcrun clang -dynamiclib` writes a Mach-O slice, not a host binary.

`xcode-select` is available both as a standalone command and as
`xtool xcode-select`. It accepts `-p`/`--print-path`, `-s`/`--switch <path>`,
`-r`/`--reset`, and help/version queries. A path may name an `Xcode.app`,
a Darwin SDK bundle, or its developer directory. Selection is saved per user
in `$XTOOL_HOME/developer-directory.json`; `DEVELOPER_DIR` takes precedence.
Reset removes that saved selection, restoring the installed Darwin SDK default.
`--install` directs callers to `xtool sdk install <Xcode.xip>`.

The selected tree supplies SDK roots for `xcrun` and Xcode-project builds;
build scripts receive the same `DEVELOPER_DIR` and `xcode-select` command.
The Linux cross-toolset and runtime overlays still come from the installed
Darwin Swift SDK. SwiftPM's SDK registration and SDK version pool remain
managed by `xtool sdk`.

`sw_vers` and `xtool sw_vers` report the host's product name, version and
build using the familiar no-argument output or `-productName`,
`-productVersion`, `-buildVersion` and `-productVersionExtra`. On macOS these
come from the system's `SystemVersion.plist`. On Linux, the name/version come
from `os-release`, with `BUILD_ID` or the kernel release providing the build.
Rolling releases can use `BUILD_ID` as their version. Set
`XTOOL_SYSTEM_VERSION_PLIST=/path/to/SystemVersion.plist` to explicitly provide
Apple-style metadata to compatibility scripts. Target SDK versions are not
reported as host OS versions. Both host commands are available on build-script
`PATH` and through `xcrun`.

`dev build` writes `./xtool/<Product>.app`, and `--ipa` writes
`./xtool/<Product>.ipa` beside it, matching upstream's layout. `dev run` zips to
a scratch file that the install consumes, so nothing extra lands in the project.
`dev generate-xcode-project` writes the project an editor opens: the plan's
products get one target each, with the schema's `xtool:` ids, under
`xtool/.xtool-tmp`, and the `.xcworkspace` lands beside the package. Object ids
come from XcodeProj's reference generator, so the same plan writes the same
bytes. It is an editor's view of the plan, not a build recipe: the build stays
SwiftPM's.

`project` reads the other direction: a `.xcodeproj` written by Xcode, from its
OpenStep-format `project.pbxproj`. `project list` prints the project's targets,
configurations and schemes; `project info` prints one target's build settings
as a build would see them — the project settings, the configuration's xcconfig
and the target's own settings merged in that order, `$(inherited)` pulling each
layer into the one above it, `$(VAR)` expanded against the result. Targets,
phases, build files and file references are walked the way Xcode walks them, so
`SOURCE_ROOT`, `SDKROOT` and group-relative paths resolve to real files.

`project build` compiles and links the app target and assembles its `.app`:
clang compiles the C-family sources, swiftc compiles every Swift source as one
module and links the binary together with those objects and the target's
frameworks, and the bundle carries the project's own Info.plist (its `$(VAR)`
settings expanded), its resources and its entitlements. `--sign` provisions and
signs the bundle and `--install` puts it on a device, as `dev` does for SwiftPM
projects.

A CocoaPods project opens as the workspace it is built as: `project build
App.xcworkspace`, and `xcodebuild -workspace App.xcworkspace -scheme App`,
build the app project the scheme names, and the `Pods` project the workspace
lists beside it opens with the build — its pods compile as the app's
dependencies, and the app's `Pods-App` xcconfig reaches the build as the
project's own settings.

See [device signing and debugging](docs/DEVICE_WORKFLOW.md) for the verified
iOS device workflow, developer profile trust, personalized image assets and
LLDB connection commands.

Three Xcode build tools have no Linux equivalent, so a bundle that needs them
hears it as a build warning, never as a silent gap: an asset catalog is not
compiled (there is no `actool`; the app icon is extracted as a PNG), a
storyboard or XIB is not compiled (there is no `ibtool`), and `.metal` sources
are not compiled.

Project settings come from `xtool.yml` in the working directory (`version`,
`orgID`/`orgId`, `bundleID`/`bundleId`, `product`, `iconPath`, `resources`,
`extensions`, `skipLSP`); the bundle id defaults to `<orgID>.<product>`.
Each `extensions` entry names a SwiftPM product, its own Info.plist and entitlements file;
the extension is built, packed as `PlugIns/<name>.appex`, and signed with its own id.

SwiftPM has no iOS app product type, so a project declares its app as a
*library* product — that is what `xtool new` scaffolds. `dev build` generates a
throwaway package at `xtool/.xtool-tmp` whose single executable target links the
app library (its only source is an empty C file; the `@main` struct comes from
the library), builds it with `--scratch-path .build`, and packs the resulting
`<Product>-App` binary as `<Product>`.

Device commands select a device with `-u/--udid`, or by connection type with
`--usb` / `--network` / `--all`.

## Editors

`dev build` writes the config sourcekit-lsp needs to resolve an iOS build, and
removes the one it does not: `.bsp/xtool.json`, which launches
`xtool dev build-server`, on Swift 6.4 and later, or `.sourcekit-lsp/config.json`
naming the Swift SDK on older toolchains. A file you wrote yourself is never
touched, and `skipLSP: true` in `xtool.yml` turns this off.

## Configuration

| Variable | Default | Meaning |
| --- | --- | --- |
| `XTOOL_HOME` | `$XDG_CONFIG_HOME/xtool` | auth token, signing identities |
| `XTOOL_CACHE` | `$XDG_CACHE_HOME/xtool` | downloads and build artefacts |
| `XTOOL_LOCKDOWN_DIR` | `/var/lib/lockdown` | pairing records (`<UDID>.plist`) |
| `XTOOL_USBMUXD_SOCKET` | `/var/run/usbmuxd` | usbmuxd control socket |
| `XTOOL_ANISETTE_URL` | unset: minted in-process | anisette server to delegate to |
| `XTOOL_ANISETTE_COMMAND` | `$XTOOL_HOME/anisette.json`, then built-in | absolute executable providing local header JSON |
| `XTOOL_ANISETTE_LIBS` | cached from Apple | directory already holding both attestation natives |
| `XTOOL_CLIENT_INFO` / `XTOOL_USER_AGENT` / `XTOOL_DEVICE_ID` | the built-in machine identity | `X-MMe-Client-Info` / `User-Agent` / `X-Mme-Device-Id` |
| `XTOOL_SWIFT` | `swift` on `PATH` | the Swift driver to run |
| `XTOOL_LLD_MACHO` | `ld64.lld` on `PATH`, probed | the Mach-O linker the SDK's toolset links with |
| `RUST_LOG` | `warn,xtool=info` | log filter |

Pairing records are written in the format usbmuxd and libimobiledevice use, so
a device paired by `xtool` is usable by other tools and vice versa.

## Status: what is not implemented

- **Provisioning on an Xcode session.** Signing provisions (certificate, App ID,
  capabilities, profile) when an App Store Connect API key is in use. The legacy
  `developerservices2` endpoint that an Xcode session authenticates to answers
  reads only, so provisioning there reports that a key is required.
- **App-group entities.** The capabilities an app's entitlements ask for are
  registered on its App ID, as upstream does. Creating the app-group *entities*
  themselves and attaching them to the App ID goes through the legacy
  `addApplicationGroup`/`assignApplicationGroupToAppId` actions, which upstream
  only reaches with an Xcode session and which this port's session client cannot
  write to. App groups are signed as the project declares them, and a personal
  team is held to one group, as upstream requires.
- **Personalized developer disk images (iOS 17+)**. Only the classic
  `LookupImage`/`ReceiveBytes`/`MountImage` flow is implemented; the
  request-based TSS personalised flow is not — and it is not in the original
  either. Upstream's `DDIMounter` is wrapped whole in `#if false`, is
  referenced by no other file, and its Linux branch is
  `fatalError("DDIMounter does not yet work on Linux")`, so upstream mounts no
  disk image on Linux at all; the flow implemented here is the one upstream
  never ships working.
- No simulator support (upstream's simulator path is macOS-only). The syslog and
  notification relays upstream declares as services are never used by its code,
  and its heartbeat runs only when the *host* is iOS, so a Linux host has no
  parity gap in any of the three.

Upstream's groups take `list` as a default subcommand (`ds devices list`), and
`auth login` takes `--mode key|password`; both work here, with `--key` selecting
key mode when `--mode` is absent.

Commands upstream has that this port does not: none. Commands this port has that
upstream does not: `ddi status|mount|unmount`, `profile
list|install|remove`, `unpair`, `ds register` — the device work upstream does
internally during an install is exposed as commands here.

## Layout

```
crates/xkit/   the library
  gs/          Grand Slam (Apple ID): SRP-6a, 2FA, app tokens
  gs/anisette/ the built-in provider: an ELF loader for Apple's attestation
               natives, the ADI entry points, the provisioning handshake
  ds/          developer services: ES256 JWT, modern + legacy portals
  model.rs     certificates, keypairs, .mobileprovision
  pack.rs      xtool.yml, Info.plist, .app assembly, .ipa, builder package
  xcodeproject.rs  the .xcodeproj/.xcworkspace an editor opens
  openstep.rs    the plain-text plist format pbxproj files are written in
  pbxproj.rs     reading a real .xcodeproj: targets, phases, files, settings
  toolchain.rs Swift toolchain discovery and cross-compilation
  sdk.rs       the Darwin Swift SDK: toolset, Xcode layout, artifact bundle
  macho.rs     Mach-O images: load commands, code signatures

  lsp.rs       the build-server config editors read
  sign.rs      profile/identity selection, signing a bundle
  provision.rs issuing the certificate, App ID and profile a bundle needs
  mobdev/      usbmuxd, lockdownd, pairing, AFC, installation, DDI, misagent,
               debugserver (GDB remote serial protocol)
crates/xtool/  the CLI
```

`mobdev` is fully synchronous; the CLI runs it inside
`tokio::task::spawn_blocking`, so the library has no async dependency.

## Development

```sh
cargo build
cargo clippy --workspace --all-targets
cargo test
```

The tests need no device, no network and no Apple account: they cover the
SRP-6a handshake against a reference server built from the same primitives, JWT
signing and verification, the lockdownd plist framing, the pairing certificate
chain, `.app`/`.ipa` assembly, Mach-O signature detection, provisioning
serial-number matching, the project layout the build depends on — which
product is the app, its deployment target, the generated builder package and the
editor's build-server config — and a whole SDK build over a fake Xcode tree,
its toolset assembled from the machine's own tools. The anisette
provider has `#[ignore]`d tests that go further: they load Apple's real
attestation library, recognise a provisioning record the reference tool made,
and — against Apple — provision a machine and mint rotating passwords.

## Acknowledgements

- [xtool-org/xtool](https://github.com/xtool-org/xtool) — the Swift original,
  MIT licensed, which this project ports.
- The [libimobiledevice](https://libimobiledevice.org) project, whose C sources
  document the usbmuxd, lockdownd, AFC, installation_proxy,
  mobile_image_mounter, misagent and debugserver wire protocols implemented
  here.
- RFC 5054 (SRP-6a) and Apple's Grand Slam protocol as documented in public
  reverse-engineering work.

## License

GPL-3.0-or-later — see [LICENSE](LICENSE) and [NOTICE.md](NOTICE.md).
