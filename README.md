# xtool-rs

An unofficial, experimental, Linux-first toolkit for building, signing, packaging
and deploying iOS apps. This repository contains the `xtool` CLI and the `xkit`
Rust library, ported from the Swift [xtool](https://github.com/xtool-org/xtool)
project. It is not affiliated with the xtool project or with Apple; see
[Legal](#legal).

The main target is `arm64-apple-ios` on a physical device. There are SwiftPM and
Xcode-project build paths, Rust implementations of several Apple resource tools,
and device communication through usbmuxd. This is a work in progress, with
compatibility established for specific projects and devices rather than all of
Xcode's behavior.

## AI disclosure

This project is developed with AI assistance, including code, tests and
documentation. AI-generated output is part of the implementation. Passing tests
and successful builds establish only the behavior they exercise; they do not
establish complete compatibility with Apple's tools or protocols. The validation
notes linked below describe the device checks and the gaps found so far.

## Current state (2026-11-07)

| Area | Implemented scope and evidence |
| --- | --- |
| SwiftPM apps | Build with a Linux Swift toolchain and a Darwin Swift SDK; assemble `.app` bundles and `.ipa` archives, including resources, frameworks and app extensions. |
| Xcode projects | Read `.xcodeproj` and `.xcworkspace` files, expand build settings and xcconfigs, build target dependencies, compile Swift/C-family sources, and run script phases. CocoaPods workspace support is present; compatibility depends on the project and its tools. |
| Signing and provisioning | Mach-O signing, nested code, entitlements, development certificates, device registration, App IDs, capabilities and profiles. A personal-team build/sign/install workflow is recorded in [device validation](docs/DEVICE_WORKFLOW.md). Apple account and team restrictions still apply. |
| Authentication | Apple Account login with trusted-device or SMS 2FA, plus App Store Connect API keys. Account login needs a separately configured anisette provider; see below. |
| Physical devices | Enumeration, pairing, file transfer, app listing, installation, uninstall, launch, console capture, logs and crash-report commands. The recorded end-to-end validation used a USB iPhone 13 running iOS 27.0. |
| Developer images and debugging | Classic and personalized image mounting, CoreDevice launch, register reads, LLDB forwarding and system-symbol downloads. Fresh [device checks](docs/DEBUGGER_VALIDATION.md) passed source breakpoints, stepping, variables, registers, backtraces and C expressions; Swift expressions failed on the tested setup. |
| SDK management | Extract an Xcode `.xip` or use an unpacked `Xcode.app`, construct and install a Darwin Swift SDK using the host's tools, and import/select platform SDK versions, including older Xcodes' `.dmg` images. Only the files used are read out of Xcode; no copy of Xcode is kept. The developer images an Xcode carries are stored with it and mounted on a device when a command needs them. |
| Older devices | Build C and Objective-C apps for armv7 devices back to iOS 5 (the iPad 1) against an SDK imported from an older Xcode, linked by Apple's ld64, which `xtool sdk ld64` builds locally, and signed with SHA-1 code directories. Devices before iOS 17 are reached through lockdownd, with the classic developer images of the Xcode their SDK came from. Checked on a current device and in tests, not yet on an iOS 5 device. See [older devices](docs/OLDER_DEVICES.md). |
| Asset catalogs | Write `Assets.car`, generate app icons, including primary and alternate icons from Icon Composer `.icon` files, and publish PNG resources as a runtime compatibility path. SpriteKit image loading was device-tested; file-backed catalog lookup remains incomplete. See [resource validation](docs/RESOURCE_VALIDATION.md). |
| Storyboards and XIBs | Emit `.storyboardc` and `.nib` files with UIKit object graphs. Startup, layout, controls, segues and light/dark appearance were checked on one UIKit app. See [storyboard validation](docs/STORYBOARD_VALIDATION.md). |
| Metal | Compile a subset of Metal Shading Language to AIR and package `.metallib` archives. Format tests and a build integration test exist; full compiler and GPU runtime compatibility are not established. |
| Build-script tools | Compatibility commands for `xcodebuild`, `xcrun`, `xcode-select`, `sw_vers`, `plistbuddy`, `mig` and resource tools. These implement selected behavior, not the entire Apple command surface. |

## Known limits

- **Xcode compatibility is partial.** The `xcodebuild` frontend supports building,
  cleaning, listing, showing settings and an `archive` action that writes an IPA.
  It does not produce a full Xcode `.xcarchive` or implement Xcode's test/export
  workflow. Command-line build-setting overrides such as `SETTING=value` are
  rejected.
- **No simulator runtime on Linux.** The Xcode-project frontend builds arm64
  iPhoneOS targets. Importing a simulator or macOS SDK does not provide a runtime
  or establish a supported build-and-run workflow for those platforms.
- **SwiftPM app metadata has limits.** `dev build` generates the main app's
  Info.plist; the schema's `infoPath` is currently used for generated editor
  projects, not to replace that build output. Extensions read their own plist,
  and the Xcode-project build path reads the project's plist.
- **Resource compiler coverage is limited.** Asset catalogs currently export
  default-appearance PNGs because UIKit's file-backed lookup of the generated
  catalog still has interoperability problems. Dynamic image appearances,
  texture atlases, non-PNG image formats and other rendition types are not
  established by the existing validation. An Icon Composer `.icon` is compiled
  into the store as Xcode 26 compiles it (its layers, colours, gradients, and
  per appearance a layer stack and its groups), from which iOS 26 draws the
  icon's glass and its dark, tinted and clear looks; this has not yet been
  checked on a device. The files and the 1024-pixel image for earlier systems
  are xtool's own flattening of the default appearance, with an approximation
  of the glass, not Apple's rendering.
  Storyboard validation covers the classes and properties exercised by the
  documented app.
- **Metal is experimental.** Unsupported language constructs fail compilation.
  The archive writer still uses SHA-256 in place of Apple's unresolved module
  hash and does not implement the complete name-pool serialization or fat
  per-GPU-family archives. Producing a file is not evidence that a device's GPU
  accepts every generated shader.
- **Apple services are external dependencies.** Login, provisioning and device
  services use behavior that can change independently of this repository.
  Anisette setup is separate, and free-team capabilities and installation limits
  are enforced by Apple.
- **Debugging depends on the host LLDB and device state.** Developer Mode, profile
  trust and a matching mounted developer image are prerequisites. The documented
  Linux LLDB setup has version-specific workarounds; downloading system symbols
  requires many gigabytes. In the latest check, Swift expressions failed with
  SDK/standard-library errors, although source debugging and C expressions
  worked. `profile list` also failed with a `misagent` rejection. See the
  [latest results](docs/DEBUGGER_VALIDATION.md) and [device guide](docs/DEVICE_WORKFLOW.md).

## Requirements

For building the Rust CLI:

- Linux; development and device validation have been done on Arch Linux.
- A current stable Rust toolchain with Cargo.
- A host C build toolchain, OpenSSL development libraries and `pkg-config` for
  the Rust OpenSSL dependency.

For compiling iOS apps:

- A Linux Swift toolchain with Swift SDK support (`swift sdk list`), including
  `swiftc`, clang and LLVM archive tools. xtool invokes these compilers.
- A Mach-O-capable `ld64.lld`, normally supplied by your distribution's `lld`
  package. The SDK builder probes the linker; set `XTOOL_LLD_MACHO` to choose one
  explicitly if the toolchain's bundled linker is unsuitable.
- Your own Apple Xcode `.xip` or unpacked `Xcode.app`, providing the SDK headers,
  frameworks and runtime libraries. SDK construction uses local inputs and
  host tools; it does not download Xcode or a compiler toolchain. Allow ample
  disk space for extraction and the SDK bundle.

For signing and device work:

- An Apple Account or an appropriate App Store Connect API key. API-key mode
  requires paid Developer Program access and suitable permissions.
- For Apple Account authentication, an anisette provider configured as described
  in [local anisette setup](docs/LOCAL_ANISETTE.md). The local option requires
  Bubblewrap, an ADI server you build yourself, the supported Apple-signed
  `adid` binary and an already provisioned identity. xtool ships neither the
  server nor any Apple binary, and does **not** include an in-process anisette
  provider. External servers and command providers are also supported.
- `usbmuxd`, permission to access its socket and pairing-record directory, and a
  paired device. Launch/debugging on modern iOS additionally needs Developer
  Mode, developer-profile trust and a personalized developer image. The Rust
  device protocol implementation talks to usbmuxd directly and links no
  third-party device library.

## Build and setup

```sh
cargo build --release --locked
./target/release/xtool --help

# Optional: install the CLI from this checkout so the commands below are on PATH.
cargo install --path crates/xtool --locked

# Check the host toolchain, SDK, usbmuxd and saved credentials.
xtool setup

# Build and install the Darwin Swift SDK from your Xcode archive.
xtool sdk install /path/to/Xcode.xip
# Alternatively: xtool sdk install /path/to/Xcode.app
# Only the files the SDK uses are read out of Xcode, and the developer
# images it carries are stored; devices get theirs mounted as needed.

# Add other Xcodes' SDKs beside it: a .xip, an Xcode.app, or an older
# Xcode's .dmg (4.3 to 8 shipped as disk images). `sdk list` shows them.
xtool sdk import /path/to/Xcode_4.6.3.dmg --sdk iphoneos
xtool sdk list

# Configure anisette first for Apple Account login; see docs/LOCAL_ANISETTE.md.
xtool auth login
# For SMS-only verification: xtool auth login --sms

# Or use an App Store Connect API key instead of an account login:
# xtool auth login --key /path/to/AuthKey.p8 --issuer ISSUER_ID --key-id KEY_ID

xtool devices --no-wait
xtool ddi status
```

A setup diagnostic is not a complete device readiness check. If no developer
image is mounted, follow [the developer-image instructions](docs/DEVICE_WORKFLOW.md#developer-image)
before launch or debugging. The image assets are separate from the SDK install.

## Build an app

For a new SwiftPM project:

```sh
xtool new Hello
cd Hello
xtool dev build --ipa        # Build and package; no development signing requested.
xtool dev run                # Build, sign as needed, and install on a device.
```

`dev run` installs the app; launch it separately. SwiftPM app scaffolds declare a
library product, which xtool links into a generated executable package.
`dev build` writes `xtool/Hello.app`; `--ipa` also writes `xtool/Hello.ipa`.
Use `xtool dev build --sign --ipa` to request a development-signed archive.

For an existing Xcode project or workspace:

```sh
xtool project list /path/to/App.xcodeproj
xtool project info /path/to/App.xcodeproj
xtool project build /path/to/App.xcodeproj --configuration Debug --sign --ipa --install

# Workspace selection follows the named scheme.
xtool xcodebuild -workspace /path/to/App.xcworkspace -scheme App build
```

A build into an `--out` directory a build already wrote runs only the steps
whose inputs changed, as Xcode's incremental build does: a compile, link, asset
catalog, interface or script phase whose command and inputs are as they were,
and whose outputs are there, is skipped. `--clean` runs every step again.
Swift compiles file by file, as Xcode's Debug builds do, unless the target sets
`SWIFT_COMPILATION_MODE = wholemodule`: an edit compiles again the files it
reaches, and a module whose interface it left alone does not rebuild the
targets that import it.

Inspect the installed bundle identifier before launching:

```sh
xtool apps
xtool launch INSTALLED_BUNDLE_ID
# Capture startup stdout/stderr instead:
xtool launch --console INSTALLED_BUNDLE_ID
```

Personal-team provisioning can rewrite the identifier to
`XTL-<team>.<original-id>`. Use the identifier reported by `xtool apps`, including
that prefix. To install an existing bundle/archive, use `xtool install App.app`
or `xtool install App.ipa`; it must already have a valid device signature and
profile. Packaging an IPA alone does not make it installable.

## Commands and editor integration

Use `xtool --help` and `xtool <command> --help` for the current command surface.
The main groups are `auth`, `sdk`, `dev`, `project`, `ds`, `ddi`, `debug`,
`profile`, `crash` and `symbols`. Device commands also include `devices`, `apps`,
`install`, `uninstall`, `launch`, `logs`, `tunnel`, `rsd` and `unpair`.
`auth`, `sdk` and `dev` default to `login`, `install` and `run` respectively.

The installation produces one binary. `xtool install-links` adds these tool-name
symlinks beside it:

```text
actool  cc  ibtool  metal  metallib  mig  plistbuddy
xcodebuild  xcstringstool  xcrun  xcode-select  sw_vers
```

Each link runs the corresponding `xtool <tool>` command. `xtool install-links
--remove` removes links to this binary. `xcrun` can also resolve tools in the
Swift toolchain and supplies SDK defaults for supported compiler invocations.

`xcode-select` persists a per-user developer-directory selection;
`DEVELOPER_DIR` overrides it. `sw_vers` reports the host OS, so Linux reports
Linux metadata unless `XTOOL_SYSTEM_VERSION_PLIST` supplies an explicit plist.

SwiftPM project settings live in `xtool.yml`: product/bundle identifiers,
entitlement paths, resources, icons, extensions and `skipLSP`.
`dev build` configures sourcekit-lsp using a build-server file on Swift 6.4+ or
a Swift SDK configuration on older toolchains, preserving user-owned config.
`dev generate-xcode-project` generates an editor view of the SwiftPM plan;
SwiftPM remains responsible for that project's build.

## Configuration

| Variable | Purpose |
| --- | --- |
| `XTOOL_HOME` | Persistent state, credentials and signing identities; defaults to `$XDG_CONFIG_HOME/xtool` or `~/.config/xtool` on Linux. |
| `XTOOL_CACHE` | SDKs, cached downloads and device symbols; defaults to `$XDG_CACHE_HOME/xtool` or `~/.cache/xtool` on Linux. |
| `XTOOL_USBMUXD_SOCKET` | usbmuxd socket; default `/var/run/usbmuxd`. |
| `XTOOL_LOCKDOWN_DIR` | Pairing records; default `/var/lib/lockdown`. |
| `XTOOL_ANISETTE_URL` | External anisette server; takes precedence over local providers. |
| `XTOOL_ANISETTE_COMMAND` | Absolute provider executable; overrides the saved command/local configuration. |
| `XTOOL_SWIFT` | Swift driver; defaults to `swift` on `PATH`. |
| `XTOOL_LLD_MACHO` | Explicit Mach-O linker for SDK construction. |
| `XTOOL_LLDB` | LLDB executable override; see the device guide for toolchain/runtime selection. |
| `DEVELOPER_DIR` | Override the saved developer-directory selection. |
| `XTOOL_SYSTEM_VERSION_PLIST` | Explicit host-version metadata for `sw_vers`. |
| `RUST_LOG` | Logging filter; default `warn,xtool=info`. |

Anisette's persistent local configuration is `$XTOOL_HOME/anisette.json`.
See [the provider guide](docs/LOCAL_ANISETTE.md) for binary pins, provisioning
state and command-provider requirements. The removed `XTOOL_ANISETTE_LIBS`
configuration is not supported.

## Development and validation

```sh
cargo build --locked
cargo test --workspace --locked
cargo clippy --workspace --all-targets --locked -- -D warnings
```

CI runs the same checks plus `cargo fmt --check`. See
[CONTRIBUTING.md](CONTRIBUTING.md) before sending changes, and
[SECURITY.md](SECURITY.md) to report a vulnerability privately.

The suite includes tests for authentication primitives, signing, protocol
framing, project parsing, packaging, SDK construction and resource formats.
Many use synthetic fixtures. Some integration tests run real cross-compilation
when a Swift toolchain and installed Darwin SDK are available, and return early
when they are absent. Real Xcode archive and catalog-corpus tests require
`XTL_XCODE_XIP`/`XTL_XCODE_XIP_OUT` and `XTL_CAR_CORPUS`, respectively. Use
`-- --nocapture` to see skip diagnostics; a passing suite alone does not imply
those integrations ran.

Real Apple authentication, provisioning, installation and UI/debugger behavior
require separate checks with an account and device. The recorded evidence and
its limits are in:

- [Device signing, installation, console and debugging](docs/DEVICE_WORKFLOW.md)
- [Live debugger and console checks, 2026-11-07](docs/DEBUGGER_VALIDATION.md)
- [Resource discovery and SpriteKit images](docs/RESOURCE_VALIDATION.md)
- [Storyboard startup, layout and navigation](docs/STORYBOARD_VALIDATION.md)
- [Local anisette setup](docs/LOCAL_ANISETTE.md)
- [Building for older devices](docs/OLDER_DEVICES.md)

Live USB validation on 2026-11-07 repeated personalized-image mounting, probe
app compilation, provisioning, signing, installation, launch, console capture,
LLDB launch/attach, source breakpoints, stepping, variable/register/memory reads
and detach. Existing cached system symbols resolved system-function names;
symbol downloading was not repeated. Swift expressions and device profile
listing failed. The temporary probe app was uninstalled after testing. See the
[dated report](docs/DEBUGGER_VALIDATION.md) for commands, evidence and limits.

The captures, device logs, Apple SDKs, credentials and private provisioning
state behind these notes are not bundled with the repository.

## Repository and credits

`crates/xtool` contains the CLI; `crates/xkit` contains the build, signing,
SDK, developer-service, resource-format and device-protocol implementations.

This project is an unofficial Rust port of the Swift
[xtool](https://github.com/xtool-org/xtool) by Kabir Oberai, used under the
MIT License (see [NOTICE.md](NOTICE.md)). Device-protocol details were
cross-checked against public reverse-engineering work, including
libimobiledevice and pymobiledevice3, and measured on hardware. The device's
crash-report service opens files only for allow-listed client labels, so
`xtool crash` checks in under the label `pymobiledevice3`.

## Legal

**License.** xtool-rs is free software under the GNU General Public License,
version 3 or (at your option) any later version; see [LICENSE](LICENSE) and
[NOTICE.md](NOTICE.md). It comes with no warranty.

**Not affiliated with Apple.** Apple, Xcode, iPhone, iOS, macOS, Metal and
Swift are trademarks of Apple Inc. They are used only to describe what this
software interoperates with, and the tool names `xtool install-links` creates
(`xcodebuild`, `xcrun`, …) exist so build scripts written for Apple's tools run
unchanged. This project is not affiliated with, sponsored by or endorsed by
Apple, nor by the xtool project.

**No Apple software included.** This repository contains no Apple SDKs,
frameworks, binaries or disk images. xtool fetches Apple material only from
Apple's own services or from your own device, at your request: for example
personalization tickets for developer images and your device's system
symbols. You supply your own Xcode, SDK and, for local anisette, the `adid`
binary, and you must have the right to use them. Apple's Xcode and SDK
agreement and the macOS license restrict how and where that software may be
used; complying with them is your responsibility. The local anisette server is
a separate GPL-2.0 program that you build yourself; xtool does not ship it.

**Apple accounts and services.** xtool signs in to Apple's account and
developer services and identifies itself to them the way Apple's own tools do.
Apple may change these services at any time, and may limit, suspend or
terminate accounts, certificates, App IDs, provisioning profiles or devices
used with unofficial tools. You use xtool with your Apple account at your own
risk.

**Interoperability.** File formats and protocols were implemented from public
documentation, analysis of Apple software and testing on devices, so that
independently written software can interoperate with Apple's platforms.
