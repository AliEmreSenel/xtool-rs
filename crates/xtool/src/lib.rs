//! xtool — build, sign and deploy iOS apps from Linux.
//!
//! The CLI is a thin shell over `xkit`: `xkit::mobdev` is synchronous, so
//! every device command runs inside `tokio::task::spawn_blocking` and the
//! library never has to know about the async runtime.
//!
//! The crate is library-first so one binary carries every command: main.rs
//! dispatches on the name it was invoked as, and `xtool install-links` puts
//! the Xcode tool names — `xcodebuild`, `actool`, `xcrun` and the rest — on
//! `PATH` as links beside `xtool`, each answering through [`run_as`] the way
//! `xtool <tool>` does.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use clap::{Args, Parser, Subcommand};
use xkit::mobdev::xpc::Xpc;
use xkit::{
    ds, gs, lsp, mobdev, model, pack, paths, pbxproj, provision, sdk, sign, toolchain, xcodebuild,
    xcodeproject, Error, Result as XResult,
};

mod console;

/// The Xcode tools xtool implements, answered as `xtool <name>`, run by
/// `xtool xcrun <name>`, and put on `PATH` as links by `xtool install-links`.
/// `cc` is one of them because a build script bakes `$(xcrun --find cc)` into
/// its `$CC`, and that name must answer a compiler that builds for the SDK,
/// not for the host.
pub const TOOLS: [&str; 12] = [
    "actool",
    "cc",
    "ibtool",
    "metal",
    "metallib",
    "mig",
    "plistbuddy",
    "xcodebuild",
    "xcstringstool",
    "xcrun",
    "xcode-select",
    "sw_vers",
];

/// The tool-name links: `xcodebuild`, `actool` and the rest, symlinked to
/// this binary beside it. One binary carries every tool, and a link answers
/// the command of the name it was invoked as — the code [`run_as`] reaches
/// for `xtool <name>`. `--remove` takes the links, and only the links, away.
fn install_links(remove: bool) -> Result<()> {
    /// Take a link away, shrugging when a parallel installer already did:
    /// test binaries run `install-links` concurrently beside this binary.
    fn unlink(link: &Path) -> Result<bool> {
        match std::fs::remove_file(link) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e).with_context(|| format!("remove link {}", link.display())),
        }
    }
    let exe = std::env::current_exe()
        .and_then(|path| path.canonicalize())
        .context("locate this xtool binary")?;
    let dir = exe
        .parent()
        .context("this xtool binary has no directory")?
        .to_path_buf();
    for name in TOOLS {
        let link = dir.join(name);
        let meta = std::fs::symlink_metadata(&link);
        let is_link = meta
            .as_ref()
            .is_ok_and(|meta| meta.file_type().is_symlink());
        if remove {
            if is_link
                && std::fs::read_link(&link).is_ok_and(|target| target == exe)
                && unlink(&link)?
            {
                println!("removed {}", link.display());
            }
            continue;
        }
        if is_link && std::fs::read_link(&link).is_ok_and(|target| target == exe) {
            continue;
        }
        if !is_link && meta.is_ok() {
            println!("kept {} (not an xtool link)", link.display());
            continue;
        }
        // The new link is made beside the old and renamed over it, so a
        // rebuilt or moved binary re-aims its links without a moment in
        // which one is missing: a tool run, or a parallel installer's
        // check, reads the old link or the new one.
        let fresh = dir.join(format!(".{name}.xtool-link-{}", std::process::id()));
        unlink(&fresh)?;
        std::os::unix::fs::symlink(&exe, &fresh)
            .with_context(|| format!("link {}", fresh.display()))?;
        std::fs::rename(&fresh, &link).with_context(|| format!("link {}", link.display()))?;
        println!("linked {} -> {}", link.display(), exe.display());
    }
    Ok(())
}

/// Answer one tool's command line the way `xtool <name> <args>` does: the
/// tool's own arguments, without the name in front of them.
pub async fn run_as(name: &str, args: &[String]) -> Result<()> {
    match name {
        "xcodebuild" => xcodebuild_cmd(args).await,
        "actool" | "ibtool" | "metal" | "metallib" | "xcstringstool" => resource_tool(name, args),
        "mig" => mig(args),
        "cc" => cc_cmd(args).await,
        "xcrun" => xcrun_cmd(args).await,
        "xcode-select" => {
            print!("{}", xkit::developer::run(args)?);
            Ok(())
        }
        "sw_vers" => {
            print!("{}", xkit::system_version::run(args)?);
            Ok(())
        }
        "plistbuddy" => {
            print!("{}", xkit::plistbuddy::run(args)?);
            Ok(())
        }
        other => Err(anyhow::anyhow!("xtool has no subcommand `{other}`")),
    }
}

