# Signing, installation and debugging

The device workflow was exercised on the paired iPhone 13 running iOS 27.0.
Commands assume `xtool` is on your PATH; otherwise use the path of the
binary you built.

For the latest rerun, see [debugger validation, 2026-11-07](DEBUGGER_VALIDATION.md).
That session confirmed source debugging and console capture, but Swift
expressions failed on the fresh probe app. Earlier expression successes below
should not be treated as a guarantee for the current setup.

## Build and install

```sh
xtool project build /path/to/App.xcodeproj --configuration Debug --sign --ipa --install
xtool apps
xtool launch <installed-bundle-id>
```

With one device connected, xtool selects and registers that device before
requesting a provisioning profile. Use `--udid <udid>` when several devices
are connected. Valid profiles and the saved signing identity are reused.
A personal team's issued ID is `XTL-<team>.<original-id>`; use the installed
ID shown by `xtool apps` for launch, uninstall and debugger commands.

Existing signed bundles and archives can also be installed directly:

```sh
xtool install /path/to/App.app
xtool install /path/to/App.ipa
xtool uninstall <installed-bundle-id>
```

The first installation of a personal developer profile can require Trust or
Verify App in **Settings → General → VPN & Device Management** on the phone.
Keep the phone unlocked for launch and debugging. Successful installation
and authorization to launch are separate device checks.

Free developer profiles allow three installed apps on the device. An
`ApplicationVerificationFailed` message listing those apps means a slot
must be freed before another app can be installed.

Uploads use a unique staging file, check the close reply and remote size,
and clean up afterward. `XTOOL_RSD_DEBUG=1 xtool install /path/to/App.ipa`
also reads back the staged archive and compares every byte before installing.
Debug output is diagnostic; ordinary installs do not need this option.
Installation requests use the developer package type, allowing an update to
replace a running development app immediately instead of waiting in iOS's
background update queue.

Install, uninstall, app listing and crash reports go through lockdownd's own
AFC and installation_proxy, which every iOS release serves. On iOS 27.2.1 a
40 MiB staged upload and its readback take 2.3 s end to end this way. Through
the tunnel's shims of the same services, the same steps take 7.5 s, most of it
opening the tunnel. `XTOOL_DEVICE_SERVICES=tunnel` takes that path.

Files cross the userspace tunnel at about 30 MB/s in each direction. Each
AFC request waits for its answer, so the request size sets how many round
trips a file costs. Each connection's TCP buffer is the window that keeps a
request's bytes moving. Measured on the paired iPhone 13 (iOS 27.2.1) with a
release build, staging a 40 MiB archive and reading it back:

```text
AFC requests        TCP buffers   upload   read back
16 KiB / 32 KiB     64 KiB        27.7 s   14.8 s
4 MiB               2 MiB          1.4 s    1.3 s
```

The service answers at most 4 MiB per read, and 4 MiB buffers were no
faster than 2 MiB.

The signer preserves Mach-O segment/section offsets, signs XML and DER
entitlements in their correct slots, seals Info.plist and bundle resources,
and includes the Apple WWDR G3 intermediate in its CMS signature. The
intermediate came from Apple's certificate-authority endpoint and its chain
was verified against the bundled Apple root. A linker's ad-hoc signature is
not treated as an identity signature for installation.

## Developer image

A device serves its debugger, and launches apps for one, only while Apple's
developer image is mounted. xtool keeps the images in a store of its own and
mounts the one a device needs by itself: `launch`, the `debug` commands and
`symbols pull` mount it first when none is mounted, which is the state after
every restart.

The images come only with Xcode, and xtool takes them from the Xcode it is
given: `xtool sdk install` and `xtool sdk import` store the ones their Xcode
carries. `xtool ddi import` takes them from any other source: an Xcode
`.xip`, `.dmg` or `.app`, `XcodeSystemResources.pkg`, `iOS_DDI.dmg`, or a
`Restore` folder. Archives are read as they stream, nothing is unpacked
beside them, and only what a mount reads is kept, under
`~/.local/share/xtool/ddi` (`$XTOOL_HOME/ddi` when that is set):

- `personalized/<build>/`: the one image iOS 17 and later mount on every
  device. Xcode 15 and later carry it in `XcodeSystemResources.pkg`, as
  `iOS_DDI.dmg`. Xcode 27.1's is 17 MB.
