# Live debugger and console validation — 2026-11-07

These checks used a checkout built with `cargo build --locked -p xtool`, on
Arch Linux with a paired USB iPhone 13 running iOS 27.0. The debugger selected by
`xtool debug lldb` was the Swift toolchain's LLDB 21.0.0 / Swift 6.4.2.

A dedicated UIKit probe was copied from the repository's BuildTest fixture
outside the working tree. Its source adds a startup message, an `NSLog`
message, a window and a function that computes `41 + 1`. The probe executable
used for debugging was the same one signed and installed during this session.

## Checks that passed

- Paired-device detection, app listing and Developer Mode status.
- Personalized developer-image mounting using the cached Restore assets,
  including a new ticket request to Apple. A subsequent status query reported
  the image mounted at `/System/Developer`.
- Debug compilation of the probe, provisioning, development signing, IPA
  packaging and installation through `project build --sign --ipa --install`.
- `debug lldb --launch`: suspended launch, connection and a breakpoint at
  `main.swift:35`. Continuing reached a second source breakpoint inside
  `debuggerProbe` at line 6.
- Register reads, app backtraces, instruction-memory reads and source stepping.
  `frame variable value` reported `41`; after `next`, `frame variable result`
  reported `42` at line 7.
- `launch --console`: captured the startup message with `iOS=27.0`, the
  `NSLog` marker and `result=42`. Capture was stopped with SIGINT after all
  three markers arrived.
- `debug attach <pid>`: stopped the running probe, read PC/SP/LR and detached.
- `debug lldb --attach`: connected to that running process and read registers
  and its backtrace. Cached system binaries resolved names including
  `mach_msg2_trap`, `mach_msg2_internal` and `GSEventRunModal`.
- C expressions: `expression --language c -- 1 + 1` returned `2`, and
  `expression --language c -- (int)42` returned `42`. The first expression
  also printed Xcode SDK lookup diagnostics.
- LLDB detached cleanly; both completed `xtool debug lldb` sessions exited 0.
- `crash ls` successfully listed the device's existing reports. No deliberate
  crash was triggered and crash-report downloading was not tested.
- The newly installed probe was uninstalled after the checks.

## Failures and limits

**Swift expressions failed.** In the source-breakpoint session,
`expression -- 1 + 1` and `expression -- value + 1` reported
`Error while searching for SDK: HostInfoError`, could not load the Swift
standard library and failed to obtain the `Swift` module from the AST context.
Source locations, stepping and DWARF variable inspection still worked. The
attach session confirmed `target.swift-sdk-path` was unset. This rerun does
not reproduce the successful Swift expressions recorded in earlier device
notes; the cause remains unresolved.

**Device profile enumeration failed.** `xtool profile list --usb` returned
`misagent rejected the request (status -402620403)` on two attempts. Successful
signing/provisioning and installation do not establish that the device's profile
management commands work. Profile installation/removal were not tested.

The first automation attempt sent commands while the inferior was still
running. Its transcript is retained separately. The completed launch session
waited for each breakpoint/step stop before inspecting state; the results
above come from that session.

The LLDB sessions set `XTOOL_CACHE` to reuse the existing
device system-symbol sysroot. Symbol downloading/extraction, arbitrary Swift
expressions, unrelated applications, resource rendering and GPU execution were
not validated in this rerun. The developer image was left mounted for further
device work.

## Reproduction and evidence

The diagnostic app, scripts and full local transcripts are not bundled with
the repository. Relevant files are `build-install.log`, `lldb.log`,
`lldb-attach.log`, `direct-attach.log`, `console.log`, `console-status.log`,
`profile-list.log`, `crash-list.log` and `cleanup.log`.

The main commands were:

```sh
xtool ddi mount-personalized /path/to/Restore --usb
xtool project build /path/to/BuildTest.xcodeproj --configuration Debug \
  --out /path/to/build --sign --ipa --install --usb
xtool debug lldb --launch INSTALLED_BUNDLE_ID \
  --executable /path/to/build/debug-iphoneos/BuildTest.app/BuildTest --port 0 --usb
xtool launch --console INSTALLED_BUNDLE_ID --usb
xtool debug attach PID --usb
xtool debug lldb --attach PID \
  --executable /path/to/build/debug-iphoneos/BuildTest.app/BuildTest --port 0 --usb
xtool uninstall INSTALLED_BUNDLE_ID --usb
```

Use the bundle identifier reported by `xtool apps`; personal-team provisioning
adds the `XTL-<team>.` prefix. For prerequisites and LLDB setup, see the
[device workflow guide](DEVICE_WORKFLOW.md).