#[derive(Parser)]
#[command(
    name = "xtool",
    version,
    about = "Cross-platform Xcode replacement",
    after_help = "Env: XTOOL_HOME, XTOOL_CACHE, XTOOL_LOCKDOWN_DIR, XTOOL_USBMUXD_SOCKET,\n\
                  XTOOL_ANISETTE_URL, XTOOL_SWIFT, XTOOL_LLDB, RUST_LOG"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Check the toolchain, the SDK, usbmuxd and your sign-in
    Setup,
    /// Put the Xcode tool names xtool answers on `PATH`, as links beside this
    /// binary: invoked as `xcodebuild`, `actool` and the rest, xtool runs the
    /// command of the name it was called by
    InstallLinks {
        /// Take those links away
        #[arg(long)]
        remove: bool,
    },
    /// (internal) the anisette sandbox worker; run by the sandbox, not by you
    #[command(hide = true)]
    AnisetteWorker {
        /// Address the ADI server listens on
        #[arg(long, default_value = "127.0.0.1:16969")]
        listen: String,
    },
    /// Manage Apple Developer Services authentication (`login` when omitted)
    Auth {
        #[command(subcommand)]
        cmd: Option<AuthCmd>,
    },
    /// Manage the Darwin Swift SDK (`install` when omitted)
    Sdk {
        #[command(subcommand)]
        cmd: Option<SdkCmd>,
    },
    /// Create a new xtool SwiftPM project
    New {
        name: Option<String>,
        /// Skip the toolchain/SDK setup check
        #[arg(long)]
        skip_setup: bool,
    },
    /// Build and run an xtool SwiftPM project (`run` when omitted)
    Dev {
        #[command(subcommand)]
        cmd: Option<DevCmd>,
    },
    /// Read a real Xcode project (.xcodeproj) (`list` when omitted)
    Project {
        #[command(subcommand)]
        cmd: Option<ProjectCmd>,
    },
    /// Generate the Mach IPC stubs a .defs file describes, as mig does
    Mig {
        /// mig's own arguments: -sheader and -server, then the .defs file
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Compile an asset catalog to Assets.car, as actool does
    #[command(name = "actool", disable_help_flag = true)]
    Actool {
        /// actool's own arguments
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Compile a Metal source to an AIR module, as metal does
    #[command(name = "metal", disable_help_flag = true)]
    Metal {
        /// metal's own arguments
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Link AIR modules into a .metallib, as metallib does
    #[command(name = "metallib", disable_help_flag = true)]
    Metallib {
        /// metallib's own arguments
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Compile .xcstrings catalogs to .strings, as xcstringstool does
    #[command(name = "xcstringstool", disable_help_flag = true)]
    Xcstringstool {
        /// xcstringstool's own arguments
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Compile a storyboard or xib, as ibtool does
    #[command(name = "ibtool", disable_help_flag = true)]
    Ibtool {
        /// ibtool's own arguments
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Compile for the SDK, as the compiler `xcrun --find cc` names
    #[command(name = "cc", disable_help_flag = true)]
    Cc {
        /// the compiler's own arguments
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Build an Xcode project, as xcodebuild does
    #[command(name = "xcodebuild", disable_help_flag = true)]
    Xcodebuild {
        /// xcodebuild's own arguments: -project, -target, -scheme,
        /// -configuration, -sdk, -arch, -derivedDataPath, and the action
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Run an Xcode tool by name, as xcrun does
    #[command(name = "xcrun", disable_help_flag = true)]
    Xcrun {
        /// xcrun's own options, then the tool to run and its arguments
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Select the developer directory used by xtool
    #[command(name = "xcode-select", disable_help_flag = true)]
    XcodeSelect {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Query host OS version metadata in sw_vers format
    #[command(name = "sw_vers", disable_help_flag = true)]
    SwVers {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Edit a property list, as PlistBuddy does
    #[command(name = "plistbuddy", disable_help_flag = true)]
    PlistBuddy {
        /// PlistBuddy's own arguments: -c commands, then the plist
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    #[command(name = "__resource-tool", hide = true)]
    ResourceTool {
        /// The tool's own name, as it was spawned
        tool: String,
        /// The tool's own arguments
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Refresh the .strings files a script phase's genstrings call names
    #[command(name = "__genstrings", hide = true)]
    Genstrings {
        /// genstrings' own arguments
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Interact with Apple Developer Services
    Ds {
        #[command(subcommand)]
        cmd: DsCmd,
    },
    /// List connected devices
    Devices {
        #[command(flatten)]
        conn: Connection,
        /// Keep waiting for a device to appear (default)
        #[arg(long, default_value_t = true)]
        wait: bool,
        /// Print the devices attached right now and exit
        #[arg(long)]
        no_wait: bool,
    },
    /// Install an .ipa (or .app) on your device
    Install {
        /// The .ipa or .app to install
        path: PathBuf,
        #[command(flatten)]
        conn: Connection,
    },
    /// Uninstall an installed app
    Uninstall {
        bundle_id: String,
        #[command(flatten)]
        conn: Connection,
    },
    /// Launch an installed app
    Launch {
        bundle_id: String,
        /// Stream this launch's stdout/stderr until the app exits
        #[arg(long)]
        console: bool,
        /// Arguments passed to the app
        args: Vec<String>,
        #[command(flatten)]
        conn: Connection,
    },
    /// List the apps installed on the device
    Apps {
        #[command(flatten)]
        conn: Connection,
    },
    /// Stream the device's system log; crash reports land here (Ctrl-C stops)
    Logs {
        #[command(flatten)]
        conn: Connection,
        /// Print only lines containing this text
        #[arg(long)]
        grep: Option<String>,
    },
    /// List or read files in an app's data container (development builds)
    Container {
        #[command(flatten)]
        conn: Connection,
        /// The app's bundle id, as `xtool apps` prints it
        bundle_id: String,
        /// A path inside the container: a directory is listed recursively,
        /// a file is printed
        #[arg(default_value = "/")]
        path: String,
    },
    /// Ask the device for its developer tunnel and print its parameters
    Tunnel {
        #[command(flatten)]
        conn: Connection,
    },
    /// Open the tunnel and read what the developer services answer with
    Rsd {
        #[command(flatten)]
        conn: Connection,
    },
    /// Crash reports: the copy service reads them with no credentials
    Crash {
        #[command(subcommand)]
        cmd: CrashCmd,
    },
    /// Device system symbols, for function names in the debugger
    Symbols {
        #[command(subcommand)]
        cmd: SymbolsCmd,
    },
    /// Debugger: attach to a running process, over the developer tunnel
    Debug {
        #[command(subcommand)]
        cmd: DebugCmd,
    },
    /// Developer disk images and developer mode
    Ddi {
        #[command(subcommand)]
        cmd: DdiCmd,
    },
    /// Provisioning profiles installed on the device
    Profile {
        #[command(subcommand)]
        cmd: ProfileCmd,
    },
    /// Forget this computer's pairing record for a device
    Unpair {
        #[arg(short, long)]
        udid: Option<String>,
    },
}

#[derive(Subcommand)]
enum AuthCmd {
    /// Sign in with an Apple ID, or install an App Store Connect API key
    Login {
        #[arg(short, long)]
        username: Option<String>,
        #[arg(short, long)]
        password: Option<String>,
        /// An App Store Connect API key (.p8) to use instead of an Apple ID
        #[arg(long)]
        key: Option<PathBuf>,
        #[arg(long, requires = "key")]
        issuer: Option<String>,
        #[arg(long, requires = "key")]
        key_id: Option<String>,
        /// How to sign in. Without it, `--key` selects the API key and anything
        /// else the Apple ID password.
        #[arg(long, value_enum)]
        mode: Option<AuthMode>,
        /// Request SMS verification for accounts without a trusted Apple device.
        #[arg(long)]
        sms: bool,
    },
    /// Delete the stored credentials
    Logout,
    /// Show the stored credentials
    Status,
}

/// How to authenticate. The API key can create certificates and profiles; a
/// password session reads the portal through the private Xcode endpoint.
#[derive(clap::ValueEnum, Clone, Copy, Debug)]
enum AuthMode {
    /// API key: requires a paid Apple Developer Program membership
    Key,
    /// Password: works with any Apple ID, uses private APIs
    Password,
}

#[derive(Subcommand)]
enum SdkCmd {
    /// Install the Darwin Swift SDK from Xcode.xip, Xcode.app or a built SDK,
    /// with the developer images that Xcode carries
    Install {
        /// Path to Xcode.xip, Xcode.app, or darwin.xtoolsdk; an Xcode found in
        /// $XTOOL_XCODE, this folder or ~/Downloads is offered when omitted
        path: Option<PathBuf>,
        /// Accepted for older scripts: every SDK keeps only the files it uses
        #[arg(long, hide = true)]
        slim: bool,
    },
    /// Update the installed Darwin Swift SDK in place
    Update,
    /// Import SDKs from any Xcode into the installed bundle's pool
    Import {
        /// Path to Xcode.xip, Xcode.app, or an older Xcode's .dmg
        path: PathBuf,
        /// SDK to import (`iphoneos`, `iphonesimulator`, `macosx`); every one
        /// the source carries when omitted
        #[arg(long = "sdk")]
        sdks: Vec<String>,
    },
    /// Choose the SDK version a platform builds with
    Use {
        /// SDK name: `iphoneos`, `iphonesimulator`, `macosx`
        name: String,
        /// The version to make active, as `xtool sdk list` prints it
        version: String,
    },
    /// Remove the Darwin Swift SDK
    Remove,
    /// Build the Darwin SDK from Xcode.xip
    Build {
        /// Path to Xcode.xip or Xcode.app
        path: PathBuf,
        /// Output directory
        output_dir: PathBuf,
    },
    /// Get the status of the Darwin Swift SDK
    Status,
    /// List SDKs registered with SwiftPM
    List,
    /// Build Apple's ld64 here, the linker armv7 apps need. It is fetched
    /// from cctools-port at a pinned commit and is not part of xtool
    Ld64 {
        /// Build it again even when one is installed
        #[arg(long)]
        force: bool,
    },
}

#[derive(Subcommand)]
enum DevCmd {
    /// Compile and package the app
    Build {
        #[arg(short, long, default_value = "debug")]
        configuration: String,
        /// Write an .ipa next to the .app
        #[arg(short, long)]
        ipa: bool,
        /// Select a provisioning profile and identity, then sign the bundle
        #[arg(short, long)]
        sign: bool,
        /// The target triple / Swift SDK to build for
        #[arg(long, default_value = toolchain::IOS_TRIPLE)]
        triple: String,
    },
    /// Build and install on the device
    Run {
        #[arg(short, long, default_value = "debug")]
        configuration: String,
        #[command(flatten)]
        conn: Connection,
    },
    /// Run the build server sourcekit-lsp reads iOS build settings from
    BuildServer {
        /// The target triple / Swift SDK to serve
        #[arg(long, default_value = toolchain::IOS_TRIPLE)]
        triple: String,
    },
    /// Generate the Xcode project an editor opens
    GenerateXcodeProject {
        /// Skip writing the build-server configuration
        #[arg(long)]
        skip_lsp: bool,
    },
}

#[derive(Subcommand)]
enum ProjectCmd {
    /// List the project's targets
    List {
        /// The .xcodeproj to read; the one in this directory when omitted
        path: Option<PathBuf>,
    },
    /// Show one target's build settings
    Info {
        /// The .xcodeproj to read; the one in this directory when omitted
        path: Option<PathBuf>,
        /// The target to describe; the app target when omitted
        #[arg(short, long)]
        target: Option<String>,
        /// The configuration to describe; the project's default when omitted
        #[arg(short, long)]
        configuration: Option<String>,
    },
    /// Compile, link and bundle the app target
    Build {
        /// The .xcodeproj to build; the one in this directory when omitted
        path: Option<PathBuf>,
        /// The target to build; the app target when omitted
        #[arg(short, long)]
        target: Option<String>,
        /// The configuration to build; the project's default when omitted
        #[arg(short, long)]
        configuration: Option<String>,
        /// Where the built bundle goes
        #[arg(long, default_value = "xtool")]
        out: PathBuf,
        /// Zip the bundle as an .ipa as well
        #[arg(long)]
        ipa: bool,
        /// Select a provisioning profile and identity, then sign the bundle
        #[arg(short, long)]
        sign: bool,
        /// Install on the device after building
        #[arg(short, long)]
        install: bool,
        /// Run every build step, as a build after Xcode's Clean Build Folder
        /// does, rather than the steps whose inputs changed since the last
        /// build in --out; the package checkouts there are kept
        #[arg(long)]
        clean: bool,
        /// The architecture to build, over the target's ARCHS: arm64, or
        /// armv7 and armv7s for devices that stop at iOS 10
        #[arg(long)]
        arch: Option<String>,
        /// The pool's iPhoneOS SDK version to build with, as `xtool sdk list`
        /// prints it; for armv7, the newest that carries it when omitted
        #[arg(long)]
        sdk: Option<String>,
        #[command(flatten)]
        conn: Connection,
    },
}

#[derive(Subcommand)]
enum DsCmd {
    /// Interact with development teams
    Teams {
        #[command(subcommand)]
        command: Option<DsListCmd>,
    },
    /// Interact with certificates
    Certificates {
        #[command(subcommand)]
        command: Option<DsListCmd>,
    },
    /// Interact with bundle identifiers
    Identifiers {
        #[command(subcommand)]
        command: Option<DsListCmd>,
    },
    /// Interact with devices
    Devices {
        #[command(subcommand)]
        command: Option<DsListCmd>,
    },
    /// Register this computer's connected device with the developer portal
    Register,
    /// Interact with provisioning profiles
    Profiles {
        #[command(subcommand)]
        command: Option<DsListCmd>,
    },
    /// Show the one-time-password data used for the legacy portal
    Anisette,
}

/// Listing is all these groups do, and it is their default: `ds devices` and
/// `ds devices list` are the same command.
#[derive(Subcommand)]
enum DsListCmd {
    /// List them
    List,
}

#[derive(Subcommand)]
enum DdiCmd {
    /// Report the mounted image and developer mode
    Status,
    /// `mount` with a Restore folder; kept for the commands written before
    #[command(hide = true)]
    MountPersonalized {
        directory: PathBuf,
        #[command(flatten)]
        conn: Connection,
    },
    /// Mount the developer image the device needs: the stored one for its
    /// iOS release when none is named. Commands that need it mount it
    /// themselves
    Mount {
        /// A Restore folder, or a classic DeveloperDiskImage.dmg
        image: Option<PathBuf>,
        /// The classic image's signature file; defaults to <image>.signature
        #[arg(long)]
        signature: Option<PathBuf>,
        #[command(flatten)]
        conn: Connection,
    },
    /// Store the developer images an Xcode carries, from its .xip, .dmg or
    /// .app, XcodeSystemResources.pkg, iOS_DDI.dmg or a Restore folder.
    /// `xtool sdk install` and `sdk import` do this for their Xcode
    Import { path: PathBuf },
    /// Unmount a developer disk image
    Unmount {
        #[arg(default_value = "/System/Library/Developer/CoreSimulator/Volumes/iOS_Developer")]
        mount_path: String,
        #[command(flatten)]
        conn: Connection,
    },
}

#[derive(Subcommand)]
enum ProfileCmd {
    /// List the profiles installed on the device
    List {
        #[command(flatten)]
        conn: Connection,
    },
    /// Install a .mobileprovision file on the device
    Install {
        path: PathBuf,
        #[command(flatten)]
        conn: Connection,
    },
    /// Remove a profile by UUID
    Remove {
        uuid: String,
        #[command(flatten)]
        conn: Connection,
    },
}

/// Which device to talk to. Mirrors upstream: a UDID, or a connection type.
#[derive(Args, Clone, Default)]
struct Connection {
    #[arg(short = 'u', long)]
    udid: Option<String>,
    #[arg(long)]
    usb: bool,
    #[arg(long)]
    network: bool,
    #[arg(long)]
    all: bool,
}

impl Connection {
    /// The UDID to connect to, resolved from the flags.
    fn target(&self) -> Result<Option<String>> {
        if let Some(udid) = &self.udid {
            return Ok(Some(udid.clone()));
        }
        let mode = if self.usb {
            Some("USB")
        } else if self.network {
            Some("Network")
        } else {
            None
        };
        let mut matches = mobdev::usbmux::devices()?
            .into_iter()
            .filter(|d| mode.is_none_or(|mode| d.connection_type.eq_ignore_ascii_case(mode)))
            .collect::<Vec<_>>();
        matches.sort_by_key(|d| d.device_id);
        matches.dedup_by(|a, b| a.udid == b.udid);
        match matches.len() {
            0 if mode.is_none() => Ok(None),
            0 => anyhow::bail!("no {} devices attached", mode.unwrap()),
            1 => Ok(Some(matches.remove(0).udid)),
            n => anyhow::bail!("{n} devices attached; pass --udid"),
        }
    }
}

/// Run blocking device work off the async runtime.
async fn on_device<T: Send + 'static>(
    f: impl FnOnce() -> XResult<T> + Send + 'static,
) -> Result<T> {
    tokio::task::spawn_blocking(f)
        .await
        .context("device work panicked")?
        .map_err(Into::into)
}

/// Run the `xtool` command line.
pub async fn run() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "warn,xtool=info".into()),
        )
        .with_target(false)
        .init();

    match Cli::parse().command {
        Command::Setup => setup().await,
        Command::InstallLinks { remove } => install_links(remove),
        Command::AnisetteWorker { listen } => {
            gs::anisette::helper::worker(&listen).await?;
            Ok(())
        }
        Command::Auth { cmd } => {
            auth(cmd.unwrap_or(AuthCmd::Login {
                username: None,
                password: None,
                key: None,
                issuer: None,
                key_id: None,
                mode: None,
                sms: false,
            }))
            .await
        }
        Command::Sdk { cmd } => {
            manage_sdk(cmd.unwrap_or(SdkCmd::Install {
                path: None,
                slim: false,
            }))
            .await
        }
        Command::New { name, skip_setup } => new(name, skip_setup),
        Command::Dev { cmd } => {
            dev(cmd.unwrap_or(DevCmd::Run {
                configuration: "debug".to_owned(),
                conn: Connection::default(),
            }))
            .await
        }
        Command::Project { cmd } => project(cmd.unwrap_or(ProjectCmd::List { path: None })).await,
        Command::Mig { args } => run_as("mig", &args).await,
        Command::Actool { args } => run_as("actool", &args).await,
        Command::Metal { args } => run_as("metal", &args).await,
        Command::Metallib { args } => run_as("metallib", &args).await,
        Command::Xcstringstool { args } => run_as("xcstringstool", &args).await,
        Command::Ibtool { args } => run_as("ibtool", &args).await,
        Command::Cc { args } => run_as("cc", &args).await,
        Command::Xcodebuild { args } => run_as("xcodebuild", &args).await,
        Command::Xcrun { args } => run_as("xcrun", &args).await,
        Command::XcodeSelect { args } => run_as("xcode-select", &args).await,
        Command::SwVers { args } => run_as("sw_vers", &args).await,
        Command::PlistBuddy { args } => run_as("plistbuddy", &args).await,
        Command::ResourceTool { tool, args } => resource_tool(&tool, &args),
        Command::Genstrings { args } => xkit::genstrings::run(&args).map_err(anyhow::Error::from),
        Command::Ds { cmd } => ds(cmd).await,
        Command::Devices {
            conn,
            wait,
            no_wait,
        } => devices(conn, wait && !no_wait).await,
        Command::Install { path, conn } => install(path, conn).await,
        Command::Uninstall { bundle_id, conn } => uninstall(bundle_id, conn).await,
        Command::Launch {
            bundle_id,
            args,
            conn,
            console,
        } => launch(bundle_id, args, conn, console).await,
        Command::Apps { conn } => apps(conn).await,
        Command::Logs { conn, grep } => logs(conn, grep).await,
        Command::Container {
            conn,
            bundle_id,
            path,
        } => container(conn, bundle_id, path).await,
        Command::Tunnel { conn } => tunnel(conn).await,
        Command::Rsd { conn } => rsd(conn).await,
        Command::Crash { cmd } => crash(cmd).await,
        Command::Symbols { cmd } => symbols(cmd).await,
        Command::Debug { cmd } => debug(cmd).await,
        Command::Ddi { cmd } => ddi(cmd).await,
        Command::Profile { cmd } => profile(cmd).await,
        Command::Unpair { udid } => unpair(udid).await,
    }
}

/// Report everything the toolchain needs, and what is missing.
async fn setup() -> Result<()> {
    println!("Swift toolchain");
    match toolchain::swift_version() {
        Ok((major, minor, patch)) => println!("  swift {major}.{minor}.{patch}"),
        Err(e) => println!("  missing: {e}"),
    }
    println!("Darwin SDK");
    match sdk::DarwinSDK::current() {
        Ok(Some(installed)) => {
            let stale = if installed.is_up_to_date() {
                ""
            } else {
                ", out of date"
            };
            println!(
                "  {} ({} {},{stale})",
                installed.bundle.display(),
                installed.flavor,
                installed.version
            );
        }
        Ok(None) => println!("  not installed; run `xtool sdk install <Xcode.xip>`"),
        Err(e) => println!("  unknown: {e}"),
    }
    println!("Developer images");
    match xkit::ddistore::stored() {
        Ok(stored) if stored.is_empty() => println!(
            "  none; `xtool sdk install` stores your Xcode's, or `xtool ddi import <Xcode>`"
        ),
        Ok(stored) => println!("  {}", stored.describe()),
        Err(e) => println!("  unknown: {e}"),
    }
    println!("ld64 (armv7 links only)");
    match xkit::ld64::find() {
        Some(found) => println!("  ld64-{} at {}", found.version, found.path.display()),
        None => println!("  not found; `xtool sdk ld64` builds Apple's linker here"),
    }
    println!("Swift SDKs");
    match toolchain::sdk_list() {
        Ok(sdks) if sdks.is_empty() => println!("  none; run `xtool sdk install <Xcode.xip>`"),
        Ok(sdks) => {
            for sdk in sdks {
                println!("  {sdk}");
            }
        }
        Err(e) => println!("  unknown: {e}"),
    }
    println!("usbmuxd: {}", describe(mobdev::usbmux::devices()));
    match paths::anisette_url() {
        Some(url) => println!("anisette: {url} (external server)"),
        None => match paths::anisette_command()? {
            Some(command) => println!("anisette: local helper ({})", command[0]),
            None => match paths::anisette_local()? {
                Some(local) => println!("anisette: local sandbox ({})", local.server.display()),
                None => println!("anisette: not configured — see docs/LOCAL_ANISETTE.md"),
            },
        },
    }
    let token = ds::AuthToken::load()?;
    println!(
        "credentials: {}",
        match &token {
            Some(token) => token.describe(),
            None => "none; run `xtool auth login`".to_owned(),
        }
    );
    if token.as_ref().is_some_and(|t| t.is_expired()) {
        println!("  the session token has expired; sign in again");
    }
    Ok(())
}

fn describe<T>(result: XResult<Vec<T>>) -> String {
    match result {
        Ok(devices) => format!("reachable ({} device(s) attached)", devices.len()),
        Err(e) => format!("unreachable: {e}"),
    }
}

async fn auth(cmd: AuthCmd) -> Result<()> {
    match cmd {
        AuthCmd::Login {
            username,
            password,
            key,
            issuer,
            key_id,
            mode,
            sms,
        } => {
            // An explicit mode is a request, not a hint: silently signing in the
            // other way would save credentials the user did not ask for.
            let use_key = match mode {
                Some(AuthMode::Key) => true,
                Some(AuthMode::Password) => false,
                None => key.is_some(),
            };
            if use_key {
                let path = key.context("signing in with a key needs --key <key.p8>")?;
                let pem = std::fs::read_to_string(&path)
                    .with_context(|| format!("cannot read {}", path.display()))?;
                let token = ds::AuthToken::key(
                    key_id.context("--key-id is required with --key")?,
                    issuer.context("--issuer is required with --key")?,
                    pem,
                );
                println!("credentials saved to {}", token.save()?.display());
                return Ok(());
            }
            let username = match username {
                Some(name) => name,
                None => dialoguer::Input::<String>::new()
                    .with_prompt("Apple ID")
                    .interact_text()?,
            };
            let password = match password {
                Some(password) => password,
                None => dialoguer::Password::new()
                    .with_prompt("Password")
                    .interact()?,
            };
            let client = gs::GrandSlamClient::new()?;
            let mut prompt = Prompt { sms };
            let login = gs::login(&client, &username, &password, &mut prompt).await?;
            let app = gs::apptokens::xcode_token(&client, &login).await?;
            let mut token = ds::AuthToken::xcode_session(
                username.to_lowercase(),
                login.adsid.clone(),
                app.value.clone(),
                app.expiry,
            );
            token.save()?;
            println!("signed in as {}", login.adsid);
            // The team decides which certificates and profiles you can use.
            let teams = ds::LegacyClient::new()?
                .list_teams(&login.adsid, &app.value)
                .await?;
            match teams.as_slice() {
                [] => println!("this Apple ID is not enrolled in the Developer Program"),
                [only] => token.set_team_id(&only.id),
                many => {
                    let labels: Vec<String> = many
                        .iter()
                        .map(|t| format!("{} ({})", t.name, t.id))
                        .collect();
                    let index = dialoguer::Select::new()
                        .with_prompt("Development team")
                        .items(&labels)
                        .default(0)
                        .interact()?;
                    token.set_team_id(&many[index].id);
                }
            }
            println!("credentials saved to {}", token.save()?.display());
            Ok(())
        }
        AuthCmd::Logout => {
            ds::AuthToken::delete()?;
            println!("signed out");
            Ok(())
        }
        AuthCmd::Status => {
            match ds::AuthToken::load()? {
                Some(token) => {
                    println!("{}", token.describe());
                    if token.is_expired() {
                        println!("expired; run `xtool auth login`");
                    }
                }
                None => println!("not signed in"),
            }
            Ok(())
        }
    }
}

/// Manage the Darwin Swift SDK: the artifact bundle SwiftPM scans in
/// `$XDG_CONFIG_HOME/swiftpm/swift-sdks`, built from an Xcode installer.
async fn manage_sdk(cmd: SdkCmd) -> Result<()> {
    match cmd {
        SdkCmd::Install { path, slim: _ } => {
            let path = match path {
                Some(path) => path,
                None => {
                    let mut prompt = dialoguer::Input::<String>::new()
                        .with_prompt("Path to Xcode.xip, Xcode.app, or darwin.xtoolsdk");
                    if let Some(found) = find_xcode().into_iter().next() {
                        prompt = prompt.default(found.display().to_string());
                    }
                    PathBuf::from(prompt.interact_text()?)
                }
            };
            // Built inside SwiftPM's SDKs directory and moved into place at the
            // end, so the compiler never sees a half-written bundle.
            let bundle = sdk::TemporaryBundle::prepare()?;
            if path.extension().is_some_and(|ext| ext == "xtoolsdk") {
                println!("Installing prebuilt SDK...");
                bundle.adopt(&path)?;
            } else {
                // Validate the input before the existing SDK is removed.
                let input = sdk::Input::detect(&path)?;
                // Only the files the SDK uses are kept; no copy of Xcode.
                let mode = sdk::Mode::BuildSlim;
                let overrides = sdk::Overrides::from_env();
                sdk::Builder {
                    input,
                    output: bundle.url.clone(),
                    mode,
                    overrides,
                }
                .build()
                .await?;
            }
            if let Some(existing) = sdk::DarwinSDK::current()? {
                // What the pool imported stays: the new bundle takes it over.
                let kept = sdk::carry_pool(&existing.bundle, &bundle.url)?;
                if !kept.is_empty() {
                    println!("Keeping imported SDKs: {}", kept.join(", "));
                }
                println!("Removing existing SDK...");
                existing.remove()?;
            }
            bundle.install().await?;
            reapply_selection()?;
        }
        SdkCmd::Update => {
            let Some(existing) = sdk::DarwinSDK::current()? else {
                anyhow::bail!("Could not locate existing SDK; cannot perform update.");
            };
            let xcode = existing.bundle.join("Xcode.app");
            if !xcode.is_dir() {
                anyhow::bail!(
                    "The installed SDK was built in 'slim' mode and cannot be updated in place. \
                     Please install a new copy with `xtool sdk install`."
                );
            }
            let bundle = sdk::TemporaryBundle::prepare()?;
            let input = sdk::Input::detect(&xcode)?;
            let overrides = sdk::Overrides::from_env();
            sdk::Builder {
                input,
                output: bundle.url.clone(),
                mode: sdk::Mode::Update,
                overrides,
            }
            .build()
            .await?;
            // The Xcode.app the bundle owns is what the new files hard-link to,
            // so it moves to the new bundle with them.
            std::fs::rename(&xcode, bundle.url.join("Xcode.app"))?;
            existing.remove()?;
            bundle.install().await?;
            reapply_selection()?;
            println!("Updated SDK");
        }
        SdkCmd::Import { path, sdks } => {
            let Some(installed) = sdk::DarwinSDK::current()? else {
                anyhow::bail!(
                    "No Darwin SDK is installed to import into; run `xtool sdk install <Xcode.xip>` first"
                );
            };
            let platforms = if sdks.is_empty() {
                sdk::Platform::ALL.to_vec()
            } else {
                sdks.iter()
                    .map(|name| sdk_platform(name))
                    .collect::<Result<_>>()?
            };
            let importer = sdk::Importer {
                input: sdk::Input::detect(&path)?,
                bundle: &installed.bundle,
                platforms: &platforms,
            };
            for (platform, pool) in importer.import()? {
                println!("{}: {}", platform.name(), pool.join(", "));
            }
        }
        SdkCmd::Use { name, version } => {
            let Some(installed) = sdk::DarwinSDK::current()? else {
                anyhow::bail!(
                    "No Darwin SDK is installed; run `xtool sdk install <Xcode.xip>` first"
                );
            };
            let platform = sdk_platform(&name)?;
            sdk::use_version(&installed.bundle, platform, &version)?;
            println!(
                "{} builds with {}{} from now on",
                platform.name(),
                platform.platform_dir(),
                version
            );
        }
        SdkCmd::Remove => {
            let Some(installed) = sdk::DarwinSDK::current()? else {
                anyhow::bail!("Cannot remove SDK: no Darwin SDK installed");
            };
            installed.remove()?;
            println!("Uninstalled SDK");
        }
        SdkCmd::Build { path, output_dir } => {
            let input = sdk::Input::detect(&path)?;
            let output = output_dir.join("darwin.xtoolsdk");
            let overrides = sdk::Overrides::from_env();
            sdk::Builder {
                input,
                output: output.clone(),
                mode: sdk::Mode::BuildSlim,
                overrides,
            }
            .build()
            .await?;
            println!(
                "Built SDK at {}. You can install it with `xtool sdk install`.",
                output.display()
            );
        }
        SdkCmd::Ld64 { force } => {
            if !force {
                if let Some(found) = xkit::ld64::find() {
                    println!(
                        "ld64-{} at {} links {}",
                        found.version,
                        found.path.display(),
                        found.archs.join(" ")
                    );
                    println!("(--force builds the pinned cctools-port again)");
                    return Ok(());
                }
            }
            println!(
                "Building Apple's ld64 from {} at {}.",
                xkit::ld64::SOURCE,
                xkit::ld64::COMMIT
            );
            println!(
                "It is Apple's code under the Apple Public Source License 2.0, built on this \
                 machine for your use; xtool does not ship it."
            );
            let work = paths::cache()?.join("ld64-build");
            let built = xkit::ld64::build(&work, |step| println!("[ld64] {step}"))?;
            let _ = std::fs::remove_dir_all(&work);
            println!("ld64-{} links {}", built.version, built.archs.join(" "));
        }
        SdkCmd::Status => match sdk::DarwinSDK::current()? {
            Some(installed) => {
                println!("Darwin SDK is installed");
                println!("  Path: {}", installed.bundle.display());
                println!("  Flavor: {}", installed.flavor);
                println!("  Version: {}", installed.version);
            }
            None => println!("Not installed"),
        },
        // The pool's own view: every SDK version installed, the active one
        // named, then SwiftPM's list, which includes the Darwin bundle.
        SdkCmd::List => {
            if let Some(installed) = sdk::DarwinSDK::current()? {
                for platform in sdk::Platform::ALL {
                    let pool = sdk::versions(&installed.bundle, platform).unwrap_or_default();
                    let active =
                        sdk::active_version(&installed.bundle, platform).unwrap_or_default();
                    let pool = pool
                        .iter()
                        .map(|version| {
                            // Which devices a version builds for is its
                            // architectures, so the device SDKs name them.
                            let archs = (platform == sdk::Platform::PhoneOs)
                                .then(|| sdk::sdk_for_listing(&installed.bundle, version))
                                .flatten();
                            let mut notes = Vec::new();
                            if *version == active {
                                notes.push("active".to_owned());
                            }
                            notes.extend(archs);
                            if notes.is_empty() {
                                version.clone()
                            } else {
                                format!("{version} ({})", notes.join("; "))
                            }
                        })
                        .collect::<Vec<_>>()
                        .join(", ");
                    let pool = if pool.is_empty() {
                        "nothing imported".to_owned()
                    } else {
                        pool
                    };
                    println!("{}: {pool}", platform.name());
                }
            }
            for name in toolchain::sdk_list()? {
                println!("{name}");
            }
        }
    }
    Ok(())
}

/// The SDK name a command takes: `iphoneos`, `iphonesimulator`, `macosx`.
fn sdk_platform(name: &str) -> Result<sdk::Platform> {
    sdk::Platform::parse(name).ok_or_else(|| {
        anyhow::anyhow!("unknown SDK '{name}'; name iphoneos, iphonesimulator or macosx")
    })
}

/// Make a rebuilt bundle answer with the pool's choice. `install` and `update`
/// write a fresh `swift-sdk.json`, and the version `xtool sdk use` named
/// belongs to the pool, not to the build that made it.
fn reapply_selection() -> Result<()> {
    if let Some(installed) = sdk::DarwinSDK::current()? {
        sdk::apply_saved_selection(&installed.bundle)?;
    }
    Ok(())
}

/// A SwiftPM package that `xtool dev` can build.
fn new(name: Option<String>, skip_setup: bool) -> Result<()> {
    if !skip_setup {
        // Upstream runs the missing setup steps first; all we can do offline is
        // say what is missing.
        match sdk::DarwinSDK::current() {
            Ok(Some(_)) => {}
            Ok(None) => {
                println!("note: no Darwin SDK is installed; run `xtool sdk install <Xcode.xip>`")
            }
            Err(e) => println!("note: {e}"),
        }
    }

    let name = match name {
        Some(name) => name,
        None => dialoguer::Input::<String>::new()
            .with_prompt("Package name")
            .interact_text()?,
    };
    validate_name(&name)?;
    let root = PathBuf::from(&name);
    if root.exists() {
        anyhow::bail!("Cannot create {name}: a file already exists at that path.");
    }
    println!("Creating package: {name}");

    // Swift module names cannot contain '-', which package names can.
    let module = name.replace('-', "_");
    let files = [
        (
            PathBuf::from("Package.swift"),
            format!(
                "// swift-tools-version: 6.0\n\n\
                 import PackageDescription\n\n\
                 let package = Package(\n\
                 \x20   name: \"{name}\",\n\
                 \x20   platforms: [\n\
                 \x20       .iOS(.v17),\n\
                 \x20       .macOS(.v14),\n\
                 \x20   ],\n\
                 \x20   products: [\n\
                 \x20       // An xtool project contains exactly one library product,\n\
                 \x20       // representing the main app. `xtool dev` synthesises the\n\
                 \x20       // executable target that carries it onto the device.\n\
                 \x20       .library(\n\
                 \x20           name: \"{module}\",\n\
                 \x20           targets: [\"{module}\"]\n\
                 \x20       ),\n\
                 \x20   ],\n\
                 \x20   targets: [\n\
                 \x20       .target(\n\
                 \x20           name: \"{module}\"\n\
                 \x20       ),\n\
                 \x20   ]\n\
                 )\n"
            ),
        ),
        (
            PathBuf::from("xtool.yml"),
            format!("version: 1\nbundleID: com.example.{name}\n"),
        ),
        (
            PathBuf::from(".gitignore"),
            ".DS_Store\n/.build\n/Packages\nxcuserdata/\nDerivedData/\n\
             .swiftpm/configuration/registries.json\n\
             .swiftpm/xcode/package.xcworkspace/contents.xcworkspacedata\n\
             .netrc\n\n/xtool\n"
                .to_owned(),
        ),
        (
            PathBuf::from(format!("Sources/{module}/{module}App.swift")),
            format!(
                "import SwiftUI\n\n\
                 @main\n\
                 struct {module}App: App {{\n\
                 \x20   var body: some Scene {{\n\
                 \x20       WindowGroup {{\n\
                 \x20           ContentView()\n\
                 \x20       }}\n\
                 \x20   }}\n\
                 }}\n"
            ),
        ),
        (
            PathBuf::from(format!("Sources/{module}/ContentView.swift")),
            "import SwiftUI\n\n\
             struct ContentView: View {\n\
             \x20   var body: some View {\n\
             \x20       VStack {\n\
             \x20           Image(systemName: \"globe\")\n\
             \x20               .imageScale(.large)\n\
             \x20               .foregroundStyle(.tint)\n\
             \x20           Text(\"Hello, world!\")\n\
             \x20       }\n\
             \x20       .padding()\n\
             \x20   }\n\
             }\n"
            .to_owned(),
        ),
    ];

    for (path, text) in &files {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(root.join(parent))?;
        }
        println!("Creating {}", path.display());
        std::fs::write(root.join(path), text)?;
    }

    // Editors find the iOS build settings through the build server.
    let bsp = toolchain::swift_supports_bsp().unwrap_or(false);
    lsp::ensure(&root, toolchain::IOS_TRIPLE, bsp, false)?;

    println!("\nFinished generating project {name}. Next steps:");
    println!("- Enter the directory with `cd {name}`");
    println!("- Build and run with `xtool dev`");
    Ok(())
}

/// Upstream's rule: `[a-zA-Z_][a-zA-Z0-9_-]*`. A name SwiftPM will not accept
/// is caught here rather than by a `swift package` failure three steps later.
fn validate_name(name: &str) -> Result<()> {
    let first = name.chars().next().unwrap_or_default();
    if !(first.is_ascii_alphabetic() || first == '_') {
        anyhow::bail!(
            "Package name '{name}' is invalid. The package name must start with \
             one of [a-z, A-Z, _]. Found '{first}'."
        );
    }
    if let Some(bad) = name
        .chars()
        .find(|c| !(c.is_ascii_alphanumeric() || *c == '_' || *c == '-'))
    {
        anyhow::bail!(
            "Package name '{name}' is invalid. The package name may only contain \
             [a-z, A-Z, 0-9, _, -]. Found '{bad}'."
        );
    }
    Ok(())
}

/// The app metadata `xtool.yml` describes, resolved for one product.
struct Target {
    product: String,
    bundle_id: String,
    schema: pack::PackSchema,
    products: Vec<String>,
    /// The app is declared as a library product, so its executable is generated.
    library: bool,
    min_os: String,
}

fn target() -> Result<Target> {
    let root = Path::new(".");
    if !toolchain::has_manifest(root) {
        anyhow::bail!(
            "Could not find Package.swift in the current directory; run xtool from \
             the root of a SwiftPM project (create one with `xtool new`).",
        );
    }
    let schema = pack::PackSchema::load_or_default(root)?.validated()?;
    let libraries = toolchain::swift_library_products(root).unwrap_or_default();
    let executables = toolchain::swift_executables(root)?;
    let product = schema
        .product
        .clone()
        .or_else(|| libraries.first().cloned())
        .or_else(|| executables.first().cloned())
        .ok_or_else(|| {
            anyhow::anyhow!("Package.swift declares no products for xtool to package")
        })?;
    let bundle_id = schema.bundle_id_for(&product);
    let min_os = toolchain::swift_deployment_target(root)?;
    let products = toolchain::swift_products(root)?;
    Ok(Target {
        library: libraries.contains(&product),
        product,
        bundle_id,
        schema,
        products,
        min_os,
    })
}

fn parse_configuration(text: &str) -> Result<toolchain::Configuration> {
    match text.to_ascii_lowercase().as_str() {
        "debug" => Ok(toolchain::Configuration::Debug),
        "release" => Ok(toolchain::Configuration::Release),
        other => anyhow::bail!("unknown configuration '{other}'; use debug or release"),
    }
}

/// Write the build-server configuration editors read, announcing it once.
fn ensure_lsp(root: &Path, triple: &str, skip: bool) -> Result<()> {
    let bsp = toolchain::swift_supports_bsp().unwrap_or(false);
    if let Some(path) = lsp::ensure(root, triple, bsp, skip)? {
        println!(
            "[LSP] Created {} for enhanced IDE support. You may need to restart \
             your editor for the change to take effect.\n\
             \x20     You can disable this with `skipLSP: true` in xtool.yml.",
            path.display()
        );
    }
    Ok(())
}

/// Build, sign on request, and package into `./xtool`. Signing happens before
/// the `.ipa` is written, so the archive carries the signature, not the bytes
/// underneath it.
async fn build_app(
    config: toolchain::Configuration,
    ipa: bool,
    triple: &str,
    sign: bool,
) -> Result<(pack::AppBundle, Target)> {
    let target = target()?;
    let root = Path::new(".");
    if let Ok(Some(installed)) = sdk::DarwinSDK::current() {
        arm_macro_servers(&installed);
    }

    // Editors read the iOS build settings from the build server, so the config
    // that points at it belongs to the build, not to a one-time setup step.
    ensure_lsp(root, triple, target.schema.skip_lsp.unwrap_or(false))?;

    println!(
        "building {} ({}) for {}",
        target.product,
        config.as_str(),
        triple
    );
    let binary = if target.library {
        // SwiftPM cannot build an iOS app, so the executable target that carries
        // the app library onto the device is generated for the build.
        let builder = pack::Builder::generate(root, &target.product, &target.min_os)?;
        toolchain::build_with(
            root,
            &builder.dir,
            triple,
            config,
            &builder.target,
            &[
                "--scratch-path".to_owned(),
                ".build".to_owned(),
                // Resolving here would rewrite the root package's dependencies
                // down to the builder's (empty) set.
                "--disable-automatic-resolution".to_owned(),
            ],
        )?
    } else {
        if target.products.len() > 1 && target.schema.product.is_none() {
            println!(
                "note: Package.swift has {} products; packaging {}. Set `product:` in xtool.yml to choose.",
                target.products.len(),
                target.product
            );
        }
        toolchain::build(root, triple, config, &target.product, &[])?
    };

    let build = pack::build_number();
    // SwiftPM lays resource bundles and dynamic libraries next to the built
    // executable; they have to travel inside the app bundle.
    let products = pack::swift_build_products(binary.parent().unwrap_or(Path::new(".")))?;
    let mut resources: Vec<PathBuf> = target
        .schema
        .resources
        .clone()
        .unwrap_or_default()
        .into_iter()
        .map(PathBuf::from)
        .collect();
    resources.extend(products.bundles);
    let info = pack::AppInfo {
        bundle_id: &target.bundle_id,
        name: &target.product,
        executable: &target.product,
        version: "1.0",
        build: &build,
        min_os: &target.min_os,
        icon: target.schema.icon_path.as_deref(),
        info_path: target.schema.info_path.as_deref(),
    };
    // App extensions are built the same way and land in PlugIns/, each with its
    // own bundle ID, Info.plist and entitlements.
    let mut embedded: Vec<(String, PathBuf)> = Vec::new();
    for extension in target.schema.extensions.clone().unwrap_or_default() {
        println!("building {} ({})", extension.product, config.as_str());
        let binary = toolchain::build(root, triple, config, &extension.product, &[])?;
        let appex = pack::assemble_extension(
            Path::new("xtool"),
            &target.bundle_id,
            &extension,
            &binary,
            &target.min_os,
            &build,
        )?;
        embedded.push((format!("{}.appex", appex.name), appex.dir));
    }

    let app = pack::assemble_app(
        Path::new("xtool"),
        &target.product,
        &binary,
        &info,
        &resources,
        &embedded,
        &products.frameworks,
    )?;

    // Signing reads the entitlements from the bundle, under the name Xcode uses.
    if let Some(path) = target.schema.entitlements_path.as_deref() {
        std::fs::copy(
            path,
            app.dir.join(format!("{}.entitlements", target.product)),
        )
        .map_err(|e| anyhow::anyhow!("cannot read entitlements {path}: {e}"))?;
    }
    if sign {
        let udid = Connection::default().target()?;
        sign_the_app(&app.dir, &target.bundle_id, udid.as_deref()).await?;
    }
    let mut out = app.dir.clone();
    if ipa {
        out = Path::new("xtool").join(format!("{}.ipa", target.product));
        pack::write_ipa(&app, &out)?;
    }
    println!("Wrote to {}", out.display());
    Ok((app, target))
}

/// Zip a built `.app` into a scratch `.ipa` for a single install. The caller
/// removes the file: an install wants a `.ipa` on disk, not in the project.
fn stage_ipa(app_dir: &Path) -> Result<PathBuf> {
    let out = std::env::temp_dir().join(format!(
        "xtool-{}-{}.ipa",
        app_dir
            .file_stem()
            .unwrap_or_default()
            .to_string_lossy()
            .replace(' ', "_"),
        uuid::Uuid::new_v4()
    ));
    pack::write_ipa_at(app_dir, &out)?;
    Ok(out)
}

/// Sign a built bundle with the profile and identity that cover it, pulling the
/// profiles from the developer account the caller signed in to.
/// Profiles downloaded before, kept like Xcode keeps them, so signing again
/// needs no round trip to Apple while one still fits and has time left.
fn profile_cache() -> Option<std::path::PathBuf> {
    xkit::paths::cache().ok().map(|d| d.join("profiles"))
}

fn cached_profiles(min_left_secs: i64) -> Vec<model::Mobileprovision> {
    let Some(dir) = profile_cache() else {
        return Vec::new();
    };
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return Vec::new();
    };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    entries
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x == "mobileprovision"))
        .filter_map(|e| model::Mobileprovision::from_path(&e.path()).ok())
        .filter(|p| !p.is_expired(now + min_left_secs))
        .collect()
}

fn remember_profiles(profiles: &[model::Mobileprovision]) {
    let Some(dir) = profile_cache() else { return };
    if std::fs::create_dir_all(&dir).is_err() {
        return;
    }
    for profile in profiles {
        let _ = std::fs::write(
            dir.join(format!("{}.mobileprovision", profile.uuid())),
            profile.der(),
        );
    }
}

async fn sign_the_app(app_dir: &Path, _bundle_id: &str, udid: Option<&str>) -> Result<()> {
    let token = ds::AuthToken::require()?;
    let identities = sign::load_identities();
    // A cached profile that still covers this app, device and identity (with
    // an hour to spare) signs it without asking Apple again.
    let cached = cached_profiles(3600);
    if !cached.is_empty() {
        if let Ok(selection) =
            sign::select_bundle_tree(app_dir, &token.identity_id(), udid, &cached, &identities)
        {
            sign::sign_app(app_dir, &selection, true)?;
            print_signed(app_dir, &selection);
            println!("(reused a cached profile; no request to Apple)");
            return Ok(());
        }
    }
    let client = ds::AscClient::from_token(&token)?;
    let mut profiles = Vec::new();
    for profile in client.profiles().await? {
        let Some(der) = &profile.der else { continue };
        match model::Mobileprovision::from_der(der) {
            Ok(profile) => profiles.push(profile),
            Err(e) => println!("note: skipping profile `{}`: {e}", profile.name),
        }
    }
    remember_profiles(&profiles);
    // Debug signing, because a signed app that a debugger cannot attach to is
    // useless for `dev run`; distribution signing is a release-build concern.
    let selection =
        match sign::select_bundle_tree(app_dir, &token.identity_id(), udid, &profiles, &identities)
        {
            Ok(selection) => selection,
            // Nothing on the account matches the app. Register what it needs and sign
            // with that, the way installing from Xcode provisions on the fly.
            Err(e) => {
                println!("no usable profile: {e}");
                return provision_and_sign(app_dir, &client, &token, udid).await;
            }
        };
    sign::sign_app(app_dir, &selection, true)?;
    print_signed(app_dir, &selection);
    Ok(())
}

fn print_signed(app_dir: &Path, selection: &sign::Selection) {
    println!(
        "signed {} with profile `{}` (team {}, identity `{}`)",
        app_dir.display(),
        selection.profile.name(),
        selection.identity.team_id,
        selection.identity.certificate.common_name()
    );
}

/// Register the device, the certificate, the App IDs and the profiles the bundle
/// needs, then sign it. A personal team allows one certificate and no App IDs of
/// its own, so ids are issued under `XTL-` and the bundles are rewritten to them.
async fn provision_and_sign(
    app_dir: &Path,
    client: &ds::AscClient,
    token: &ds::AuthToken,
    udid: Option<&str>,
) -> Result<()> {
    let is_free = is_free_team(token).await;
    let device = udid.map(|udid| (device_name(), udid));
    // The app-group actions live on the session's portal; an API key has no
    // route to them, exactly as upstream reaches them only with a session.
    let groups = provision::AppGroups::for_token(token)?;
    let mut confirm = |certificates: &[ds::AscCertificate]| -> XResult<bool> {
        println!(
            "a personal team allows one certificate; the portal holds: {}",
            certificates
                .iter()
                .map(|c| c.name.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        );
        confirm_on_stdin("revoke them and create a new one? [y/N] ")
    };
    let identity_id = token.identity_id();
    let portal = provision::Portal {
        client,
        identity_id: &identity_id,
        team_id: token.team_id(),
        is_free,
        groups: groups.as_ref(),
    };
    let (identity, provisioned) = provision::provision_app(
        app_dir,
        &portal,
        device.as_ref().map(|(name, udid)| (name.as_str(), *udid)),
        &mut confirm,
    )
    .await?;
    let selection = sign::Selection {
        profile: provisioned.profile,
        identity,
    };
    sign::sign_app(app_dir, &selection, true)?;
    print_signed(app_dir, &selection);
    Ok(())
}

/// A personal (free) team is limited to one certificate and no App IDs, which is
/// what makes provisioning destructive. Only an Xcode session can ask, so an API
/// key is taken to be a paid organisation.
async fn is_free_team(token: &ds::AuthToken) -> bool {
    let ds::AuthToken::XcodeSession {
        adsid,
        token: session,
        team_id,
        ..
    } = token
    else {
        return false;
    };
    let Ok(client) = ds::LegacyClient::new() else {
        return false;
    };
    match client.list_teams(adsid, session).await {
        Ok(teams) => teams
            .iter()
            .any(|team| team.is_free && team_id.as_deref().is_none_or(|id| team.id == id)),
        Err(_) => false,
    }
}

/// The name a device is registered under. Upstream uses the host's name on macOS;
/// a Linux host's name says nothing about the phone, so the fixed label is used.
fn device_name() -> String {
    "XTool Client".to_owned()
}

/// Ask on stdin; anything other than `y` declines.
fn confirm_on_stdin(prompt: &str) -> XResult<bool> {
    use std::io::Write;
    print!("{prompt}");
    std::io::stdout().flush()?;
    let mut line = String::new();
    std::io::stdin().read_line(&mut line)?;
    Ok(matches!(line.trim().to_lowercase().as_str(), "y" | "yes"))
}

async fn dev(cmd: DevCmd) -> Result<()> {
    match cmd {
        DevCmd::Build {
            configuration,
            ipa,
            sign,
            triple,
        } => {
            let config = parse_configuration(&configuration)?;
            build_app(config, ipa, &triple, sign).await?;
            Ok(())
        }
        DevCmd::Run {
            configuration,
            conn,
        } => {
            let config = parse_configuration(&configuration)?;
            let (app, target) = build_app(config, false, toolchain::IOS_TRIPLE, false).await?;
            let udid = conn.target()?;
            if !sign::is_signed(&app.dir, &target.product)? {
                sign_the_app(&app.dir, &target.bundle_id, udid.as_deref()).await?;
            }
            let staged = stage_ipa(&app.dir)?;
            let result = install_ipa(staged.clone(), udid).await;
            let _ = std::fs::remove_file(&staged);
            result
        }
        DevCmd::BuildServer { triple } => {
            if !toolchain::swift_supports_bsp()? {
                anyhow::bail!("`xtool dev build-server` requires Swift 6.4 or later");
            }
            toolchain::build_server(Path::new("."), &triple, toolchain::Configuration::Debug)?;
            Ok(())
        }
        DevCmd::GenerateXcodeProject { skip_lsp } => {
            let target = target()?;
            let root = Path::new(".");
            ensure_lsp(
                root,
                toolchain::IOS_TRIPLE,
                target.schema.skip_lsp.unwrap_or(false) || skip_lsp,
            )?;
            println!("planning {}...", target.product);
            let plan =
                xcodeproject::plan_products(root, &target.schema, &target.product, &target.min_os)?;
            let workspace = xcodeproject::generate(root, &plan)?;
            println!("Wrote to {}", workspace.display());
            Ok(())
        }
    }
}

/// The project a `project` command reads: the path it was given, else the one
/// in this directory. A `.xcworkspace` builds through the app project its
/// scheme names, which is the member carrying an app target — a CocoaPods
/// project is opened as a workspace, and its `Pods` project is the other.
fn open_project(path: Option<PathBuf>) -> Result<pbxproj::Project> {
    let path = match path {
        Some(path) if path.extension().is_some_and(|x| x == "xcworkspace") => {
            pbxproj::project_in_workspace(&path, None, None)?
        }
        Some(path) => path,
        None => pbxproj::Project::discover(Path::new("."))?,
    };
    Ok(pbxproj::Project::open(&path)?)
}

/// The short name of a target's product kind.
fn target_kind(target: &pbxproj::Target<'_>) -> String {
    match target.product_type().rsplit('.').next().unwrap_or_default() {
        "application" => "app",
        "app-extension" => "appex",
        "app-clip" => "appclip",
        "unit-test-bundle" => "unit-tests",
        "ui-test-bundle" => "ui-tests",
        "static-library" => "library",
        other => other,
    }
    .to_owned()
}

fn show(label: &str, path: Option<PathBuf>) {
    if let Some(path) = path {
        println!("  {label}: {}", path.display());
    }
}

/// The iPhoneOS SDK directory of the installed Darwin SDK, when there is one.
/// Settings expansion and `SDKROOT` file references need it; the listing works
/// without it, with those paths left where the project put them.
fn installed_sdk() -> Option<PathBuf> {
    sdk::DarwinSDK::current()
        .ok()
        .flatten()
        .and_then(|installed| {
            sdk::SdkPaths::for_triple(&installed.bundle, toolchain::IOS_TRIPLE).ok()
        })
        .map(|paths| paths.sdk)
}

/// Generate the stubs a Mach interface definition describes: what a project's
/// `.defs` build rule asks `mig` for, and what the `mig` on this build's `PATH`
/// runs.
fn mig(args: &[String]) -> Result<()> {
    xkit::mig::run(args).map_err(anyhow::Error::from)
}

fn resource_tool(tool: &str, args: &[String]) -> Result<()> {
    xkit::resourcetools::run(tool, args).map_err(anyhow::Error::from)
}

/// Answer xcodebuild's command line: Xcode's flags, xtool's build. The
/// parsing is xkit's, where the tests reach it; what the plan names is
/// built, archived, cleaned, listed or shown here.
async fn xcodebuild_cmd(args: &[String]) -> Result<()> {
    let plan = xcodebuild::xcodebuild_plan(args).map_err(anyhow::Error::from)?;
    match plan.action {
        xcodebuild::XcodebuildAction::Build { ipa, sign } => {
            project(ProjectCmd::Build {
                path: plan.project,
                target: plan.target,
                configuration: plan.configuration,
                out: plan.out,
                ipa,
                sign,
                install: false,
                clean: false,
                arch: plan.arch,
                sdk: plan.sdk_version,
                conn: Connection::default(),
            })
            .await
        }
        xcodebuild::XcodebuildAction::Clean => {
            // A clean removes the products the build wrote.
            match std::fs::remove_dir_all(&plan.out) {
                Ok(()) => println!("cleaned {}", plan.out.display()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
            Ok(())
        }
        xcodebuild::XcodebuildAction::List => {
            project(ProjectCmd::List { path: plan.project }).await
        }
        xcodebuild::XcodebuildAction::ShowSettings => {
            project(ProjectCmd::Info {
                path: plan.project,
                target: plan.target,
                configuration: plan.configuration,
            })
            .await
        }
    }
}

/// Answer xcrun's command line: the tool it names is run by xtool, with
/// xcrun's own options taken off the front first. The SDK is xtool's one
/// installed Darwin SDK: `-sdk` names which of its platforms the SDK
/// answers and the platform clang builds for; `--find` answers the path
/// of the tool `cargo install` put beside this executable, so a build
/// script that asks xcrun where a tool lives gets xtool's copy.
/// A tool xtool does not implement is the toolchain's own: `clang`, `swiftc`
/// and the rest live beside the `swift` driver, and xcrun runs them there —
/// the rule the build's xcrun shim follows.
async fn xcrun_cmd(args: &[String]) -> Result<()> {
    let mut find = false;
    let mut sdk: Option<String> = None;
    let mut show: Option<&str> = None;
    let mut index = 0;
    while index < args.len() {
        let arg = args[index].as_str();
        match arg {
            "-f" | "-find" | "--find" => find = true,
            "-sdk" | "--sdk" => {
                index += 1;
                sdk = args.get(index).cloned();
            }
            "-x" | "--export_names" | "-l" | "--log" => {}
            "--show-sdk-path" => show = Some("path"),
            "--show-sdk-version" => show = Some("version"),
            "--" => {
                index += 1;
                break;
            }
            _ if arg.starts_with("--sdk=") => sdk = Some(arg["--sdk=".len()..].to_owned()),
            _ if arg.starts_with('-') => {
                return Err(anyhow::anyhow!("xcrun: unknown option `{arg}`"));
            }
            _ => break,
        }
        index += 1;
    }
    if let Some(what) = show {
        return show_sdk(what, sdk.as_deref());
    }
    let tool = args
        .get(index)
        .ok_or_else(|| anyhow::anyhow!("xcrun: no tool named"))?;
    let rest = &args[index + 1..];
    if TOOLS.contains(&tool.as_str()) {
        return if find {
            find_tool(tool)
        } else {
            // The tool's own arguments, answered by the same dispatcher; the
            // indirection is what lets an `xcrun` name run back through it.
            // cc is the tool whose platform xcrun's `-sdk` names.
            let mut rest = rest.to_vec();
            if tool == "cc" {
                if let Some(sdk) = sdk {
                    rest.splice(0..0, ["-sdk".to_owned(), sdk]);
                }
            }
            Box::pin(run_as(tool, &rest)).await
        };
    }
    // The toolchain's tool: `swift` is usually a link into the toolchain, and
    // the drivers belong beside the toolchain, not beside the link. Apple's
    // xcrun resolves the C and C++ driver names inside the toolchain too; this
    // toolchain carries them as clang and clang++.
    let swift = toolchain::swift_binary()?;
    let driver = match tool.as_str() {
        "cc" | "gcc" => "clang",
        "c++" | "g++" => "clang++",
        other => other,
    };
    let program = toolchain::driver(&swift, driver)?;
    if find {
        println!("{}", program.display());
        return Ok(());
    }
    // The compiler is not the host's: clang answers with the Apple platform
    // the SDK names, as the toolchain's xcrun hands it. A script's $CC names
    // the platform by the SDK path it passes as `-isysroot`, when no `-sdk`
    // names it.
    let args = match program
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default()
    {
        "clang" | "clang++" => {
            apple_clang_args(rest, sdk.as_deref().or_else(|| sdk_from_isysroot(rest)))?
        }
        _ => rest.to_vec(),
    };
    // exec: the tool's answer — its exit code and its streams — is xcrun's.
    use std::os::unix::process::CommandExt;
    let error = std::process::Command::new(&program).args(&args).exec();
    Err(anyhow::Error::new(error))
        .with_context(|| format!("xcrun: cannot run {}", program.display()))
}

/// Run the C compiler a build script bakes into its `$CC`: the toolchain's
/// clang with the Apple defaults xcrun hands clang. `-sdk` names the platform,
/// and the caller's `-isysroot` SDK path names it when `-sdk` does not — the
/// shape a script's `$CC` arrives in.
async fn cc_cmd(args: &[String]) -> Result<()> {
    let mut sdk: Option<String> = None;
    let mut rest: Vec<String> = Vec::with_capacity(args.len());
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "-sdk" | "--sdk" => {
                index += 1;
                sdk = args.get(index).cloned();
            }
            other => rest.push(other.to_owned()),
        }
        index += 1;
    }
    let platform = sdk
        .as_deref()
        .map(str::to_owned)
        .or_else(|| sdk_from_isysroot(&rest).map(str::to_owned));
    let compiler_args = apple_clang_args(&rest, platform.as_deref())?;
    let swift = toolchain::swift_binary()?;
    let program = toolchain::driver(&swift, "clang")?;
    // exec: the compiler's answer — its exit code and its streams — is cc's.
    use std::os::unix::process::CommandExt;
    let error = std::process::Command::new(&program)
        .args(&compiler_args)
        .exec();
    Err(anyhow::Error::new(error))
        .with_context(|| format!("xcrun: cannot run {}", program.display()))
}

/// The platform a caller's `-isysroot` SDK path names: the SDK directory
/// carries the platform in its name, the rule Apple's clang reads from the
/// sysroot.
fn sdk_from_isysroot(args: &[String]) -> Option<&'static str> {
    let path = args
        .iter()
        .position(|a| a == "-isysroot")
        .and_then(|i| args.get(i + 1))?;
    if path.contains("iPhoneSimulator") {
        Some("iphonesimulator")
    } else if path.contains("iPhoneOS") {
        Some("iphoneos")
    } else if path.contains("MacOSX") {
        Some("macosx")
    } else {
        None
    }
}

/// The version an SDK's directory name ends in: `iPhoneOS27.1.sdk` answers
/// 27.1 — the rule the build's own shim reads.
fn sdk_version_of(sdk: &Path) -> String {
    sdk.file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .trim_end_matches(".sdk")
        .chars()
        .skip_while(|c| !c.is_ascii_digit())
        .collect()
}

/// The SDK xcrun answers for, in the shape asked: its directory, and the
/// version its directory name ends in.
fn show_sdk(what: &str, sdk_name: Option<&str>) -> Result<()> {
    let key = match sdk_name {
        None | Some("iphoneos") => "arm64-apple-ios",
        Some("iphonesimulator") => "arm64-apple-ios-simulator",
        Some("macosx") => "arm64-apple-macosx",
        Some(other) => return Err(anyhow::anyhow!("xcrun: no SDK named {other}")),
    };
    let selected = xkit::developer::selected_dir()?;
    let path = if let Some(developer) = selected {
        let platform = sdk::Platform::ALL
            .into_iter()
            .find(|p| p.triples().contains(&key))
            .unwrap();
        xkit::developer::sdk_path(&developer, platform)?
    } else {
        let bundle = require_sdk()?;
        sdk::SdkPaths::for_triple(&bundle.bundle, key)?.sdk
    };
    match what {
        "path" => println!("{}", path.display()),
        _ => println!("{}", sdk_version_of(&path)),
    }
    Ok(())
}

/// The compiler's arguments, as the toolchain's xcrun hands them: clang
/// defaults to the Apple platform the SDK names, not to the Linux host —
/// whose crt cannot start an Apple binary — so a script running `clang
/// -dynamiclib` builds the Mach-O slice it means. The SDK is the sysroot,
/// the toolset's linker links, and the flags go in front of the caller's,
/// where the caller's own `-target` and `-isysroot` land last and win, as
/// in the build's clang shim.
fn apple_clang_args(args: &[String], sdk_name: Option<&str>) -> Result<Vec<String>> {
    let version = std::env::var("IPHONEOS_DEPLOYMENT_TARGET").unwrap_or_else(|_| "15.0".to_owned());
    let triple = match sdk_name {
        None | Some("iphoneos") => format!("arm64-apple-ios{version}"),
        Some("iphonesimulator") => format!("arm64-apple-ios{version}-simulator"),
        // macOS is a platform clang builds too: a script stamping an
        // xcframework's stub binary compiles it with `--sdk macosx`.
        Some("macosx") => format!(
            "arm64-apple-macosx{}",
            std::env::var("MACOSX_DEPLOYMENT_TARGET").unwrap_or_else(|_| "15.0".to_owned())
        ),
        Some(_) => return Ok(args.to_vec()),
    };
    let bundle = require_sdk()?;
    let paths = sdk::SdkPaths::for_triple(&bundle.bundle, &triple)?;
    let mut out = vec![
        "-target".to_owned(),
        triple,
        "-isysroot".to_owned(),
        paths.sdk.display().to_string(),
    ];
    // A compile links nothing; a link must not reach the host's GNU ld.
    let compile = args.iter().any(|arg| {
        [
            "-c",
            "-E",
            "-S",
            "-M",
            "-MM",
            "-fsyntax-only",
            "--print-search-dirs",
            "-###",
        ]
        .contains(&arg.as_str())
    });
    if !compile {
        if let Some(linker) = paths.linker {
            out.push(format!("-fuse-ld={}", linker.display()));
        }
        // This clang hands its Mach-O linker no platform for the simulator
        // triple, and ld64.lld names it on the link: the arch and the
        // platform, at the deployment version of the triple and the SDK
        // version the SDK's directory carries.
        if sdk_name == Some("iphonesimulator") {
            out.extend([
                "-Xlinker".to_owned(),
                "-arch".to_owned(),
                "-Xlinker".to_owned(),
                "arm64".to_owned(),
                "-Xlinker".to_owned(),
                "-platform_version".to_owned(),
                "-Xlinker".to_owned(),
                "ios-simulator".to_owned(),
                "-Xlinker".to_owned(),
                version,
                "-Xlinker".to_owned(),
                sdk_version_of(&paths.sdk),
            ]);
        }
    }
    out.extend(caller_args(args));
    // A link ends with the platform's clang runtime, as Apple's driver
    // ends it: an `@available` check calls `__isPlatformVersionAtLeast`
    // from it, and this clang's own resource directory has no Darwin one.
    if !compile {
        if let Some(runtime) = &paths.runtime {
            out.push(runtime.display().to_string());
        }
    }
    Ok(out)
}

/// The caller's own arguments, less what names an Xcode this machine does
/// not have: `-ld_classic` and `-ld_new` choose between Apple's two
/// linkers, and ld64.lld would read them as libraries to link; a
/// `-isysroot` that does not exist - Xcode's default path, which .NET's
/// native AOT link names off a Mac - gives way to the SDK this clang was
/// handed first.
fn caller_args(args: &[String]) -> Vec<String> {
    let linker_choice = |arg: &str| {
        matches!(
            arg,
            "-ld_classic" | "-ld_new" | "-Wl,-ld_classic" | "-Wl,-ld_new"
        )
    };
    let mut out = Vec::with_capacity(args.len());
    let mut index = 0;
    while index < args.len() {
        let arg = args[index].as_str();
        let next = args.get(index + 1).map(String::as_str);
        if linker_choice(arg) {
            index += 1;
            continue;
        }
        if arg == "-Xlinker" && next.is_some_and(linker_choice) {
            index += 2;
            continue;
        }
        if arg == "-isysroot" && next.is_some_and(|path| !Path::new(path).exists()) {
            index += 2;
            continue;
        }
        out.push(args[index].clone());
        index += 1;
    }
    out
}

/// The installed Darwin SDK, named for xcrun's SDK answers.
fn require_sdk() -> Result<sdk::DarwinSDK> {
    sdk::DarwinSDK::current()?.ok_or_else(|| {
        anyhow::anyhow!("xcrun: no Darwin SDK installed; run `xtool sdk install <Xcode.xip>`")
    })
}

/// Print where the tool xcrun names lives: the binary `cargo install` put
/// beside this executable.
fn find_tool(tool: &str) -> Result<()> {
    let mut bin = std::env::current_exe()
        .context("xcrun: cannot find this executable")?
        .parent()
        .context("xcrun: this executable has no directory")?
        .join(tool);
    if !std::env::consts::EXE_EXTENSION.is_empty() {
        bin.set_extension(std::env::consts::EXE_EXTENSION);
    }
    if !bin.is_file() {
        return Err(anyhow::anyhow!(
            "xcrun: error: unable to find utility \"{tool}\", not a developer tool or in PATH"
        ));
    }
    println!("{}", bin.display());
    Ok(())
}

/// Aim the SDK's macro plugin servers at this xtool before a build: the
/// compiler runs them for `@State`, `#Preview` and the other Apple macros
/// xtool implements, and a rebuilt or moved binary leaves them aimed at the
/// old one. A bundle xtool cannot write builds on, with a warning.
fn arm_macro_servers(installed: &sdk::DarwinSDK) {
    let armed = build_tool_program().and_then(|exe| Ok(installed.arm_macro_servers(&exe)?));
    if let Err(e) = armed {
        eprintln!("warning: cannot set up the SDK's macro server: {e:#}");
    }
}

/// Companion binaries dispatch one command; spawned build tools need the
/// complete frontend so a standalone xcodebuild can launch xcode-select, etc.
fn build_tool_program() -> Result<PathBuf> {
    let exe = std::env::current_exe()?;
    if exe
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|name| TOOLS.contains(&name))
    {
        let frontend = exe.with_file_name("xtool");
        if !frontend.is_file() {
            anyhow::bail!("build tools require xtool beside {}", exe.display());
        }
        return Ok(frontend);
    }
    Ok(exe)
}

async fn project(cmd: ProjectCmd) -> Result<()> {
    match cmd {
        ProjectCmd::List { path } => {
            let project = open_project(path)?;
            println!("{} ({})", project.name(), project.project_dir().display());
            println!(
                "  configurations: {}",
                project.configuration_names().join(", ")
            );
            let schemes = project.schemes();
            if !schemes.is_empty() {
                println!("  schemes: {}", schemes.join(", "));
            }
            for target in project.targets() {
                println!(
                    "  {} [{}] -> {}",
                    target.name(),
                    target_kind(&target),
                    target.product_file_name().unwrap_or_default()
                );
            }
        }
        ProjectCmd::Info {
            path,
            target,
            configuration,
        } => {
            let project = open_project(path)?;
            let target = match &target {
                Some(name) => project
                    .target(name)
                    .ok_or_else(|| anyhow::anyhow!("{} has no target {name}", project.name()))?,
                None => project.app_target()?,
            };
            let settings = target.settings(configuration.as_deref(), installed_sdk().as_deref())?;

            println!("target {} [{}]", target.name(), target_kind(&target));
            println!("  configuration: {}", settings.configuration());
            println!(
                "  product: {}",
                target.product_file_name().unwrap_or_default()
            );
            println!("  bundle id: {}", settings.bundle_id().unwrap_or_default());
            println!(
                "  sdk: {} {}",
                settings.sdk_setting(),
                settings.deployment_target()
            );
            println!("  archs: {}", settings.archs().join(", "));
            println!("  swift: {}", settings.swift_version());
            println!(
                "  version: {} ({})",
                settings.marketing_version().unwrap_or_default(),
                settings.current_project_version().unwrap_or_default()
            );
            show("Info.plist", settings.info_plist());
            show("entitlements", settings.entitlements());
            show("bridging header", settings.bridging_header());

            let sources = target.sources(&settings);
            let count = |kind: pbxproj::FileType| sources.iter().filter(|s| s.kind == kind).count();
            println!(
                "  sources: {} swift, {} c, {} objc, {} c++, {} metal",
                count(pbxproj::FileType::Swift),
                count(pbxproj::FileType::C),
                count(pbxproj::FileType::ObjC) + count(pbxproj::FileType::ObjCxx),
                count(pbxproj::FileType::Cxx),
                count(pbxproj::FileType::Metal),
            );
            for link in target.links(&settings) {
                match link {
                    pbxproj::Link::Framework { name, weak } => {
                        println!("  framework: {name}{}", if weak { " (weak)" } else { "" })
                    }
                    pbxproj::Link::StaticLibrary(path) => {
                        println!("  static library: {}", path.display())
                    }
                    pbxproj::Link::Dylib(path) => println!("  dylib: {}", path.display()),
                    pbxproj::Link::XcFramework(path) => {
                        println!("  xcframework: {}", path.display())
                    }
                    pbxproj::Link::Package { name } => println!("  package: {name}"),
                }
            }
            for resource in target.resources(&settings) {
                println!("  resource: {}", resource.path.display());
            }
            for script in target.scripts() {
                println!("  script: {}", script.name);
            }
            for path in settings.header_search_paths() {
                println!("  header path: {path}");
            }
            for path in settings.library_search_paths() {
                println!("  library path: {path}");
            }
        }
        ProjectCmd::Build {
            path,
            target,
            configuration,
            out,
            ipa,
            sign,
            install,
            clean,
            arch,
            sdk: sdk_version,
            conn,
        } => {
            let project = open_project(path)?;
            if clean {
                xcodebuild::forget_steps(&out)?;
            }
            let target = match &target {
                Some(name) => project
                    .target(name)
                    .ok_or_else(|| anyhow::anyhow!("{} has no target {name}", project.name()))?,
                None => project.app_target()?,
            };
            let installed = sdk::DarwinSDK::current()?.ok_or_else(|| {
                anyhow::anyhow!("no Darwin SDK installed; run `xtool sdk install <Xcode.xip>`")
            })?;
            arm_macro_servers(&installed);
            let mut paths = sdk::SdkPaths::for_triple(&installed.bundle, toolchain::IOS_TRIPLE)?;
            let mut settings = target.settings(configuration.as_deref(), Some(&paths.sdk))?;
            // The architecture picks the SDK and the linker: a 32-bit one
            // links with ld64 against an SDK that still carries it. An SDK
            // the project names (`SDKROOT = iphoneos6.1`) is taken when the
            // command line names none.
            let arch = arch
                .or_else(|| settings.archs().first().cloned())
                .unwrap_or_else(|| "arm64".to_owned());
            let named = sdk_version.or_else(|| {
                settings
                    .sdk_setting()
                    .strip_prefix("iphoneos")
                    .filter(|v| !v.is_empty())
                    .map(str::to_owned)
            });
            if xkit::ld64::needs_ld64(&arch) {
                let ld64 = xkit::ld64::for_arch(&arch)?;
                paths = sdk::SdkPaths::for_arch(&installed.bundle, &arch, named.as_deref(), &ld64)?;
                settings = target.settings(configuration.as_deref(), Some(&paths.sdk))?;
            } else if let Some(version) = named.as_deref() {
                paths.sdk = sdk::sdk_for_arch(&installed.bundle, &arch, Some(version), true)?;
                settings = target.settings(configuration.as_deref(), Some(&paths.sdk))?;
            }
            let executable = settings.executable_name();
            let running = settings.configuration().to_owned();
            let tools = xcodebuild::Tools::find()?;
            println!(
                "building {} ({}) for {}-apple-ios{} with {}",
                target.name(),
                running,
                arch,
                settings.deployment_target(),
                paths.sdk.file_name().unwrap_or_default().to_string_lossy()
            );
            let build = xcodebuild::build(&xcodebuild::Request {
                target,
                configuration,
                sdk: &paths,
                out_dir: &out,
                tools: &tools,
                arch: Some(arch.clone()),
                // The build's tool steps spawn this binary at each tool's
                // own name: the same frontends a person runs from a shell.
                tool_program: Some(build_tool_program()?),
            })?;

            // An app extension is built to live inside an app, so signing,
            // install and the .ipa - all of which are the app's business - are
            // not its own; the product is reported and the build is done.
            let Some(app) = build.app else {
                println!("Wrote to {}", build.product.display());
                return Ok(());
            };

            // Only signing and install need a device, so a plain build runs
            // with no iPhone plugged in.
            let udid = match sign || install {
                true => conn.target()?,
                false => None,
            };
            if sign || (install && !sign::is_signed(&app.dir, &executable)?) {
                sign_the_app(&app.dir, &app.bundle_id, udid.as_deref()).await?;
            }

            let mut written = app.dir.clone();
            if ipa {
                written = out.join(format!("{}.ipa", app.name));
                xcodebuild::write_ipa(&out, &app, &written)?;
            }
            println!("Wrote to {}", written.display());
            if install {
                let staged = stage_ipa(&app.dir)?;
                let result = install_ipa(staged.clone(), udid).await;
                let _ = std::fs::remove_file(&staged);
                return result;
            }
        }
    }
    Ok(())
}

async fn ds(cmd: DsCmd) -> Result<()> {
    if matches!(cmd, DsCmd::Anisette) {
        let data = gs::apptokens::anisette(&gs::GrandSlamClient::new()?).await?;
        for (key, value) in data.dictionary() {
            println!("{key}: {value}");
        }
        return Ok(());
    }
    let mut token = ds::AuthToken::require()?;
    let client = ds::AscClient::from_token(&token)?;
    match cmd {
        DsCmd::Anisette => unreachable!("handled before loading credentials"),
        DsCmd::Teams { .. } => {
            let ds::AuthToken::XcodeSession {
                adsid,
                token: session,
                ..
            } = &token
            else {
                println!("teams come from an Apple ID session; sign in with an Apple ID");
                return Ok(());
            };
            let teams = ds::LegacyClient::new()?.list_teams(adsid, session).await?;
            if let [only] = teams.as_slice() {
                if token.team_id().is_none() {
                    token.set_team_id(&only.id);
                    token.save()?;
                }
            }
            for team in teams {
                let free = if team.is_free { " (personal)" } else { "" };
                println!("{}  {}{free}", team.id, team.name);
            }
        }
        DsCmd::Certificates { .. } => {
            for cert in client.certificates().await? {
                println!(
                    "{}  {}  {}  expires {}",
                    cert.id, cert.name, cert.certificate_type, cert.expiration_date
                );
            }
        }
        DsCmd::Identifiers { .. } => {
            for id in client.bundle_ids().await? {
                println!("{}  {}  {}", id.id, id.bundle_id, id.name);
            }
        }
        DsCmd::Devices { .. } => {
            for device in client.devices().await? {
                println!("{}  {}  {}", device.udid, device.name, device.status);
            }
        }
        DsCmd::Register => {
            let device = on_device(|| {
                let client = mobdev::Lockdown::connect(None)?;
                Ok((client.device_name().to_owned(), client.udid().to_owned()))
            })
            .await?;
            let registered = client.register_device(&device.0, &device.1).await?;
            println!("registered {} as {}", device.1, registered.name);
        }
        DsCmd::Profiles { .. } => {
            for profile in client.profiles().await? {
                let bundle = profile.bundle_id.as_deref().unwrap_or("-");
                println!(
                    "{}  {}  {}  {}  expires {}",
                    profile.id, profile.name, profile.profile_type, bundle, profile.expiration_date
                );
            }
        }
    }
    Ok(())
}

async fn devices(conn: Connection, wait: bool) -> Result<()> {
    let mut all = on_device(mobdev::usbmux::devices).await?;
    if all.is_empty() && wait {
        println!("waiting for a device (30s)…");
        for _ in 0..30 {
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            all = on_device(mobdev::usbmux::devices).await?;
            if !all.is_empty() {
                break;
            }
        }
    }
    let want_usb = !conn.network;
    let want_network = !conn.usb;
    let mut shown = 0usize;
    for device in all {
        if device.is_network() && !want_network {
            continue;
        }
        if !device.is_network() && !want_usb {
            continue;
        }
        shown += 1;
        let paired = mobdev::pairing::exists(&device.udid);
        println!(
            "{}  {}  {}  {}{}",
            device.udid,
            device.name.as_deref().unwrap_or("iOS Device"),
            device.connection_type,
            if paired { "paired" } else { "not paired" },
            device
                .public_wifi_mac_address
                .as_deref()
                .map(|m| format!("  {m}"))
                .unwrap_or_default()
        );
    }
    if shown == 0 {
        println!("no devices attached; check `systemctl status usbmuxd` and the cable");
    }
    Ok(())
}

/// Connect, upload and install, printing the device's progress, through
/// lockdownd's AFC and installation_proxy (the tunnel's shims of the same
/// services when `XTOOL_DEVICE_SERVICES=tunnel` asks for them).
async fn install_ipa(path: PathBuf, udid: Option<String>) -> Result<()> {
    on_device(move || {
        let data = std::fs::read(&path)
            .map_err(|e| Error::Message(format!("cannot read {}: {e}", path.display())))?;
        let staging = format!(
            "{}/XTool-{}.ipa",
            mobdev::services::STAGING_DIR,
            uuid::Uuid::new_v4()
        );
        with_services(udid.as_deref(), Reach::Files, &mut |services| {
            // Stage first: installation_proxy reads the package from AFC's
            // root. The tunnel carries one connection at a time (a `Conn`
            // borrows the whole stack), so the services take it in turn.
            println!("Uploading {}", path.display());
            let upload = (|| {
                let mut afc = mobdev::afc::Afc::new(services.open(mobdev::SVC_AFC, None)?);
                if !afc.exists(mobdev::services::STAGING_DIR)? {
                    afc.make_dir(mobdev::services::STAGING_DIR)?;
                }
                afc.write_file(&staging, &data)?;
                if std::env::var_os("XTOOL_RSD_DEBUG").is_some() {
                    let uploaded = afc.read_file(&staging)?;
                    if uploaded != data {
                        return Err(Error::msg("staged IPA differs from the local archive"));
                    }
                    eprintln!("staged IPA verified byte-for-byte ({} bytes)", data.len());
                }
                Ok(())
            })();
            let result = upload.and_then(|()| {
                println!("Installing on device");
                let stream = services.open(
                    mobdev::SVC_INSTALLATION,
                    Some(std::time::Duration::from_secs(120)),
                )?;
                let mut inst = mobdev::services::InstallationProxy::over(stream);
                inst.install(&staging, |status| {
                    if let Some(percent) = status.get("PercentComplete").and_then(|v| {
                        v.as_real()
                            .or_else(|| v.as_unsigned_integer().map(|n| n as f64))
                    }) {
                        print!("\rinstalling: {:.0}%", percent);
                        use std::io::Write;
                        let _ = std::io::stdout().flush();
                    }
                })
            });
            // Clean up the staged copy, through a fresh file connection.
            // Best effort: the install's own answer is the one that matters.
            if let Ok(stream) = services.open(mobdev::SVC_AFC, None) {
                let _ = mobdev::afc::Afc::new(stream).remove_all(&staging);
            }
            result
        })?;
        println!("\nSuccessfully installed!");
        Ok(())
    })
    .await
}

async fn install(path: PathBuf, conn: Connection) -> Result<()> {
    // Upstream takes a bundle as well as an archive; a bundle is zipped to a
    // scratch file that the install consumes.
    let (path, staged) = match path.extension().and_then(|e| e.to_str()) {
        Some("ipa") => (path, false),
        Some("app") => (stage_ipa(&path)?, true),
        _ => anyhow::bail!("{} is not an .ipa or .app", path.display()),
    };
    let result = install_ipa(path.clone(), conn.target()?).await;
    if staged {
        let _ = std::fs::remove_file(&path);
    }
    result
}

async fn uninstall(bundle_id: String, conn: Connection) -> Result<()> {
    let udid = conn.target()?;
    on_device(move || {
        with_services(udid.as_deref(), Reach::Files, &mut |services| {
            let stream = services.open(mobdev::SVC_INSTALLATION, None)?;
            mobdev::services::InstallationProxy::over(stream).uninstall(&bundle_id)
        })?;
        println!("uninstalled {bundle_id}");
        Ok(())
    })
    .await
}

async fn launch(
    bundle_id: String,
    args: Vec<String>,
    conn: Connection,
    capture: bool,
) -> Result<()> {
    let udid = conn.target()?;
    ensure_developer_image(udid.clone()).await?;
    on_device(move || {
        let console = if capture {
            Some(console::Console::start(udid.clone())?)
        } else {
            None
        };
        with_services(udid.as_deref(), Reach::Developer, &mut |services| {
            if let Services::Tunnel { net, rsd } = services {
                if rsd
                    .services
                    .iter()
                    .any(|s| s.name == "com.apple.coredevice.appservice")
                {
                let mut stream = open_service(net, rsd, "com.apple.coredevice.appservice")?;
                let pid = mobdev::coredevice::launch_with_stdio(
                    &mut stream,
                    &bundle_id,
                    &args,
                    false,
                    console.as_ref().map(|c| c.id),
                )?;
                eprintln!("launched {bundle_id} (pid {pid})");
                return Ok(());
                }
            }
            // Before iOS 17, or a tunnel without the app service: debugserver
            // launches the app from the path installation_proxy names. It
            // needs the developer image.
            if capture {
                return Err(Error::msg(
                    "console capture before iOS 17 is not carried; `xtool logs` shows the app's output",
                ));
            }
            let executable = {
                let stream = services.open(mobdev::SVC_INSTALLATION, None)?;
                mobdev::services::InstallationProxy::over(stream).app_executable(&bundle_id)?
            };
            let mut server = mobdev::services::DebugServer::new(services.debugserver()?);
            server.set_max_packet_size()?;
            let mut argv = vec![executable];
            argv.extend(args.iter().cloned());
            let pid = server.launch_stopped(&argv)?;
            server.detach()?;
            println!("launched {bundle_id} (pid {pid})");
            Ok(())
        })?;
        if let Some(console) = console {
            console.wait()?;
        }
        Ok(())
    })
    .await
}

async fn apps(conn: Connection) -> Result<()> {
    let udid = conn.target()?;
    on_device(move || {
        with_services(udid.as_deref(), Reach::Files, &mut |services| {
            let stream = services.open(mobdev::SVC_INSTALLATION, None)?;
            let apps = mobdev::services::InstallationProxy::over(stream).browse()?;
            for app in &apps {
                let text = |key| app.get(key).and_then(|v| v.as_string()).unwrap_or("-");
                println!("{}  {}", text("CFBundleIdentifier"), text("CFBundleName"));
            }
            println!("{} apps", apps.len());
            Ok(())
        })
    })
    .await
}

/// Stream the device's system log. Crash reports arrive here as plain lines
/// (measured on iOS 27.0: `… ReportCrash …` lines), which is how a crash shows
/// up while the app runs. Ctrl-C stops.
async fn logs(conn: Connection, grep: Option<String>) -> Result<()> {
    on_device(move || {
        use std::io::{Read, Write};
        let mut client = mobdev::Lockdown::connect(conn.udid.as_deref())?;
        let mut syslog = mobdev::services::Syslog::start(&mut client)?;
        eprintln!(
            "streaming the log of {} (Ctrl-C stops)",
            client.device_name()
        );
        let mut buffer = [0u8; 8192];
        let mut pending: Vec<u8> = Vec::new();
        loop {
            let read = syslog.read(&mut buffer)?;
            if read == 0 {
                println!("the device closed the log stream");
                return Ok(());
            }
            for &byte in &buffer[..read] {
                // Lines end with \n; the stream separates them with NULs too.
                if byte == b'\n' {
                    let line = String::from_utf8_lossy(&pending);
                    if grep.as_deref().is_none_or(|needle| line.contains(needle)) {
                        println!("{}", line.trim_end_matches('\r'));
                        std::io::stdout().flush()?;
                    }
                    pending.clear();
                } else if byte != 0 {
                    pending.push(byte);
                }
            }
        }
    })
    .await
}

/// Walk an app's data container: list a directory tree with sizes, or print
/// one file to stdout.
async fn container(conn: Connection, bundle_id: String, path: String) -> Result<()> {
    on_device(move || {
        use std::io::Write;
        let mut client = mobdev::Lockdown::connect(conn.udid.as_deref())?;
        let mut arrest = mobdev::services::HouseArrest::start(&mut client)?;
        let mut afc = arrest.vend_container(&bundle_id)?;
        fn walk<S: std::io::Read + std::io::Write>(
            afc: &mut mobdev::afc::Afc<S>,
            dir: &str,
        ) -> XResult<()> {
            for name in afc.list_dir(dir)? {
                if name == "." || name == ".." {
                    continue;
                }
                let path = format!("{}/{name}", dir.trim_end_matches('/'));
                match afc.list_dir(&path) {
                    Ok(_) => {
                        println!("{path}/");
                        walk(afc, &path)?;
                    }
                    Err(_) => println!("{path}  {}", afc.file_size(&path).unwrap_or(0)),
                }
            }
            Ok(())
        }
        if afc.list_dir(&path).is_ok() {
            walk(&mut afc, &path)
        } else {
            let bytes = afc.read_file(&path)?;
            std::io::stdout().write_all(&bytes)?;
            Ok(())
        }
    })
    .await
}

/// The tunnel the developer services hide behind on iOS 17+. Asking for it
/// measures the device: the handshake names the two IPv6 ends of the link and
/// the RemoteServiceDiscovery port where install, crash files and the debugger
/// live. (Measured on iPhone 13 / iOS 27.0: the service answers over TLS, the
/// handshake answers, `untrusted.tunnelservice` is InvalidService.)
async fn tunnel(conn: Connection) -> Result<()> {
    on_device(move || {
        let mut client = mobdev::Lockdown::connect(conn.udid.as_deref())?;
        let mut proxy = mobdev::services::Tunnel::start(&mut client)?;
        let params = proxy.handshake()?;
        println!(
            "tunnel: device [{}] RSD port {}",
            params.server_address, params.server_rsd_port
        );
        println!(
            "tunnel: host   [{}] mtu {}",
            params.client_address, params.mtu
        );
        Ok(())
    })
    .await
}

/// The tunnel the developer services hide behind on iOS 17+. Asking for it
/// measures the device: the handshake names the two IPv6 ends of the link and
/// the RemoteServiceDiscovery port where install, crash files and the debugger
/// live. (Measured on iPhone 13 / iOS 27.0: the service answers TLS, the
/// handshake answers, `untrusted.tunnelservice` is InvalidService.)
async fn rsd(conn: Connection) -> Result<()> {
    on_device(move || {
        let mut client = mobdev::Lockdown::connect(conn.udid.as_deref())?;
        let mut proxy = mobdev::services::Tunnel::start(&mut client)?;
        let params = proxy.handshake()?;
        let mut net = mobdev::tunnel::Net::open(&params, proxy.into_stream())?;
        // The peer id: one host-wide id, and every
        // connection to one tunnel has to share it.
        let peer_uuid = [
            0x78, 0x74, 0x6f, 0x6f, 0x6c, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x2a,
        ];
        let services = mobdev::rsd::manifest(&mut net, params.server_rsd_port, peer_uuid)?;
        println!(
            "rsd: [{}] port {} -- {} services",
            params.server_address,
            params.server_rsd_port,
            services.len()
        );
        for service in &services {
            println!("  {:<58} :{}", service.name, service.port);
        }
        Ok(())
    })
    .await
}

/// Crash-report subcommands, over the developer tunnel's copy service.
#[derive(Subcommand)]
pub enum CrashCmd {
    /// List the crash reports on the device
    Ls,
    /// Print one crash report
    Get {
        /// Report name, as `crash ls` prints it
        name: String,
    },
}

/// The system binaries the debugger's expressions resolve against.
#[derive(Subcommand)]
enum SymbolsCmd {
    /// Download the device's dyld shared cache and explode it into a sysroot
    Pull {
        #[command(flatten)]
        conn: Connection,
    },
}

/// The manifest's services, on their exact iOS 17+ names (measured on
/// iPhone 13 / iOS 27.0). The crash reports, the staged files and the
/// install channel all live behind them.
/// The debugger, in the manifest (measured iPhone 13 / iOS 27.0 at :64401).
const SVC_DEBUGPROXY: &str = "com.apple.internal.dt.remote.debugproxy";
/// The system symbols service, on its manifest port (measured iOS 27.0 at
/// :64385, with the personalized developer image mounted). iOS 17 moved it
/// from lockdown's `com.apple.dt.fetchsymbols` — whose 4-byte command
/// framing the shim's StartService refuses with `InvalidService` — to this
/// RemoteXPC service, which speaks XPC on the wire.
const SVC_FETCH_SYMBOLS: &str = "com.apple.dt.remoteFetchSymbols";
/// The side-channel id the list request carries. Any uuid works: the
/// service does not read it back.
const SIDE_CHANNEL: [u8; 16] = [
    0x78, 0x74, 0x6f, 0x6f, 0x6c, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x2a,
];

/// Crash reports, over the developer tunnel. (Measured on iPhone 13 /
/// iOS 27.0: the copy service is listed in the manifest, its socket is plain
/// TCP behind the RSD check-in gate, and the reports sit at its AFC root.)
async fn crash(cmd: CrashCmd) -> Result<()> {
    match cmd {
        CrashCmd::Ls => {
            on_device(|| {
                with_crash_service(&mut |afc| {
                    for name in afc.ls_root()? {
                        if name != "." && name != ".." {
                            println!("{name}");
                        }
                    }
                    Ok(())
                })
            })
            .await
        }
        CrashCmd::Get { name } => {
            on_device(move || {
                with_crash_service(&mut |afc| {
                    // The service opens by full path from its root: a listing
                    // names "/name", and that is what opens (measured).
                    let path = if name.starts_with('/') {
                        name.clone()
                    } else {
                        format!("/{name}")
                    };
                    let bytes = afc.read_file(&path)?;
                    print!("{}", String::from_utf8_lossy(&bytes));
                    Ok(())
                })
            })
            .await
        }
    }
}

/// The device's system binaries, for the debugger. The cache is gigabytes:
/// a part already on disk with the announced size is not fetched again.
async fn symbols(cmd: SymbolsCmd) -> Result<()> {
    match cmd {
        SymbolsCmd::Pull { conn } => {
            let udid = conn.target()?;
            let done = {
                let udid = udid.clone();
                on_device(move || Ok(symbols_sysroot(udid.as_deref()))).await?
            };
            if let Some(sysroot) = done.filter(|s| s.join(SYSROOT_COMPLETE).is_file()) {
                println!(
                    "symbols: already pulled for this release, in {}",
                    sysroot.display()
                );
                return Ok(());
            }
            ensure_developer_image(udid.clone()).await?;
            let dir = on_device(move || pull_symbols(udid.as_deref())).await?;
            on_device(move || explode_cache(&dir)).await
        }
    }
}

/// The download. One tunnel, one service connection: the session lists the
/// files, then serves each one on a stream of its own. The files keep the
/// device's layout — on iOS 17+ the cache lives in the OS cryptex.
fn pull_symbols(udid: Option<&str>) -> XResult<PathBuf> {
    let mut client = mobdev::Lockdown::connect(udid)?;
    let version = client.string_or("ProductVersion", "0.0");
    let build = client.string_or("BuildVersion", "0.0");
    let udid = client.udid().to_owned();
    let dir = symbols_dir(&version, &build)?;
    std::fs::create_dir_all(&dir)?;
    eprintln!("symbols: iOS {version} ({build}) -> {}", dir.display());
    with_tunnel(Some(udid.as_str()), &mut |net, rsd| {
        let stream = open_service(net, rsd, SVC_FETCH_SYMBOLS).map_err(|_| {
            Error::msg("no symbols service in the manifest; mount the personalized developer image with `xtool ddi mount-personalized <directory>`")
        })?;
        let mut session = mobdev::rsd::XpcSession::open(stream)?;
        let files = symbol_file_list(&mut session)?;
        let total: u64 = files.iter().map(|(_, size)| *size).sum();
        eprintln!("symbols: {} files, {}", files.len(), gib(total));
        let mut bar = Bar::new(total);
        for (index, (path, size)) in files.iter().enumerate() {
            // The device's layout is the sysroot's layout: the absolute
            // device path joins the download directory, it never replaces it.
            let file = dir.join(path.trim_start_matches('/'));
            let name = file
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or(path)
                .to_owned();
            if std::fs::metadata(&file).is_ok_and(|meta| meta.len() == *size) {
                bar.done += size;
                eprintln!("symbols: {path} {}, already downloaded", mib(*size));
                continue;
            }
            if let Some(parent) = file.parent() {
                std::fs::create_dir_all(parent)?;
            }
            eprintln!("symbols: {path} {}", mib(*size));
            session.open_file(index as u32)?;
            let mut out = std::fs::File::create(&file)?;
            let base = bar.done;
            session.read_file(index as u32, *size, &mut out, &mut |done| {
                bar.set(base + done);
                bar.show(index, files.len(), &name);
            })?;
            bar.done = base + size;
        }
        bar.finish();
        Ok(())
    })?;
    Ok(dir)
}

/// The service's list: one request answers with the count, then one reply
/// per file names it and announces its size — the cache's parts and the
/// dyld that loads them, at their device paths.
fn symbol_file_list(
    session: &mut mobdev::rsd::XpcSession<impl std::io::Read + std::io::Write>,
) -> XResult<Vec<(String, u64)>> {
    session.request(Xpc::Dict(vec![
        ("XPCDictionary_sideChannel".into(), Xpc::Uuid(SIDE_CHANNEL)),
        ("DSCFilePaths".into(), Xpc::Array(vec![])),
    ]))?;
    let answer = session.response("DSCFilePaths")?;
    let count = lookup(&answer, "DSCFilePaths")
        .and_then(number)
        .ok_or_else(|| Error::msg("the symbols service's list answer has no count"))?;
    let mut files = Vec::new();
    for _ in 0..count {
        let reply = session.response("DSCFilePaths")?;
        let entry = lookup(&reply, "DSCFilePaths")
            .ok_or_else(|| Error::msg("the symbols service's file reply has no entry"))?;
        files.push(
            symbol_file(entry).ok_or_else(|| {
                Error::msg("the symbols service's file reply has no path and size")
            })?,
        );
    }
    Ok(files)
}

/// One file entry: `{"filePath": …, "fileTransfer": {"expectedLength": …,
/// "xpcFileTransfer": …}}`. Measured on the wire (iPhone 13 / iOS 27.0); the
/// transfer object nests the same size again, and the daemon's announcement
/// only decodes once the FILE_TRANSFER type decodes too.
fn symbol_file(entry: &Xpc) -> Option<(String, u64)> {
    let path = lookup(entry, "filePath")?.as_str()?.to_owned();
    let size = number(lookup(lookup(entry, "fileTransfer")?, "expectedLength")?)?;
    Some((path, size))
}

/// One key of a dictionary.
fn lookup<'a>(value: &'a Xpc, key: &str) -> Option<&'a Xpc> {
    match value {
        Xpc::Dict(entries) => entries.iter().find(|(k, _)| k == key).map(|(_, v)| v),
        _ => None,
    }
}

/// A dictionary number as u64.
fn number(value: &Xpc) -> Option<u64> {
    match value {
        Xpc::UInt64(v) => Some(*v),
        Xpc::Int64(v) => u64::try_from(*v).ok(),
        _ => None,
    }
}

/// A byte count as MiB, for the progress lines.
fn mib(size: u64) -> String {
    format!("{:.0} MiB", size as f64 / 1_048_576.0)
}

/// A byte count as GiB, for the bar.
fn gib(size: u64) -> String {
    format!("{:.1} GiB", size as f64 / (1u64 << 30) as f64)
}

/// The download's one-line bar: overall percent, bytes, speed, the file in
/// flight. File announcements print above it, one line each.
struct Bar {
    total: u64,
    done: u64,
    /// Bytes that actually arrived, and when the first of them did: a
    /// resumed pull counts cached files in the percent, never in the speed.
    fetched: u64,
    start: Option<std::time::Instant>,
}

impl Bar {
    fn new(total: u64) -> Bar {
        Bar {
            total,
            done: 0,
            fetched: 0,
            start: None,
        }
    }

    /// One tick: the bytes landed so far, counted over every file.
    fn set(&mut self, done: u64) {
        let added = done.saturating_sub(self.done);
        if added > 0 && self.start.is_none() {
            self.start = Some(std::time::Instant::now());
        }
        self.fetched += added;
        self.done = done;
    }

    fn show(&self, index: usize, count: usize, name: &str) {
        const WIDTH: u64 = 24;
        let filled = self
            .done
            .checked_mul(WIDTH)
            .and_then(|scaled| scaled.checked_div(self.total))
            .unwrap_or(WIDTH);
        let bar: String = (0..WIDTH)
            .map(|i| if i < filled { '#' } else { '-' })
            .collect();
        let speed = self.start.map_or(0.0, |start| {
            self.fetched as f64 / start.elapsed().as_secs_f64().max(0.001) / 1_048_576.0
        });
        eprint!(
            "\rsymbols: [{bar}] {:>3}%  {} / {}  {speed:>5.1} MiB/s  {}/{} {name}\x1b[K",
            self.pct(),
            gib(self.done),
            gib(self.total),
            index + 1,
            count,
        );
    }

    fn pct(&self) -> u64 {
        self.done
            .checked_mul(100)
            .and_then(|scaled| scaled.checked_div(self.total))
            .unwrap_or(100)
    }

    /// A fresh line once the download is over.
    fn finish(&self) {
        if self.fetched > 0 {
            eprintln!();
        }
    }
}

/// One system version's symbols: `$XTOOL_CACHE/symbols/<version>-<build>`.
/// The cache is gigabytes; a full disk is why the directory is the cache.
fn symbols_dir(version: &str, build: &str) -> XResult<PathBuf> {
    Ok(paths::cache()?
        .join("symbols")
        .join(format!("{version}-{build}")))
}

/// The exploded sysroot for the attached device, once `symbols pull` has
/// produced one. Real Mach-O binaries, UUID-matched to the device: what
/// the debugger's expressions resolve against and what names its system
/// frames. The SDK's `.tbd` stubs do neither, so this wins when it exists.
fn symbols_sysroot(udid: Option<&str>) -> Option<PathBuf> {
    let mut client = mobdev::Lockdown::connect(udid).ok()?;
    let version = client.string_or("ProductVersion", "0.0");
    let build = client.string_or("BuildVersion", "0.0");
    let sysroot = symbols_dir(&version, &build).ok()?.join("sysroot");
    sysroot.is_dir().then_some(sysroot)
}

/// Explode the cache natively: every dylib the shared cache holds lands
/// at its system path, as real Mach-O files the debugger can resolve
/// against.
fn explode_cache(dir: &Path) -> XResult<()> {
    let sysroot = dir.join("sysroot");
    println!("sysroot: {}", sysroot.display());
    xkit::dsc::explode(dir, &sysroot)?;
    // The cache's companion dyld belongs where the system has it; the
    // download keeps the device's layout, so it sits at usr/lib/dyld.
    let dyld = dir.join("usr/lib/dyld");
    if dyld.is_file() {
        std::fs::create_dir_all(sysroot.join("usr/lib"))?;
        std::fs::copy(&dyld, sysroot.join("usr/lib/dyld"))?;
    }
    // The sysroot is what the debugger reads. The downloaded cache it came
    // from is gigabytes the device can hand over again, so it goes.
    std::fs::write(sysroot.join(SYSROOT_COMPLETE), b"")?;
    for entry in std::fs::read_dir(dir)?.flatten() {
        if entry.file_name() != "sysroot" {
            let path = entry.path();
            if entry.file_type()?.is_dir() {
                std::fs::remove_dir_all(&path)?;
            } else {
                std::fs::remove_file(&path)?;
            }
        }
    }
    Ok(())
}

/// Written into a sysroot once its cache is fully exploded: a later pull of
/// the same release has nothing left to do.
const SYSROOT_COMPLETE: &str = ".xtool-complete";

/// Debugger subcommands, over the developer tunnel's debugproxy.
#[derive(Subcommand)]
enum DebugCmd {
    /// Attach to a running process, print its registers, detach
    Attach {
        /// Process id, as the device sees it
        pid: u32,
        #[command(flatten)]
        conn: Connection,
    },
    /// Forward one LLDB session to the device (loopback only)
    #[command(group(clap::ArgGroup::new("process").args(["attach", "launch"]).required(true)))]
    Server {
        #[arg(long, default_value_t = 12345)]
        port: u16,
        /// Attach before accepting the debugger, leaving the process stopped
        #[arg(long, conflicts_with = "launch")]
        attach: Option<u32>,
        /// Launch this installed bundle suspended, then attach
        #[arg(long, conflicts_with = "attach")]
        launch: Option<String>,
        /// Stream the launched app's stdout/stderr in this terminal
        #[arg(long, requires = "launch", conflicts_with = "attach")]
        console: bool,
        #[command(flatten)]
        conn: Connection,
    },
    /// Run LLDB on an app: forwarder, session setup, ready prompt
    #[command(group(clap::ArgGroup::new("lldb-process").args(["attach", "launch"]).required(true)))]
    Lldb {
        #[arg(long, default_value_t = 12345)]
        port: u16,
        /// Attach to a running process, leaving it stopped
        #[arg(long, conflicts_with = "launch")]
        attach: Option<u32>,
        /// Launch this installed bundle suspended, then attach
        #[arg(long, conflicts_with = "attach")]
        launch: Option<String>,
        /// The installed app's local executable: symbols, source, breakpoints
        #[arg(long)]
        executable: PathBuf,
        /// LLDB to run. Default: $XTOOL_LLDB, the Swift toolchain's lldb,
        /// then `lldb` on PATH.
        #[arg(long)]
        lldb: Option<PathBuf>,
        #[command(flatten)]
        conn: Connection,
    },
}

/// The debugger service is a raw manifest-port connection. Developer services
/// appear after mounting the DDI and do not perform lockdown check-in or TLS.
async fn debug(cmd: DebugCmd) -> Result<()> {
    match cmd {
        DebugCmd::Server {
            port,
            attach,
            launch,
            conn,
            console: capture,
        } => {
            let udid = conn.target()?;
            ensure_developer_image(udid.clone()).await?;
            on_device(move || {
                // Fail on an occupied port before relaunching or stopping an app.
                let listener = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, port))?;
                listener.set_nonblocking(true)?;
                let port = listener.local_addr()?.port();
                let console = if capture {
                    Some(console::Console::start(udid.clone())?)
                } else {
                    None
                };
                let result = with_tunnel(udid.as_deref(), &mut |net, rsd| {
                    let pid = if let Some(bundle_id) = &launch {
                        let mut stream = open_service(net, rsd, "com.apple.coredevice.appservice")?;
                        Some(mobdev::coredevice::launch_with_stdio(
                            &mut stream,
                            bundle_id,
                            &[],
                            true,
                            console.as_ref().map(|c| c.id),
                        )?)
                    } else {
                        attach
                    };
                    let mut remote = open_debug_service(net, rsd)?;
                    if let Some(pid) = pid {
                        let mut server = mobdev::services::DebugServer::new(remote);
                        server.prepare_forwarding()?;
                        server.attach_pid(pid)?;
                        eprintln!("attached to pid {pid}; waiting for debugger");
                        remote = server.into_inner();
                    }
                    eprintln!("debugger listening on 127.0.0.1:{port}");
                    // The measured-fast setup as LLDB commands; `xtool debug
                    // lldb` applies them for you.
                    eprintln!("LLDB:");
                    let sysroot = symbols_sysroot(udid.as_deref()).or_else(debugger_sysroot);
                    for line in lldb_setup_lines(
                        port,
                        Path::new("/path/to/App.app/Executable"),
                        sysroot.as_deref(),
                        true,
                    ) {
                        eprintln!("  {line}");
                    }
                    let (mut local, _) = loop {
                        match listener.accept() {
                            Ok(connection) => break connection,
                            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                                remote.pump_ms(20)
                            }
                            Err(e) => return Err(e.into()),
                        }
                    };
                    local.set_nonblocking(true)?;
                    local.set_nodelay(true)?;
                    relay_debugger(&mut local, &mut remote)
                });
                let captured = console.map(console::Console::finish).transpose();
                result?;
                captured?;
                Ok(())
            })
            .await
        }

        DebugCmd::Lldb {
            port,
            attach,
            launch,
            executable,
            lldb,
            conn,
        } => {
            // Mount here, where the person sees it: the forwarder's own
            // output goes to its log.
            ensure_developer_image(conn.target()?).await?;
            // The forwarder runs as a child of this process; its diagnostics
            // go to a log file so they cannot interleave with LLDB's
            // terminal, and print after the session.
            let dir = std::env::temp_dir().join(format!("xtool-lldb-{}", std::process::id()));
            std::fs::create_dir_all(&dir)?;
            let log_path = dir.join("server.log");
            let script_path = dir.join("init.lldb");
            let mut server = {
                use std::process::Stdio;
                let mut cmd = std::process::Command::new(std::env::current_exe()?);
                cmd.arg("debug")
                    .arg("server")
                    .arg("--port")
                    .arg(port.to_string())
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::from(std::fs::File::create(&log_path)?));
                if let Some(bundle_id) = &launch {
                    cmd.arg("--launch").arg(bundle_id);
                }
                if let Some(pid) = attach {
                    cmd.arg("--attach").arg(pid.to_string());
                }
                if let Some(udid) = &conn.udid {
                    cmd.arg("--udid").arg(udid);
                }
                if conn.usb {
                    cmd.arg("--usb");
                }
                if conn.network {
                    cmd.arg("--network");
                }
                cmd.spawn().context("cannot start the debug forwarder")?
            };
            let result = (|| -> Result<()> {
                let listening = wait_for_listener(&mut server, &log_path)?;
                let sysroot = symbols_sysroot(conn.udid.as_deref()).or_else(debugger_sysroot);
                std::fs::write(
                    &script_path,
                    lldb_setup_lines(listening, &executable, sysroot.as_deref(), launch.is_some())
                        .join("\n")
                        + "\n",
                )?;
                let (bin, pythonhome) = find_lldb(lldb.as_deref())?;
                let mut cmd = std::process::Command::new(&bin);
                cmd.arg("-s").arg(&script_path);
                if let Some(home) = &pythonhome {
                    cmd.env("PYTHONHOME", home);
                    cmd.env("LD_LIBRARY_PATH", home.join("lib"));
                }
                let status = cmd
                    .status()
                    .with_context(|| format!("cannot run {}", bin.display()))?;
                if !status.success() {
                    anyhow::bail!("lldb exited with {status}");
                }
                Ok(())
            })();
            let _ = server.kill();
            let _ = server.wait();
            for line in std::fs::read_to_string(&log_path)
                .unwrap_or_default()
                .lines()
                .filter(|line| !line.starts_with("debugger listening"))
            {
                eprintln!("server: {line}");
            }
            let _ = std::fs::remove_dir_all(&dir);
            result
        }

        DebugCmd::Attach { pid, conn } => {
            let udid = conn.target()?;
            ensure_developer_image(udid.clone()).await?;
            on_device(move || {
                with_services(udid.as_deref(), Reach::Developer, &mut |services| {
                    let mut server = mobdev::services::DebugServer::new(services.debugserver()?);
                    server.set_max_packet_size()?;
                    server.attach_pid(pid)?;
                    println!("attached to {pid}");
                    let result = server.registers();
                    let detached = server.detach();
                    let regs = result?;
                    detached?;
                    println!(
                        "pc = {:#014x}  sp = {:#014x}  lr = {:#014x}",
                        regs.pc, regs.sp, regs.x[30]
                    );
                    Ok(())
                })
            })
            .await
        }
    }
}