- `classic/<release>/`: the image of one release before iOS 17, with its
  signature, from an Xcode that supported that release.

When no image for a device is stored, xtool looks for an Xcode in
`$XTOOL_XCODE`, the current folder and `~/Downloads`, and stores that one's
before it gives up.

```sh
xtool ddi status    # the stored images, the mounted one, Developer Mode
xtool ddi mount     # mount now; a Restore folder or a classic image can be named
```

A personalized mount checks the image's and trust cache's SHA-384 against
the manifest entry for the device's board and chip, asks Apple's HTTPS
signing service for a ticket bound to the device and to a nonce it has just
generated, uploads the image and mounts it as `Personalized`. The request
carries device identifiers only, never Apple ID credentials, and is made for
every mount. A classic mount uploads the image with its signature. Either
needs Developer Mode.

After mounting, the phone advertises its debugger and CoreDevice application
services. Developer services use their manifest ports directly; debugproxy
does not use an RSD check-in or an extra TLS upgrade.

## Debugger

To take a register snapshot of a running development app:

```sh
xtool debug attach <pid>
```

The command stops the process, reads ARM64 registers, and detaches. Apps must
be development-signed with `get-task-allow`.

For an interactive session, start a forwarder in one terminal:

```sh
xtool debug server --launch <installed-bundle-id> --console --port 12345
# Or: xtool debug server --attach <pid> --port 12345
```

Wait for `debugger listening`. The launch variant starts the app suspended
through CoreDevice and prepares its debugger connection. The forwarder
accepts one client on loopback and keeps the userspace tunnel active while
waiting. In another terminal, run a Linux LLDB with the remote-ios platform:

```text
platform select remote-ios
settings set target.process.memory-cache-line-size 16384
settings set symbols.enable-external-lookup false
settings set symbols.enable-lldb-index-cache true
target create --sysroot <sdk> /path/to/local/App.app/AppExecutable
process connect connect://127.0.0.1:12345
register read pc sp x30
breakpoint set --name main
continue
thread backtrace
process detach
```

Use the exact executable that was installed so addresses and symbols match.
The server prints these commands when it starts, naming the `<sdk>` it found:
the iPhoneOS SDK of the installed Darwin SDK bundle, the same one a build
links against.
After `xtool symbols pull` it names the device's own exploded system
instead (System symbols below) — real Mach-O, what system function names
need.

One command runs all of it:

```sh
xtool debug lldb --launch <installed-bundle-id> --executable <build>/Debug-iphoneos/App.app/App
```

It starts the forwarder as a child, writes the setup above to a script, and
opens LLDB with the target created, a `main` breakpoint set and the device
connected. A suspended launch initially stops in dyld; use `continue` to reach
`main`, then wait for the breakpoint stop before inspecting variables or
registers. `Ctrl-D` ends LLDB and the forwarder with it; the forwarder's
diagnostics print after the session. The tool picks the LLDB that works on
Linux: `--lldb`, `$XTOOL_LLDB`, the Swift toolchain's lldb beside the `swift`
on `PATH` (with its Python runtime, overridable with
`XTOOL_LLDB_PYTHONHOME`), then `lldb` on `PATH`. LLDB 22+ resolves no system
modules over a userspace tunnel (measured), so the toolchain's build is
chosen first and its version is printed.

The settings are what a userspace tunnel needs. Linux LLDB has no Xcode to
search, so it reports `SDK Path: <unable to locate SDK>`, finds no on-disk dyld
shared cache, and reads every system library out of the device's memory
instead. `--sysroot` names the SDK for the expression evaluator and does not
stop those reads: a modern iPhoneOS SDK carries `.tbd` stubs and headers, no
Mach-O whose `LC_UUID` can match a loaded binary. Its default 512-byte memory
cache line turns the reads into thousands of round trips against the device's
16 KiB page, and on Linux `symbols.enable-external-lookup` is on, so every
library without debug info also asks debuginfod for it. Measured on the paired
iPhone 13 (iOS 27.0) for a launch-to-`main`-to-detach session of a 664-image
app, one build both rows:

