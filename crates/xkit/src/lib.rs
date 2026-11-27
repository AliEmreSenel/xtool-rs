//! xkit — build, sign and deploy iOS apps from Linux.
//!
//! Layout:
//! - [`model`]: certificates, keypairs, provisioning profiles, entitlements
//! - [`pack`]: `xtool.yml` schema, Info.plist generation, `.app` assembly, `.ipa` writing
//! - [`toolchain`]: locating the Swift toolchain and driving cross-compiled builds
//! - [`sdk`]: building the Darwin Swift SDK (toolset, Xcode layout) from Xcode
//! - [`xip`]: unpacking Apple's `.xip` installer archives
//! - [`car`]: the asset catalog's BOM store, read and written as Apple's actool writes it
//! - [`macho`]: Mach-O parsing and Apple code signatures
//! - [`airc`]: the MSL subset compiler that turns `.metal` sources into AIR modules
//! - [`metal`]: the Metal archive metallib links, from measured bytes, and the
//!   Metal tool frontends
//! - [`nib`]: the NIBArchive container ibtool compiles an interface into
//! - [`ibtool`]: the interface compiler: a xib to a `.nib`, a storyboard to a
//!   `.storyboardc`
//! - [`sign`]: matching a provisioning profile to a signing identity, signing a bundle
//! - [`openstep`]: the plain-text plist format pbxproj files are written in
//! - [`pbxproj`]: reading a real `.xcodeproj` — targets, phases, files, settings
//! - [`xcodebuild`]: building a `.xcodeproj` target: compile, link, bundle
//! - [`lsp`]: the build-server configuration editors read
//! - [`xcodeproject`]: the Xcode project editors open
//! - [`gs`]: Grand Slam (Apple ID) authentication, SRP-6a, anisette data
//! - [`ds`]: Apple developer services (App Store Connect API + developer.apple.com session)
//! - [`mobdev`]: usbmuxd / lockdownd / device services (install, launch, DDI)

pub mod actool;
pub mod air;
pub mod airc;
pub mod appintents;
pub mod buildcache;
pub mod car;
pub mod ddistore;
pub mod developer;
pub mod dmg;
pub mod ds;
pub mod dsc;
pub mod error;
pub mod genstrings;
pub mod gs;
pub mod ibtool;
pub mod intents;
pub mod ld64;
pub mod lsp;
pub mod macho;
pub mod macpaths;
pub mod macros;
pub mod metal;
pub mod mig;
pub mod mobdev;
pub mod model;
pub mod nib;
pub mod openstep;
pub mod pack;
pub mod paths;
pub mod pbxproj;
pub mod plistbuddy;
pub mod plistx;
pub mod provision;
pub mod resourcetools;
pub mod sdk;
pub mod sign;
pub mod system_version;
mod tls;
pub mod toolchain;
pub mod xcodebuild;
pub mod xcodeproject;
pub mod xip;

pub use error::{Error, Result};