/// The iPhoneOS SDK inside the installed Darwin SDK bundle, for LLDB's
/// `--sysroot`. Without a sysroot LLDB finds no SDK and reads every system
/// library out of device memory, one round trip at a time.
fn debugger_sysroot() -> Option<PathBuf> {
    sdk::DarwinSDK::current()
        .ok()
        .flatten()
        .and_then(|bundle| sdk::iphoneos_sdk(&bundle.bundle).ok())
        .filter(|sdk| sdk.is_dir())
}

/// LLDB's setup for a device session, as command lines.
///
/// Measured on iPhone 13 / iOS 27.0, an app that loads 664 images
/// (docs/DEVICE_WORKFLOW.md): the 16 KiB memory-cache line takes
/// `process connect` from 8.2 s to 0.9 s — reads leave at the device's page
/// size, not LLDB's 512-byte default — and the index cache takes the next
/// session of the same device from 36.3 s to 32.4 s by keeping the symbol
/// tables LLDB reads out of device memory on disk. LLDB's own module-load
/// defaults resolve every frame's module at the same connect cost as
/// `minimal` and reach `main` 3.7 s faster, so they stay untouched. The
/// search path maps device paths into the exploded sysroot — LLDB's
/// remote-ios platform seeks `<sysroot>/Symbols/...`, which the tree is
/// not — so system frames carry function names. The __cxa_throw
/// breakpoint stops at an Objective-C (or C++) throw, before its SIGABRT;
/// `breakpoint set -E objc` is not used because its trampoline needs
/// libobjc read from disk, and LLDB 21 SIGSEGVs initializing that module.
fn lldb_setup_lines(
    port: u16,
    executable: &Path,
    sysroot: Option<&Path>,
    at_main: bool,
) -> Vec<String> {
    let mut lines = vec![
        "platform select remote-ios".to_string(),
        "settings set target.process.memory-cache-line-size 16384".to_string(),
        "settings set symbols.enable-external-lookup false".to_string(),
        "settings set symbols.enable-lldb-index-cache true".to_string(),
    ];
    lines.push(match sysroot {
        Some(sdk) => format!(
            "target create --sysroot {} {}",
            sdk.display(),
            executable.display()
        ),
        None => format!("target create {}", executable.display()),
    });
    if let Some(sysroot) = sysroot {
        // The remote-ios platform looks for system binaries under
        // `<sysroot>/Symbols/`, which the exploded tree is not; mapping
        // device paths straight into it loads the images from disk and
        // system frames then carry function names.
        lines.push(format!(
            "target modules search-paths add / {}/",
            sysroot.display()
        ));
    }
    if at_main {
        lines.push("breakpoint set --name main".to_string());
    }
    // Stop at a throw, before its SIGABRT: an Objective-C (and C++) throw
    // runs through __cxa_throw, whose symbol rides libc++abi on disk. Not
    // `breakpoint set -E objc`: its trampoline needs libobjc read from
    // disk, and LLDB 21 SIGSEGVs initializing that module — measured.
    lines.push("breakpoint set --name __cxa_throw".to_string());
    lines.push(format!("process connect connect://127.0.0.1:{port}"));
    lines
}