```text
cache line 512, no sysroot     connect 8.2 s   to main 39.8 s   48.3 s
cache line 16 KiB, sysroot     connect 0.9 s   to main 35.2 s   36.3 s
the same, warm index cache     connect 0.9 s   to main 31.3 s   32.4 s
```

The tunnel's cost is the round trips LLDB chooses to make, and the cache line
is what buys them. Packet logs of those two sessions say it directly. At the
512-byte default, `process connect` is 2122 memory reads and 7.9 MB across the
wire in 8.2 s: 0.96 MB/s, one request every 2.3 ms. At 16 KiB it is 1011 reads
and 19.3 MB in 0.86 s: 22 MB/s, 0.36 ms per request. It is the size of the
reads, not the width of the tunnel. What is left is not the tunnel: `continue`
to `main` takes 35-40 s with two packets on the wire, which is the device
launching an app that loads 664 libraries. Compression is not the missing
piece, LLDB negotiates `QEnableCompression:type:zlib-deflate` with debugserver
by itself, and SDK lookup is not it either: `platform select remote-ios` takes
0.15 s and performs no file system search on Linux.

What the wire traffic inside `connect` is: system libraries LLDB has no local
copy of. The `--sysroot` above carries `.tbd` stubs and headers, no Mach-O
whose `LC_UUID` can match a loaded binary, so the reads continue and the
sysroot's real job is the expression evaluator. What would remove them is a
directory tree of the device's own dylibs - Linux LLDB cannot unpack a raw
shared cache - pulled from the device and named with
`platform select remote-ios --sysroot <dir>`; `xtool symbols pull` fetches
and explodes exactly that (System symbols below). The `qSymbol` loop is one-sided and cheap: debugserver
asks LLDB for `dispatch_queue_offsets`, LLDB on Linux has no `libdispatch`
symbol to answer with, and it never caches a failed lookup, so it re-fires the
probe on every module-load event - 667 probes and 667 empty answers, inside
that 0.86 s. The last free win is on disk:
`symbols.enable-lldb-index-cache true` keeps the symbol tables LLDB reads out
of device memory, and a later session of the same device parses them from
files. Measured in interleaved pairs against the session above: 32.4 s and
37.6 s with the cache warm, 37.0 s and 40.8 s without it, 36.7 s for the first
session after a cleared cache. The app's own symbols, source and breakpoints
need none of this.

System-library *function names* never resolve over a userspace tunnel on
a Linux host: a function name needs the binary's symbol table, and this
host has none. The iPhoneOS SDK ships `.tbd` linker stubs, and the
personalized developer image carries the Instruments daemons only. What
LLDB does resolve is the module behind every address, from the module list
it reads over the wire, and the app's own binary resolves fully, source
line included. Measured on a crash session of the same 664-image app,
where all 51 system frames are module-named (`libsystem_kernel.dylib`,
`libsystem_c.dylib`, `libc++abi.dylib`) in every load-level setting:

```text
LLDB defaults                      connect 0.95 s   to main 33.5 s
memory-module-load-level minimal   connect 0.94 s   to main 37.8 s
complete + preload-symbols true    connect 0.93 s   to main 89.6 s
```

`minimal` and `preload-symbols false` change nothing you can see and cost
time, so the printout leaves LLDB's module-load settings at their
defaults. The system's own function names need the device's system
binaries on the host: `xtool symbols pull` streams them and explodes the
shared cache into a sysroot (System symbols below), and `xtool debug lldb`
passes that sysroot to LLDB when it exists.

On this host, the existing Swift LLDB is `/usr/lib/swift/usr/bin/lldb`. It
needs the already installed Python 3.12 runtime:

```sh
PYTHONHOME="$HOME/.local/share/uv/python/cpython-3.12.12-linux-x86_64-gnu" \
LD_LIBRARY_PATH="$HOME/.local/share/uv/python/cpython-3.12.12-linux-x86_64-gnu/lib" \
  /usr/lib/swift/usr/bin/lldb
```

`xtool debug lldb` runs that LLDB for you. Measured with it on iOS 27.0:
the Swift expression evaluator works at a stopped process — `e 1+1`
evaluates, `e import Foundation` compiles, `e (int)$x0` at `main` reads
`argc`, `po "hello"` prints a `String`. The distro's LLDB 23 (and every
LLDB 22+) starts no evaluator at all over a userspace tunnel
(`HostInfoError: Error while searching for SDK`), so `xtool debug lldb`
prefers the toolchain's 21 and warns about the rest. Keep
`target.swift-sdk-path` at its default (empty): pointing it at the 27.1
SDK artifactbundle segfaults the toolchain's 6.4.2 expression engine.

