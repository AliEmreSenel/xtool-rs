# Building for older devices

A device that stops at iOS 10 or earlier, such as the iPad 1 (iOS 5.1.1), the
iPhone 4 and 4S, or the iPhone 5 and 5c, runs 32-bit ARM code: armv7, or armv7s
on the A6. Building for one needs two things a current Xcode no longer has: an
SDK whose libraries still carry armv7, and a linker that writes it.

## SDKs from older Xcodes

Each Xcode's SDKs go into the installed bundle's pool beside the current one.
Xcode 4.3 to 8 shipped as `.dmg` disk images and later ones as `.xip`, and
`xtool sdk import` reads all three forms, an unpacked `Xcode.app` included:

```sh
xtool sdk import /path/to/Xcode_4.6.3.dmg --sdk iphoneos
xtool sdk list
# iphoneos: 27.1 (active; arm64 arm64e), 6.1 (armv7 armv7s)
```

The import reads the image directly, with no mounting and no other tools, and
writes only the SDK. Xcode 4.6.3's iPhoneOS 6.1 SDK takes about 2 seconds and
520 MB. The active SDK is unchanged: `xtool sdk use` still picks the one arm64
builds use.

Which SDK suits a device:

| Xcode | iPhoneOS SDK | Lowest deployment target | Stub libraries |
| --- | --- | --- | --- |
| 4.6.3 | 6.1 | 4.3 | Mach-O |
| 9.4.1 | 11.4 | 8.0 | `.tbd` |
| 13.4.1 | 15.5 | 9.0 | `.tbd` |

The 6.1 row is the one this guide's builds used. The other two rows follow
those Xcodes' own deployment limits. For iOS 5 and 6 devices, use Xcode
4.6.3's 6.1 SDK. SDKs from iOS 9 on keep their libraries as `.tbd` text
stubs, which ld64 reads only when it was built with Apple's libtapi. The ld64
below is built without it, so a build picks a Mach-O stub SDK.

## The linker

LLVM's Mach-O linker, the one the Swift toolchain ships, links arm64 and
x86_64 only: its 32-bit ARM support was an experiment that LLVM removed.
armv7 is linked by ld64, Apple's own linker, which Apple publishes under the
Apple Public Source License 2.0 and the cctools-port project builds for Linux.
That license is not compatible with this project's GPL, so xtool ships no
copy. It builds one on your machine instead:

```sh
xtool sdk ld64
# Building Apple's ld64 from https://github.com/tpoechtrager/cctools-port.git at ef969083...
# [ld64] installed ld64-957.1 at ~/.local/share/xtool/tools/ld64/ld64
```

The command clones one pinned commit, refuses any other, and needs `git`,
`clang`, `clang++` and `make`. ld64's Blocks runtime and libdispatch come from
the Swift toolchain's static libraries when the system has none. The build
takes about a minute. Apple's license file is installed beside the binary.
`XTOOL_LD64` names an ld64 you already have instead, and `xtool setup` reports
which one is in use.

## Building

An Xcode 4-era project already says what it targets:
`ARCHS = $(ARCHS_STANDARD_32_BIT)`, which is armv7, and an
`IPHONEOS_DEPLOYMENT_TARGET` such as 5.0. Nothing else is needed:

```sh
xtool project build App.xcodeproj
# building App (Release) for armv7-apple-ios5.0 with iPhoneOS6.1.sdk
```

`--arch armv7` (or `armv7s`) builds a project that names arm64. `--sdk 6.1`
picks a pool version, as does an `SDKROOT` like `iphoneos6.1` in the project.
Otherwise the newest pool SDK that carries the architecture is used.
`xcodebuild -arch armv7 -sdk iphoneos6.1` does the same. The result is checked
on a fixture: an armv7 executable with iOS 5.0 as its minimum and 6.1 as its
SDK, entering through `LC_UNIXTHREAD` the way iOS 5 expects.

## Signing

A 32-bit image is signed the way its devices verify: one SHA-1 code
directory over 4 KiB pages, the hash and page size of iOS 5 to 10, with the
five special slots of its era (no DER entitlements, which came with iOS 15).
With an identity, the CMS signature over that directory uses a SHA-1 digest
and names its cdhash. A 64-bit image keeps the SHA-256 signature current iOS
requires. The bundle seal already carries the SHA-1 `files` and `rules` that
iOS 5 reads, beside the newer `files2` and `rules2`. Tests check the layout and
the CMS. An ld64-linked armv7 binary signed here has every page hash checked by
a separate verifier. The signature has not yet been run on an iOS 5 device.

## Devices before iOS 17

iOS 17 moved the developer services behind a tunnel. Older releases serve
them straight from lockdownd, and xtool picks the path by the device's iOS
version. Install, uninstall, `apps` and crash reports use lockdownd's own
services on every release, since iOS 27 still answers them and they skip the
tunnel's seconds of setup. Launching and attaching use the tunnel's
debugger on iOS 17 and later, and lockdownd's debugserver before.

The debugserver of an older device answers once the developer image of its
release is mounted. Xcode carries those images for iOS up to 16, and xtool
stores them from the Xcode it imports SDKs from:

```sh
xtool sdk import /path/to/Xcode_4.6.3.dmg --sdk iphoneos
# [Developer images] classic for iOS 4.2, 4.3, 5.0, 5.1, 6.0, 6.1 (10B141)
xtool launch <installed-bundle-id>   # mounts the device's image first
xtool debug attach <pid>             # armv7 registers are read as r0-r15
```

`xtool ddi import` stores an Xcode's images without its SDKs. The
[developer image section](DEVICE_WORKFLOW.md#developer-image) of the device
guide describes the store.

| Command | Before iOS 17 |
| --- | --- |
| `install`, `uninstall`, `apps`, `crash`, `logs` | lockdownd |
| `launch`, `debug attach` | lockdownd's debugserver, with the image mounted |
| `launch --console`, `debug server`, `debug lldb`, `symbols pull` | not carried; they need the tunnel |

`XTOOL_DEVICE_SERVICES=lockdown` makes a current device take the older path.
That is how it was checked on the iPhone 13 (iOS 27.2.1): app listing, crash
listing and download, and a 40 MiB staged upload that read back byte for byte.
iOS 27 serves no debugserver through lockdownd, so the lockdownd launch and
attach have not run, and nothing on this page has yet run on a device older
than iOS 17. Pairing an iOS 5 device also depends on its TLS 1.0, which the
lockdown connection still allows.

## Limits

- **No Swift.** The Swift runtime needs iOS 12 on arm64, which no armv7 device
  runs, so a target with Swift sources is refused. Write these apps in C and
  Objective-C.
- **One architecture per build.** A universal armv7 + arm64 binary is not
  assembled.
- **Resources follow current formats.** Asset catalogs, storyboards and
  launch screens are compiled the way current iOS reads them. iOS 5 and 6
  predate asset catalogs and launch storyboards, so use loose PNGs and
  `Default.png` launch images there.
- **Settings conditions.** An `[arch=armv7]` setting is not applied yet.
  Conditions are evaluated for arm64.