/// The LLDB to run, and the Python home the Swift toolchain's build needs.
/// Order: `--lldb`, `$XTOOL_LLDB`, the Swift toolchain's lldb (beside
/// `swift`), `lldb` on PATH. Measured on this host: LLDB 22+ resolves no
/// system modules over a userspace tunnel, the toolchain's 21 resolves all
/// of them, so it is chosen first and the version is always printed.
fn find_lldb(requested: Option<&Path>) -> Result<(PathBuf, Option<PathBuf>)> {
    let python = python_home();
    let mut candidates: Vec<(PathBuf, Option<PathBuf>)> = Vec::new();
    if let Some(path) = requested {
        let toolchain = path.components().any(|c| c.as_os_str() == "swift");
        candidates.push((path.to_path_buf(), python.filter(|_| toolchain)));
    } else {
        if let Some(path) = std::env::var_os("XTOOL_LLDB") {
            candidates.push((PathBuf::from(path), None));
        }
        if let Ok(swift) = toolchain::swift_binary() {
            if let Ok(tool) = toolchain::driver(&swift, "lldb") {
                candidates.push((tool, python.clone()));
            }
        }
        if let Some(path) = toolchain::which("lldb") {
            candidates.push((path, None));
        }
    }
    for (bin, home) in candidates {
        let mut probe = std::process::Command::new(&bin);
        probe.arg("--version");
        // The toolchain's LLDB embeds Python; --version needs its runtime.
        if let Some(home) = &home {
            probe.env("PYTHONHOME", home);
            probe.env("LD_LIBRARY_PATH", home.join("lib"));
        }
        let Ok(out) = probe.output() else {
            continue;
        };
        let version = String::from_utf8_lossy(&out.stdout).trim().to_owned();
        eprintln!("lldb: {} ({version})", bin.display());
        let major = version
            .rsplit(' ')
            .next()
            .and_then(|v| v.split('.').next())
            .and_then(|major| major.parse::<u32>().ok());
        if home.is_none() && major.is_some_and(|major| major >= 22) {
            eprintln!(
                "warning: lldb {version} resolves no system modules over a userspace tunnel on \
                 Linux (measured); the Swift toolchain's lldb does. Pass --lldb to choose it."
            );
        }
        return Ok((bin, home));
    }
    anyhow::bail!("no runnable lldb found; pass --lldb <path> (XTOOL_LLDB also works)")
}