### System symbols

The debugger's expressions need real system binaries, not the SDK's `.tbd`
stubs:

```sh
xtool symbols pull
```

The command downloads the device's dyld shared cache parts and the `dyld`
that loads them over its `com.apple.dt.remoteFetchSymbols` service \u2014 the
door iOS 17+ has. That service sits in the RSD manifest (measured iOS
27.0, port 64385) and speaks RemoteXPC: the download rides the developer
tunnel's HTTP/2 session, list answers as XPC dictionaries, file bytes as
plain stream data, one stream per file. The older lockdown service
`com.apple.dt.fetchsymbols` \u2014 4-byte command framing, what iOS 16 and
below answer with \u2014 is not offered on 17+, and the manifest's lockdown
shim refuses to start developer services (`InvalidService`). The service
exists only with the personalized developer image mounted, which `symbols
pull` mounts itself. Files are saved under
`$XTOOL_CACHE/symbols/<version>-<build>/` at their device paths (on iOS
17+ the cache lives in the OS cryptex), and the cache is exploded
natively (xkit's `dsc` module) into the `sysroot/` directory there: the
system's real dylibs at their system paths, every load command kept \u2014
UUID included \u2014 and the cache's companion `dyld` at
`sysroot/usr/lib/dyld`. `xtool debug lldb`, and the `debug server`
printout, pass that directory to LLDB's `--sysroot` when it exists, and
fall back to the iPhoneOS SDK's `.tbd` stubs when it does not.

Measured iOS 27.0 (iPhone 13): the exploded files match the debug
server's image-list UUIDs (Foundation, UIKitCore, libsystem_kernel), and
at `main` 664 images load, 663 of them the sysroot's Mach-Os. The
rebuilt files clear `MH_DYLIB_IN_CACHE` (while the bit is set LLDB
rewrites every segment's `fileoff` off the text address and discards
the file's own layout), and `xtool debug lldb` maps device paths into
the sysroot with `target modules search-paths add / <sysroot>/` (LLDB's
remote-ios platform looks for binaries under `<sysroot>/Symbols/`,
which the exploded tree is not, and LLDB on Linux parses no raw cache
at all — hardlinking its files into the sysroot changes nothing). Crash
backtraces then name system functions: `libsystem_kernel.dylib`__
pthread_kill + 8`, `libsystem_pthread.dylib`pthread_kill + 268`,
`libsystem_c.dylib`abort + 148` — and the "being read from process
memory" warning is gone for them. The sysroot deliberately omits one
image, `/usr/lib/libobjc.A.dylib`: LLDB 21's ObjC trampoline crashes
(measured SIGSEGV in AppleObjCTrampolineHandler) when that module loads
from disk, so the runtime keeps reading it from device memory and its
few frames print module-only. The session breaks at throws with
`breakpoint set --name __cxa_throw` — its symbol rides libc++abi on
disk — so a C++/Objective-C++ throw stops at `__cxa_throw` with the
throw stack, and `po $x0` inspects the thrown object.
`breakpoint set -E objc` is not used: its locations need libobjc's
symbols from disk, and LLDB 21 SIGSEGVs initializing that module
(measured). Names Apple itself redacts in the cache print as
`<redacted> + N` (measured: libc++abi, CoreFoundation, UIKitCore
frames). The app's own binary resolves fully, source line
included, and expressions work against the sysroot
(`e import Foundation`, `po "hello"`).

The download is gigabytes and the exploded tree is bigger (measured iOS
27.0: a 6.7 GiB download, a 26 GiB sysroot), so the cache must sit on a
full disk: `XTOOL_CACHE=/path/on/a/large/disk xtool symbols pull` (keep
~30 GiB free). A cache part already on disk with the announced size is
not fetched again, so an interrupted pull resumes; download progress
prints every 64 MiB and the explode every 500 images. The service lives
behind the developer tunnel, so it needs the mounted developer image and
a USB connection like every other developer service.

### App console

Capture an app's real stdout/stderr, including early startup output:

```sh
xtool launch --console <installed-bundle-id>
```

For debugging with console output, use this in the server terminal:

```sh
xtool debug server --launch <installed-bundle-id> --console --port 12345
```

Connect LLDB using the commands above, then `continue`. LLDB uses Apple's
native ARM64 register description directly; no register mapping is needed.
App output appears in the **xtool server terminal**; breakpoints, registers,
and debugger commands stay in the LLDB terminal.

The console attaches before launch through CoreDevice's process stdio socket.
It merges stdout and stderr, preserves partial lines and UTF-8 bytes, and
flushes each received chunk immediately. Apple's pseudoterminal supplies CRLF
line endings. Console launches also set `OS_ACTIVITY_DT_MODE=YES` and
`OS_ACTIVITY_MODE=debug` so development `NSLog`/`os_log` messages mirror to
stderr. Privacy redaction and logging performed outside this process still
follow iOS rules. This works without application source changes.

`launch --console` stays connected until the app exits; Ctrl-C closes the
capture. A debug server captures until its debugger disconnects. Console
capture requires a fresh `--launch`; attaching to an existing PID cannot
recover or redirect its startup stdout/stderr. Both launch commands replace
an existing instance of that bundle. Mount the developer image first if the
console service is unavailable.

To save app output while still displaying it:

```sh
xtool launch --console <installed-bundle-id> | tee app-console.log
```

Launch/debugger status goes to stderr. Device-wide diagnostics remain
available separately:

```sh
xtool logs --grep MyRhythm
```

That command filters the system log by text; it does not capture Swift
`print()` or provide strict process filtering. Use the process console for
app-specific output.

On the paired iPhone, LLDB connected to the console-enabled launch, hit the
relocated `main` source breakpoint in MyRhythm, read registers/backtrace, and
stopped on the app's `SIGABRT`. Its UIKit development logs and exception output
streamed in the server terminal. LLDB and the console server exited cleanly.
Current workspace checks: 326 tests passed, two ignored; formatting and
clippy with warnings denied passed. Byte-stream tests cover split Unicode,
partial lines, cancellation draining, EOF and disconnection errors.

## Local anisette

Signing reuses the saved Apple session and the configured local anisette
provider. xtool mints its headers by running the reviewed ADI server in a
native Bubblewrap sandbox (no in-process provider); `docs/LOCAL_ANISETTE.md`
documents the source pin, the `local` block in `anisette.json`, the isolation
and the SMS authentication setup.

## Verification record

The test app was signed with the real personal-team identity, installed,
uninstalled and reinstalled. The final archive installation took 6.886 s.
After the user trusted the profile, CoreDevice launched it and native debug
attach read registers and detached successfully. A Linux LLDB session then
launched suspended, connected, resolved and hit `main.swift:23`, printed the
backtrace/registers, and detached with exit status 0. Initial system symbol
loading reported the absence of a local shared cache; source debugging of the
app still completed. Full Objective-C dispatch stepping was not validated.

Regression checks: 279 tests passed, two ignored; formatting and clippy with
warnings denied passed. The local device transcript and test logs are not part of the repository.

NetDisplay was subsequently built through its normal Xcode target dependency
graph, signed, installed to completion and launched (PID 25461). Native debug
attach read its ARM64 registers and detached. The temporary BuildTest app was
removed to free a personal-profile slot. Updated workspace checks: 316 tests
passed, two ignored; formatting and clippy with warnings denied passed.

Its original installation disconnect came from an installer crash while
reading the generated `Assets.car`. BOM tree nodes now reserve their declared page size, and catalog
header offsets and rendition counts match their layout. This fix is in the
asset compiler and needs no application-specific packaging workaround.

The subsequent graphics check ran the unchanged NetDisplay shader through
xtool's offline compiler and Apple's runtime compiler on the iPhone. Both
pipelines succeeded and produced matching pixel counts, color counts and
checksums for video texture sampling, the calibration grid, the motion room,
and a rotated room. The real app was then rebuilt, signed, installed and
launched, with its source and project unchanged. Its archive now includes the
standard icon PNG sizes and matching CFBundleIconFiles entries. Updated
workspace checks: 320 tests passed, two ignored; formatting and clippy with
warnings denied passed. Graphics records are kept outside the repository.