/// The Python 3.12 runtime the Swift toolchain's LLDB embeds.
fn python_home() -> Option<PathBuf> {
    if let Some(set) = std::env::var_os("XTOOL_LLDB_PYTHONHOME") {
        return Some(PathBuf::from(set));
    }
    let root = std::env::var_os("HOME")
        .map(PathBuf::from)?
        .join(".local/share/uv/python");
    let mut found: Vec<PathBuf> = std::fs::read_dir(&root)
        .ok()?
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("cpython-3.12"))
                && path.join("bin/python3").is_file()
        })
        .collect();
    found.sort();
    found.into_iter().next()
}

/// Wait for the forwarder child to listen, and return the port it bound.
fn wait_for_listener(server: &mut std::process::Child, log: &Path) -> Result<u16> {
    for _ in 0..600 {
        if let Ok(text) = std::fs::read_to_string(log) {
            if let Some(line) = text
                .lines()
                .find_map(|l| l.strip_prefix("debugger listening on 127.0.0.1:"))
            {
                return line.trim().parse().context("malformed listener line");
            }
        }
        if server.try_wait()?.is_some() {
            anyhow::bail!("the debug forwarder exited before it listened");
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    anyhow::bail!("timed out waiting for the debug forwarder")
}

fn relay_debugger(
    local: &mut std::net::TcpStream,
    remote: &mut mobdev::tunnel::Conn<'_>,
) -> XResult<()> {
    use std::io::{ErrorKind, Read, Write};
    let mut to_device = Vec::new();
    let mut to_host = Vec::new();
    let mut buffer = [0u8; 16384];
    let mut remote_closed = false;
    loop {
        if remote_closed && to_host.is_empty() {
            return Ok(());
        }
        if to_device.len() < 65536 {
            match local.read(&mut buffer) {
                Ok(0) => return Ok(()),
                Ok(n) => to_device.extend_from_slice(&buffer[..n]),
                Err(e) if e.kind() == ErrorKind::WouldBlock => {}
                Err(e) => return Err(e.into()),
            }
        }
        if !remote_closed && !to_device.is_empty() {
            match remote.try_write(&to_device) {
                Ok(n) => {
                    to_device.drain(..n);
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => {}
                Err(e) => return Err(e.into()),
            }
        }
        if !remote_closed && to_host.len() < 65536 {
            match remote.try_read(&mut buffer) {
                Ok(0) => remote_closed = true,
                Ok(n) => to_host.extend_from_slice(&buffer[..n]),
                Err(e) if e.kind() == ErrorKind::WouldBlock => {}
                Err(e) => return Err(e.into()),
            }
        }
        if !to_host.is_empty() {
            match local.write(&to_host) {
                Ok(n) => {
                    to_host.drain(..n);
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => {}
                Err(e) => return Err(e.into()),
            }
        }
    }
}

struct Rsd {
    services: Vec<mobdev::rsd::Service>,
}

fn with_tunnel(
    udid: Option<&str>,
    task: &mut dyn FnMut(&mut mobdev::tunnel::Net, &Rsd) -> XResult<()>,
) -> XResult<()> {
    let mut client = mobdev::Lockdown::connect(udid)?;
    if client.os_version().0 < 17 {
        return Err(Error::msg(format!(
            "this needs the developer tunnel of iOS 17 and later, and {} runs iOS {}",
            client.device_name(),
            client.product_version()
        )));
    }
    let mut proxy = mobdev::services::Tunnel::start(&mut client)?;
    let params = proxy.handshake()?;
    let mut net = mobdev::tunnel::Net::open(&params, proxy.into_stream())?;
    let peer_uuid = [
        0x78, 0x74, 0x6f, 0x6f, 0x6c, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x2a,
    ];
    let services = mobdev::rsd::manifest(&mut net, params.server_rsd_port, peer_uuid)?;
    task(&mut net, &Rsd { services })
}

/// The crash-report copy service, by lockdownd's name.
const SVC_CRASH_COPY_LOCKDOWN: &str = "com.apple.crashreportcopymobile";

/// A device's developer services: behind the tunnel on iOS 17 and later,
/// straight from lockdownd before. Both answer the same protocols.
enum Services<'a> {
    Tunnel {
        net: &'a mut mobdev::tunnel::Net,
        rsd: &'a Rsd,
    },
    Lockdown(&'a mut mobdev::Lockdown),
}

impl Services<'_> {
    /// Open a service by lockdownd's name. The tunnel serves the same one
    /// under its `.shim.remote` name, past the RSD check-in.
    fn open(
        &mut self,
        name: &str,
        timeout: Option<std::time::Duration>,
    ) -> XResult<Box<dyn mobdev::afc::Duplex + '_>> {
        match self {
            Services::Tunnel { net, rsd } => {
                let mut stream = open_service(net, rsd, &format!("{name}.shim.remote"))?;
                if let Some(timeout) = timeout {
                    stream.set_read_timeout(timeout);
                }
                Ok(Box::new(stream))
            }
            Services::Lockdown(client) => {
                let mut stream = client.start_service(name, false)?;
                stream.set_read_timeout(Some(
                    timeout.unwrap_or(std::time::Duration::from_secs(30)),
                ))?;
                Ok(Box::new(stream))
            }
        }
    }

    /// The debugserver: the tunnel's debug proxy, or lockdownd's own, which
    /// answers once the developer image is mounted.
    fn debugserver(&mut self) -> XResult<Box<dyn mobdev::afc::Duplex + '_>> {
        match self {
            Services::Tunnel { net, rsd } => Ok(Box::new(open_debug_service(net, rsd)?)),
            Services::Lockdown(client) => Ok(Box::new(client.start_debugserver()?)),
        }
    }
}

/// What a command needs from the device.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Reach {
    /// AFC, installation_proxy and the crash copy: lockdownd serves them on
    /// every release (measured on iOS 27.2.1, and faster than the tunnel,
    /// which takes seconds to open).
    Files,
    /// debugserver and CoreDevice: behind the tunnel from iOS 17 on.
    Developer,
}

/// Whether a command's services sit behind the tunnel: the developer ones on
/// iOS 17 and later. `XTOOL_DEVICE_SERVICES=lockdown` or `=tunnel` decides
/// instead.
fn uses_tunnel(client: &mobdev::Lockdown, reach: Reach) -> bool {
    match std::env::var("XTOOL_DEVICE_SERVICES").as_deref() {
        Ok("lockdown") => false,
        Ok("tunnel") => true,
        _ => reach == Reach::Developer && client.os_version().0 >= 17,
    }
}

/// Run `task` on a device's services, whichever way they are reached.
fn with_services(
    udid: Option<&str>,
    reach: Reach,
    task: &mut dyn FnMut(&mut Services<'_>) -> XResult<()>,
) -> XResult<()> {
    let mut client = mobdev::Lockdown::connect(udid)?;
    if uses_tunnel(&client, reach) {
        let udid = client.udid().to_owned();
        drop(client);
        return with_tunnel(Some(&udid), &mut |net, rsd| {
            task(&mut Services::Tunnel { net, rsd })
        });
    }
    task(&mut Services::Lockdown(&mut client))
}

fn open_debug_service<'a>(
    net: &'a mut mobdev::tunnel::Net,
    rsd: &Rsd,
) -> XResult<mobdev::tunnel::Conn<'a>> {
    let service = rsd.services.iter().find(|s| s.name == SVC_DEBUGPROXY)
        .ok_or_else(|| Error::msg("debugger service unavailable; enable Developer Mode and mount the personalized developer image with `xtool ddi mount-personalized <directory>`"))?;
    net.connect(service.port)
}

/// Lockdown shims require RSDCheckin. RemoteXPC callers receive the raw
/// manifest-port stream and must perform their own RemoteXPC handshake.
fn open_service<'a>(
    net: &'a mut mobdev::tunnel::Net,
    rsd: &Rsd,
    name: &str,
) -> XResult<mobdev::tunnel::Conn<'a>> {
    let service = rsd
        .services
        .iter()
        .find(|s| s.name == name)
        .ok_or_else(|| Error::msg(format!("the device manifest has no {name}")))?;
    let mut stream = net.connect(service.port)?;
    if !service.remote_xpc {
        mobdev::rsd::checkin(&mut stream)?;
    }
    Ok(stream)
}

/// The tunnel, the manifest, the crash-copy socket past its check-in gate,
/// and one AFC task on it.
fn with_crash_service(
    task: &mut dyn FnMut(&mut mobdev::afc::Afc<&mut dyn mobdev::afc::Duplex>) -> XResult<()>,
) -> XResult<()> {
    with_services(None, Reach::Files, &mut |services| {
        let mut stream = services.open(SVC_CRASH_COPY_LOCKDOWN, None)?;
        task(&mut mobdev::afc::Afc::new(
            &mut *stream as &mut dyn mobdev::afc::Duplex,
        ))
    })
}

async fn ddi(cmd: DdiCmd) -> Result<()> {
    use xkit::plistx::DictExt;
    match cmd {
        DdiCmd::MountPersonalized { directory, conn } => {
            let mounted = mount_developer_image(conn.target()?, Some(directory), None).await?;
            println!("{}", mounted.describe());
            Ok(())
        }
        DdiCmd::Mount {
            image,
            signature,
            conn,
        } => {
            let mounted = mount_developer_image(conn.target()?, image, signature).await?;
            println!("{}", mounted.describe());
            Ok(())
        }
        DdiCmd::Import { path } => {
            let found = xkit::ddistore::harvest(&path)?;
            if found.is_empty() {
                anyhow::bail!("{} carries no developer image", path.display());
            }
            println!(
                "developer images: {} in {}",
                found.describe(),
                xkit::ddistore::dir()?.display()
            );
            Ok(())
        }
        DdiCmd::Status => {
            match xkit::ddistore::stored() {
                Ok(stored) => println!(
                    "stored: {} in {}",
                    stored.describe(),
                    xkit::ddistore::dir()?.display()
                ),
                Err(e) => println!("stored: unknown: {e}"),
            }
            on_device(|| {
                let mut client = mobdev::Lockdown::connect(None)?;
                let mut mounter = mobdev::services::ImageMounter::start(&mut client)?;
                let images = mounter.mounted_images()?;
                if images.is_empty() {
                    println!("no developer image mounted");
                }
                for image in images {
                    println!(
                        "{} image mounted: {}",
                        image.str("DiskImageType").unwrap_or("unknown"),
                        image.str("MountPath").unwrap_or("unknown path")
                    );
                }
                println!("developer mode: {}", mounter.developer_mode()?);
                Ok(())
            })
            .await
        }
        DdiCmd::Unmount { mount_path, conn } => {
            on_device(move || {
                let mut client = mobdev::Lockdown::connect(conn.udid.as_deref())?;
                let mut mounter = mobdev::services::ImageMounter::start(&mut client)?;
                mounter.unmount(&mount_path)?;
                println!("unmounted {mount_path}");
                Ok(())
            })
            .await
        }
    }
}

/// What [`mount_developer_image`] did.
enum Mounted {
    Already,
    Personalized(String),
    Classic(String),
}

impl Mounted {
    fn describe(&self) -> String {
        match self {
            Mounted::Already => "a developer image is already mounted".to_owned(),
            Mounted::Personalized(build) => {
                format!("personalized developer image {build} mounted")
            }
            Mounted::Classic(release) => format!("developer image for iOS {release} mounted"),
        }
    }
}

/// Mount the developer image a device needs, unless one is mounted. With no
/// path, the store's image for the device: the personalized one for its board
/// and chip on iOS 17 and later, the classic one of its release before. A
/// path names a `Restore` folder or a classic image (its signature beside it,
/// or `signature`) instead.
async fn mount_developer_image(
    udid: Option<String>,
    path: Option<PathBuf>,
    signature: Option<PathBuf>,
) -> Result<Mounted> {
    use xkit::plistx::DictExt;
    enum Plan {
        Done,
        Classic(PathBuf, PathBuf, String),
        Personalized(
            mobdev::services::ImageMounter,
            mobdev::ddi::PersonalizedImage,
            String,
        ),
    }
    let plan = on_device(move || {
        let mut client = mobdev::Lockdown::connect(udid.as_deref())?;
        let version = client.product_version().to_owned();
        let modern = client.os_version().0 >= 17;
        let ecid = client
            .value(None, "UniqueChipID")?
            .as_unsigned_integer()
            .ok_or_else(|| Error::msg("device has no ECID"))?;
        let mut mounter = mobdev::services::ImageMounter::start(&mut client)?;
        if mounter.mounted_images()?.iter().any(|image| {
            matches!(
                image.str("DiskImageType"),
                Some("Personalized") | Some("Developer")
            )
        }) {
            return Ok(Plan::Done);
        }
        let restore = match &path {
            Some(dir) if dir.join("BuildManifest.plist").is_file() => Some(dir.clone()),
            Some(_) => None,
            None if modern => {
                if !mounter.developer_mode()? {
                    return Err(Error::msg(
                        "Developer Mode is off: turn it on in Settings > Privacy & Security, \
                         restart the device, and try again",
                    ));
                }
                let ids = mounter.personalization_identifiers()?;
                let id = |key: &str| {
                    ids.get(key).and_then(|v| {
                        v.as_unsigned_integer().or_else(|| {
                            let text = v.as_string()?;
                            u64::from_str_radix(text.trim_start_matches("0x"), 16).ok()
                        })
                    })
                };
                let (board, chip) = (id("BoardId").unwrap_or(0), id("ChipID").unwrap_or(0));
                Some(
                    xkit::ddistore::personalized_for(board, chip)?.ok_or_else(|| {
                        Error::msg(format!(
                            "no developer image for this device (iOS {version}) is stored; xtool \
                         takes it from Xcode 15 or later: `xtool ddi import <Xcode.xip>`"
                        ))
                    })?,
                )
            }
            None => None,
        };
        if let Some(restore) = restore {
            if !mounter.developer_mode()? {
                return Err(Error::msg("Developer Mode is off on the device"));
            }
            let ids = mounter.personalization_identifiers()?;
            let nonce = mounter.personalization_nonce()?;
            let build = restore
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            let prepared = mobdev::ddi::prepare(&restore, &ids, ecid, nonce)?;
            return Ok(Plan::Personalized(mounter, prepared, build));
        }
        let image = match path {
            Some(image) => image,
            None => xkit::ddistore::classic_for(&version)?.ok_or_else(|| {
                Error::msg(format!(
                    "no developer image for iOS {version} is stored; xtool takes it from the \
                     Xcode that supported it: `xtool ddi import <Xcode .dmg/.xip/.app>`"
                ))
            })?,
        };
        let signature = signature.unwrap_or_else(|| {
            let mut name = image.file_name().unwrap_or_default().to_owned();
            name.push(".signature");
            image.with_file_name(name)
        });
        Ok(Plan::Classic(image, signature, version))
    })
    .await?;
    match plan {
        Plan::Done => Ok(Mounted::Already),
        Plan::Personalized(mut mounter, prepared, build) => {
            eprintln!("requesting a developer image ticket from Apple");
            let ticket = mobdev::ddi::ticket(prepared.request).await?;
            on_device(move || {
                mounter.mount_personalized(&prepared.image, &prepared.trust_cache, &ticket)?;
                Ok(Mounted::Personalized(build))
            })
            .await
        }
        Plan::Classic(image, signature, version) => {
            on_device(move || {
                let bytes = std::fs::read(&image)
                    .map_err(|e| Error::msg(format!("cannot read {}: {e}", image.display())))?;
                let signature = std::fs::read(&signature).map_err(|e| {
                    Error::msg(format!(
                        "cannot read the image signature {}: {e}",
                        signature.display()
                    ))
                })?;
                let mut client = mobdev::Lockdown::connect(None)?;
                let mut mounter = mobdev::services::ImageMounter::start(&mut client)?;
                match mounter.mount_developer_if_needed(&bytes, &signature)? {
                    mobdev::services::MountOutcome::Mounted => Ok(Mounted::Classic(version)),
                    _ => Ok(Mounted::Already),
                }
            })
            .await
        }
    }
}

/// Mount the developer image before a command that needs the device's
/// developer services, saying so when it does: after a restart none is
/// mounted, and the command would otherwise find no debugger.
async fn ensure_developer_image(udid: Option<String>) -> Result<()> {
    let first = match mount_developer_image(udid.clone(), None, None).await {
        Ok(done) => done,
        // Nothing stored for this device yet: an Xcode xtool can find carries
        // it, and is read for it once.
        Err(e) if e.to_string().contains("is stored") => {
            let Some(xcode) = find_xcode().into_iter().find(|xcode| {
                eprintln!("no developer image stored; reading {}", xcode.display());
                xkit::ddistore::harvest(xcode).is_ok_and(|found| !found.is_empty())
            }) else {
                return Err(e);
            };
            eprintln!("stored the developer images of {}", xcode.display());
            mount_developer_image(udid, None, None).await?
        }
        Err(e) => return Err(e),
    };
    if !matches!(first, Mounted::Already) {
        eprintln!("{}", first.describe());
    }
    Ok(())
}

/// Xcodes on this machine xtool can read, newest first: `$XTOOL_XCODE`, then
/// `Xcode*.xip`, `Xcode*.dmg` and `Xcode*.app` in this folder and in
/// `~/Downloads`.
fn find_xcode() -> Vec<PathBuf> {
    let mut found = Vec::new();
    if let Some(path) = std::env::var_os("XTOOL_XCODE") {
        found.push(PathBuf::from(path));
    }
    let mut places = vec![PathBuf::from(".")];
    if let Some(downloads) = paths::downloads_dir() {
        places.push(downloads);
    }
    let mut candidates: Vec<(std::time::SystemTime, PathBuf)> = Vec::new();
    for dir in places {
        for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let kind = std::path::Path::new(&name)
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or_default()
                .to_owned();
            if name.starts_with("Xcode") && matches!(kind.as_str(), "xip" | "dmg" | "app") {
                let when = entry
                    .metadata()
                    .and_then(|m| m.modified())
                    .unwrap_or(std::time::UNIX_EPOCH);
                candidates.push((when, entry.path()));
            }
        }
    }
    candidates.sort_by_key(|(when, _)| std::cmp::Reverse(*when));
    found.extend(candidates.into_iter().map(|(_, path)| path));
    found
}

async fn profile(cmd: ProfileCmd) -> Result<()> {
    match cmd {
        ProfileCmd::List { conn } => {
            on_device(move || {
                let mut client = mobdev::Lockdown::connect(conn.udid.as_deref())?;
                let mut agent = mobdev::services::MisAgent::start(&mut client)?;
                for der in agent.copy()? {
                    match model::Mobileprovision::from_der(&der) {
                        Ok(profile) => println!(
                            "{}  {}  ({})",
                            profile.uuid(),
                            profile.name(),
                            profile
                                .expiration_date()
                                .map(|d| d.to_string())
                                .unwrap_or_else(|| "no expiry".into())
                        ),
                        Err(_) => println!("profile ({}) bytes", der.len()),
                    }
                }
                Ok(())
            })
            .await
        }
        ProfileCmd::Install { path, conn } => {
            on_device(move || {
                let bytes = std::fs::read(&path)
                    .map_err(|e| Error::msg(format!("cannot read {}: {e}", path.display())))?;
                let mut client = mobdev::Lockdown::connect(conn.udid.as_deref())?;
                mobdev::services::MisAgent::start(&mut client)?.install(&bytes)?;
                println!("installed {}", path.display());
                Ok(())
            })
            .await
        }
        ProfileCmd::Remove { uuid, conn } => {
            on_device(move || {
                let mut client = mobdev::Lockdown::connect(conn.udid.as_deref())?;
                mobdev::services::MisAgent::start(&mut client)?.remove(&uuid)?;
                println!("removed {uuid}");
                Ok(())
            })
            .await
        }
    }
}

async fn unpair(udid: Option<String>) -> Result<()> {
    on_device(move || {
        let udid = match udid {
            Some(udid) => udid,
            None => mobdev::usbmux::pick(None)?.udid,
        };
        mobdev::pairing::delete(&udid)?;
        println!("forgot {udid}; re-pair on the next connection");
        Ok(())
    })
    .await
}

/// Ask the terminal for a two-factor code.
struct Prompt {
    sms: bool,
}

impl gs::TwoFactorDelegate for Prompt {
    fn prefer_sms(&self) -> bool {
        self.sms
    }
    fn select_phone(&mut self, phones: &[(i64, String)]) -> XResult<i64> {
        if let [only] = phones {
            return Ok(only.0);
        }
        let labels: Vec<_> = phones.iter().map(|p| &p.1).collect();
        let index = dialoguer::Select::new()
            .with_prompt("Phone number for SMS")
            .items(&labels)
            .default(0)
            .interact()
            .map_err(|e| Error::msg(e.to_string()))?;
        Ok(phones[index].0)
    }
    fn fetch_code(&mut self) -> XResult<String> {
        dialoguer::Password::new()
            .with_prompt("6-digit code")
            .interact()
            .map_err(|e| Error::msg(e.to_string()))
    }

    fn notify(&mut self, message: &str) {
        println!("→ {message}");
    }
}

#[cfg(test)]
mod debug_cli_tests {
    use super::*;

    #[test]
    fn console_requires_a_new_launch_and_rejects_attach() {
        for args in [
            vec!["xtool", "debug", "server", "--console", "--attach", "1"],
            vec!["xtool", "debug", "server", "--console"],
        ] {
            assert!(Cli::try_parse_from(args).is_err());
        }
    }

    #[test]
    fn launch_console_and_plain_attach_are_valid() {
        assert!(
            Cli::try_parse_from(["xtool", "debug", "server", "--console", "--launch", "app",])
                .is_ok()
        );
        assert!(Cli::try_parse_from(["xtool", "debug", "server", "--attach", "1",]).is_ok());
    }

    #[test]
    fn lldb_setup_applies_the_measured_settings() {
        let lines = lldb_setup_lines(
            12345,
            Path::new("/build/App.app/App"),
            Some(Path::new("/sdk/iPhoneOS.sdk")),
            true,
        );
        assert_eq!(lines[0], "platform select remote-ios");
        assert!(lines
            .iter()
            .any(|line| line == "settings set target.process.memory-cache-line-size 16384"));
        assert!(lines
            .iter()
            .any(|line| line == "settings set symbols.enable-lldb-index-cache true"));
        assert!(lines
            .iter()
            .any(|line| line == "target create --sysroot /sdk/iPhoneOS.sdk /build/App.app/App"));
        assert!(lines
            .iter()
            .any(|line| line == "target modules search-paths add / /sdk/iPhoneOS.sdk/"));
        assert!(lines
            .iter()
            .any(|line| line == "breakpoint set --name main"));
        assert!(lines
            .iter()
            .any(|line| line == "breakpoint set --name __cxa_throw"));
        assert!(!lines.iter().any(|line| line.contains("-E objc")));
        assert_eq!(
            lines.last().unwrap(),
            "process connect connect://127.0.0.1:12345"
        );
    }

    #[test]
    fn lldb_setup_attach_skips_main_breakpoint_and_sysroot() {
        let lines = lldb_setup_lines(999, Path::new("/App"), None, false);
        assert!(!lines
            .iter()
            .any(|line| line == "breakpoint set --name main"));
        assert!(lines
            .iter()
            .any(|line| line == "breakpoint set --name __cxa_throw"));
        assert!(!lines.iter().any(|line| line.contains("--sysroot")));
        assert!(!lines.iter().any(|line| line.contains("search-paths")));
        assert!(lines.iter().any(|line| line == "target create /App"));
    }

    #[test]
    fn debug_lldb_requires_one_process_mode_and_an_executable() {
        assert!(Cli::try_parse_from([
            "xtool",
            "debug",
            "lldb",
            "--launch",
            "app",
            "--executable",
            "/App"
        ])
        .is_ok());
        assert!(Cli::try_parse_from([
            "xtool",
            "debug",
            "lldb",
            "--attach",
            "1",
            "--executable",
            "/App"
        ])
        .is_ok());
        assert!(Cli::try_parse_from(["xtool", "debug", "lldb", "--executable", "/App"]).is_err());
        assert!(Cli::try_parse_from(["xtool", "debug", "lldb", "--launch", "app"]).is_err());
    }

    #[test]
    fn symbols_pull_takes_a_connection() {
        assert!(Cli::try_parse_from(["xtool", "symbols", "pull"]).is_ok());
    }

    #[test]
    fn the_bar_counts_cached_bytes_in_percent_not_in_speed() {
        let mut bar = Bar::new(100);
        bar.done += 40; // a cached file: the percent moves, nothing was fetched
        bar.set(40);
        assert_eq!(bar.pct(), 40);
        assert_eq!(bar.fetched, 0);
        bar.set(70);
        assert_eq!(bar.fetched, 30);
        assert_eq!(bar.pct(), 70);
    }

    #[test]
    fn symbol_file_reads_the_path_and_size() {
        // Measured on the wire (iPhone 13 / iOS 27.0): the size is
        // `expectedLength`, next to a `xpcFileTransfer` object that carries
        // it again.
        let entry = Xpc::Dict(vec![
            (
                "filePath".into(),
                Xpc::String(
                    "/private/preboot/Cryptexes/OS/System/Library/Caches/com.apple.dyld/dyld_shared_cache_arm64e.01"
                        .into(),
                ),
            ),
            (
                "fileTransfer".into(),
                Xpc::Dict(vec![
                    ("expectedLength".into(), Xpc::UInt64(1 << 30)),
                    (
                        "xpcFileTransfer".into(),
                        Xpc::FileTransfer {
                            id: 247,
                            object: Box::new(Xpc::Dict(vec![("s".into(), Xpc::UInt64(1 << 30))])),
                        },
                    ),
                ]),
            ),
        ]);
        assert_eq!(
            symbol_file(&entry).unwrap(),
            (
                "/private/preboot/Cryptexes/OS/System/Library/Caches/com.apple.dyld/dyld_shared_cache_arm64e.01".to_owned(),
                1 << 30
            )
        );
    }
}
