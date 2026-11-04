//! xtool — build, sign and deploy iOS apps from Linux.
//!
//! The CLI is a thin shell over `xkit`: `xkit::mobdev` is synchronous, so
//! every device command runs inside `tokio::task::spawn_blocking` and the
//! library never has to know about the async runtime.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use clap::{Args, Parser, Subcommand};
use xkit::{
    ds, gs, lsp, mobdev, model, pack, paths, pbxproj, provision, sdk, sign, toolchain, xcodebuild,
    xcodeproject, Error, Result as XResult,
};

#[derive(Parser)]
#[command(
    name = "xtool",
    version,
    about = "Cross-platform Xcode replacement",
    after_help = "Env: XTOOL_HOME, XTOOL_CACHE, XTOOL_LOCKDOWN_DIR, XTOOL_USBMUXD_SOCKET,\n\
                  XTOOL_ANISETTE_URL, XTOOL_SWIFT, RUST_LOG"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Check the toolchain, the SDK, usbmuxd and your sign-in
    Setup,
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
    /// Build an Xcode project, as xcodebuild does
    #[command(name = "xcodebuild", disable_help_flag = true)]
    Xcodebuild {
        /// xcodebuild's own arguments: -project, -target, -scheme,
        /// -configuration, -sdk, -arch, -derivedDataPath, and the action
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
    },
    /// Delete the stored credentials
    Logout {
        /// Also forget the saved two-factor authentication data
        #[arg(short, long)]
        reset_2fa: bool,
    },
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
    /// Install the Darwin Swift SDK from Xcode.xip, Xcode.app or a built SDK
    Install {
        /// Path to Xcode.xip, Xcode.app, or darwin.xtoolsdk; asked for when omitted
        path: Option<PathBuf>,
        /// Install a slim SDK (uses less disk space). Slim SDKs cannot be updated in place.
        #[arg(long)]
        slim: bool,
    },
    /// Update the installed Darwin Swift SDK in place
    Update,
    /// Remove the Darwin Swift SDK
    Remove,
    /// Build the Darwin SDK from Xcode.xip
    Build {
        /// Path to Xcode.xip or Xcode.app
        path: PathBuf,
        /// Output directory
        output_dir: PathBuf,
        /// The architecture of the Linux host the SDK is being built for
        #[arg(long, value_enum, default_value = "auto")]
        arch: SdkArch,
    },
    /// Get the status of the Darwin Swift SDK
    Status,
    /// List SDKs registered with SwiftPM
    List,
}

#[derive(clap::ValueEnum, Clone, Copy)]
enum SdkArch {
    Auto,
    #[value(name = "x86_64")]
    X86_64,
    #[value(name = "arm64")]
    Arm64,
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
    /// Upload and mount a developer disk image
    Mount {
        image: PathBuf,
        /// The image's signature file; defaults to <image>.signature
        #[arg(long)]
        signature: Option<PathBuf>,
    },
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
            "USB"
        } else if self.network {
            "Network"
        } else {
            return Ok(None);
        };
        let mut matches = mobdev::usbmux::devices()?
            .into_iter()
            .filter(|d| d.connection_type.eq_ignore_ascii_case(mode))
            .collect::<Vec<_>>();
        matches.sort_by_key(|d| d.device_id);
        match matches.len() {
            0 => anyhow::bail!("no {mode} devices attached"),
            1 => Ok(Some(matches.remove(0).udid)),
            n => anyhow::bail!("{n} {mode} devices attached; pass --udid"),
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

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "warn,xtool=info".into()),
        )
        .with_target(false)
        .init();

    match Cli::parse().command {
        Command::Setup => setup().await,
        Command::Auth { cmd } => {
            auth(cmd.unwrap_or(AuthCmd::Login {
                username: None,
                password: None,
                key: None,
                issuer: None,
                key_id: None,
                mode: None,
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
        Command::Mig { args } => mig(&args),
        Command::Actool { args } => resource_tool("actool", &args),
        Command::Metal { args } => resource_tool("metal", &args),
        Command::Metallib { args } => resource_tool("metallib", &args),
        Command::Xcstringstool { args } => resource_tool("xcstringstool", &args),
        Command::Ibtool { args } => resource_tool("ibtool", &args),
        Command::Xcodebuild { args } => xcodebuild_cmd(&args).await,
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
        } => launch(bundle_id, args, conn).await,
        Command::Apps { conn } => apps(conn).await,
        Command::Logs { conn, grep } => logs(conn, grep).await,
        Command::Tunnel { conn } => tunnel(conn).await,
        Command::Rsd { conn } => rsd(conn).await,
        Command::Crash { cmd } => crash(cmd).await,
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
        Some(url) => println!("anisette: {url} (external server, legacy portal only)"),
        None => println!("anisette: built in (provisions this machine on first use)"),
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
            let mut prompt = Prompt;
            let login = gs::login(&client, &username, &password, &mut prompt).await?;
            let app = gs::apptokens::xcode_token(&client, &login).await?;
            let mut token = ds::AuthToken::xcode_session(
                username.to_lowercase(),
                login.adsid.clone(),
                app.value,
                app.expiry,
            );
            println!("signed in as {}", login.adsid);
            // The team decides which certificates and profiles you can use.
            let teams = ds::LegacyClient::new()?
                .list_teams(&login.adsid, &login.idms_token)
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
        AuthCmd::Logout { reset_2fa } => {
            ds::AuthToken::delete()?;
            if reset_2fa {
                // The provisioning the built-in provider signs two-factor
                // requests with; the next request reprovisions this machine.
                let path = paths::anisette_dir()?;
                match std::fs::remove_dir_all(&path) {
                    Ok(()) => println!("forgot the two-factor device data"),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => println!("could not clear the two-factor data: {e}"),
                }
            }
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
        SdkCmd::Install { path, slim } => {
            let path = match path {
                Some(path) => path,
                None => PathBuf::from(
                    dialoguer::Input::<String>::new()
                        .with_prompt("Path to Xcode.xip, Xcode.app, or darwin.xtoolsdk")
                        .interact_text()?,
                ),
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
                let mode = if slim {
                    sdk::Mode::BuildSlim
                } else {
                    sdk::Mode::BuildNormal
                };
                let arch = sdk::Arch::from_host()?;
                let overrides = sdk::Overrides::from_env();
                sdk::Builder {
                    input,
                    output: bundle.url.clone(),
                    arch,
                    mode,
                    overrides,
                }
                .build()
                .await?;
            }
            if let Some(existing) = sdk::DarwinSDK::current()? {
                println!("Removing existing SDK...");
                existing.remove()?;
            }
            bundle.install().await?;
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
            let arch = sdk::Arch::from_host()?;
            let overrides = sdk::Overrides::from_env();
            sdk::Builder {
                input,
                output: bundle.url.clone(),
                arch,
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
            println!("Updated SDK");
        }
        SdkCmd::Remove => {
            let Some(installed) = sdk::DarwinSDK::current()? else {
                anyhow::bail!("Cannot remove SDK: no Darwin SDK installed");
            };
            installed.remove()?;
            println!("Uninstalled SDK");
        }
        SdkCmd::Build {
            path,
            output_dir,
            arch,
        } => {
            let arch = match arch {
                SdkArch::Auto => sdk::Arch::from_host()?,
                SdkArch::X86_64 => sdk::Arch::X86_64,
                SdkArch::Arm64 => sdk::Arch::Aarch64,
            };
            let input = sdk::Input::detect(&path)?;
            let output = output_dir.join("darwin.xtoolsdk");
            let overrides = sdk::Overrides::from_env();
            sdk::Builder {
                input,
                output: output.clone(),
                arch,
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
        SdkCmd::Status => match sdk::DarwinSDK::current()? {
            Some(installed) => {
                println!("Darwin SDK is installed");
                println!("  Path: {}", installed.bundle.display());
                println!("  Flavor: {}", installed.flavor);
                println!("  Version: {}", installed.version);
            }
            None => println!("Not installed"),
        },
        // SwiftPM's own view, which now includes the Darwin bundle.
        SdkCmd::List => {
            for name in toolchain::sdk_list()? {
                println!("{name}");
            }
        }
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
        sign_the_app(&app.dir, &target.bundle_id, None).await?;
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
async fn sign_the_app(app_dir: &Path, bundle_id: &str, udid: Option<&str>) -> Result<()> {
    let token = ds::AuthToken::require()?;
    let client = ds::AscClient::from_token(&token)?;
    let mut profiles = Vec::new();
    for profile in client.profiles().await? {
        let Some(der) = &profile.der else { continue };
        match model::Mobileprovision::from_der(der) {
            Ok(profile) => profiles.push(profile),
            Err(e) => println!("note: skipping profile `{}`: {e}", profile.name),
        }
    }
    let identities = sign::load_identities();
    // Debug signing, because a signed app that a debugger cannot attach to is
    // useless for `dev run`; distribution signing is a release-build concern.
    let selection = match sign::select(bundle_id, udid, &profiles, &identities) {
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
                // An unsigned bundle is refused at install, so sign it. A failure
                // is a warning, not a stop: a bundle signed elsewhere installs.
                if let Err(e) = sign_the_app(&app.dir, &target.bundle_id, udid.as_deref()).await {
                    println!("warning: the app is unsigned: {e}");
                }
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
/// in this directory.
fn open_project(path: Option<PathBuf>) -> Result<pbxproj::Project> {
    let path = match path {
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
        .and_then(|installed| sdk::iphoneos_sdk(&installed.bundle).ok())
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
            conn,
        } => {
            let project = open_project(path)?;
            let target = match &target {
                Some(name) => project
                    .target(name)
                    .ok_or_else(|| anyhow::anyhow!("{} has no target {name}", project.name()))?,
                None => project.app_target()?,
            };
            let installed = sdk::DarwinSDK::current()?.ok_or_else(|| {
                anyhow::anyhow!("no Darwin SDK installed; run `xtool sdk install <Xcode.xip>`")
            })?;
            let paths = sdk::SdkPaths::for_triple(&installed.bundle, toolchain::IOS_TRIPLE)?;
            let settings = target.settings(configuration.as_deref(), Some(&paths.sdk))?;
            let executable = settings.executable_name();
            let running = settings.configuration().to_owned();
            let tools = xcodebuild::Tools::find()?;
            println!(
                "building {} ({}) for {}",
                target.name(),
                running,
                toolchain::IOS_TRIPLE
            );
            let build = xcodebuild::build(&xcodebuild::Request {
                target,
                configuration,
                sdk: &paths,
                out_dir: &out,
                tools: &tools,
                // The build's tool steps spawn this binary at each tool's
                // own name: the same frontends a person runs from a shell.
                tool_program: std::env::current_exe().ok(),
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
            if sign {
                sign_the_app(&app.dir, &app.bundle_id, udid.as_deref()).await?;
            } else if install && !sign::is_signed(&app.dir, &executable)? {
                // An unsigned bundle is refused at install, so sign it. A failure
                // is a warning, not a stop: a bundle signed elsewhere installs.
                if let Err(e) = sign_the_app(&app.dir, &app.bundle_id, udid.as_deref()).await {
                    println!("warning: the app is unsigned: {e}");
                }
            }

            let mut written = app.dir.clone();
            if ipa {
                written = out.join(format!("{}.ipa", app.name));
                pack::write_ipa(&app, &written)?;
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
    let token = ds::AuthToken::require()?;
    let client = ds::AscClient::from_token(&token)?;
    match cmd {
        DsCmd::Anisette => {
            let data = gs::apptokens::anisette(&gs::GrandSlamClient::new()?).await?;
            for (key, value) in data.dictionary() {
                println!("{key}: {value}");
            }
            return Ok(());
        }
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
            for team in ds::LegacyClient::new()?.list_teams(adsid, session).await? {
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

/// Connect, upload and install over the tunnel, printing the device's
/// progress. iOS 17+ moved both services behind it (measured on iOS 27.0:
/// lockdown's AFC hands out a port and answers nothing; the manifest's afc
/// and installation_proxy shims carry the staged install).
async fn install_ipa(path: PathBuf, udid: Option<String>) -> Result<()> {
    on_device(move || {
        let data = std::fs::read(&path)
            .map_err(|e| Error::Message(format!("cannot read {}: {e}", path.display())))?;
        with_tunnel(udid.as_deref(), &mut |net, services| {
            // Stage first: installation_proxy reads the package from AFC's
            // root. The tunnel carries one connection at a time (a `Conn`
            // borrows the whole stack), so the services take it in turn.
            {
                let mut afc = mobdev::afc::Afc::new(open_service(net, services, SVC_AFC)?);
                if !afc.exists(mobdev::services::STAGING_DIR)? {
                    afc.make_dir(mobdev::services::STAGING_DIR)?;
                }
                let _ = afc.remove_all(mobdev::services::STAGING_FILE);
                afc.write_file(mobdev::services::STAGING_FILE, &data)?;
            }
            let result = {
                let stream = open_service(net, services, SVC_INSTALLATION)?;
                let mut inst = mobdev::services::InstallationProxy::over(stream);
                inst.install(mobdev::services::STAGING_FILE, |status| {
                    if let Some(percent) = status.get("PercentComplete").and_then(|v| v.as_real()) {
                        print!("\rinstalling: {:.0}%", percent);
                    }
                })
            };
            // Clean up the staged copy, through a fresh file connection.
            // Best effort: the install's own answer is the one that matters.
            if let Ok(stream) = open_service(net, services, SVC_AFC) {
                let _ = mobdev::afc::Afc::new(stream).remove_all(mobdev::services::STAGING_FILE);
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
    on_device(move || {
        let mut client = mobdev::Lockdown::connect(conn.udid.as_deref())?;
        let mut inst = mobdev::services::InstallationProxy::start(&mut client)?;
        inst.uninstall(&bundle_id)?;
        println!("uninstalled {bundle_id}");
        Ok(())
    })
    .await
}

async fn launch(bundle_id: String, args: Vec<String>, conn: Connection) -> Result<()> {
    on_device(move || {
        let mut client = mobdev::Lockdown::connect(conn.udid.as_deref())?;
        mobdev::services::DebugServer::launch_app(&mut client, &bundle_id, &args)?;
        println!("launched {bundle_id}");
        Ok(())
    })
    .await
}

/// Every app the device knows about: identifier and display name.
async fn apps(conn: Connection) -> Result<()> {
    on_device(move || {
        let mut client = mobdev::Lockdown::connect(conn.udid.as_deref())?;
        let mut inst = mobdev::services::InstallationProxy::start(&mut client)?;
        let apps = inst.browse()?;
        for app in &apps {
            let id = app
                .get("CFBundleIdentifier")
                .and_then(|v| v.as_string())
                .unwrap_or("-");
            let name = app
                .get("CFBundleName")
                .and_then(|v| v.as_string())
                .unwrap_or("-");
            println!("{id}  {name}");
        }
        println!("{} apps", apps.len());
        let _ = client.goodbye();
        Ok(())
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
        // The peer id: the reference client keeps one host-wide on disk, and every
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

/// The manifest's services, on their exact iOS 17+ names (measured on
/// iPhone 13 / iOS 27.0). The crash reports, the staged files and the
/// install channel all live behind them.
const SVC_CRASH_COPY: &str = "com.apple.crashreportcopymobile.shim.remote";
const SVC_AFC: &str = "com.apple.afc.shim.remote";
const SVC_INSTALLATION: &str = "com.apple.mobile.installation_proxy.shim.remote";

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
                    // The service opens by full path from its root: the reference client
                    // lists "/name" and opens exactly that (measured).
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

/// What a tunnel service session carries: the published manifest, and the
/// RSD door the RemoteXPC services are ordered through.
struct Rsd {
    services: Vec<mobdev::rsd::Service>,
    port: u16,
    peer_uuid: [u8; 16],
}

/// The tunnel and its RSD session: the base every tunnel service starts
/// from.
fn with_tunnel(
    udid: Option<&str>,
    task: &mut dyn FnMut(&mut mobdev::tunnel::Net, &Rsd) -> XResult<()>,
) -> XResult<()> {
    let mut client = mobdev::Lockdown::connect(udid)?;
    let mut proxy = mobdev::services::Tunnel::start(&mut client)?;
    let params = proxy.handshake()?;
    let mut net = mobdev::tunnel::Net::open(&params, proxy.into_stream())?;
    // The peer id: the reference client keeps one host-wide on disk, and every
    // connection to one tunnel has to share it.
    let peer_uuid = [
        0x78, 0x74, 0x6f, 0x6f, 0x6c, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x2a,
    ];
    let services = mobdev::rsd::manifest(&mut net, params.server_rsd_port, peer_uuid)?;
    task(
        &mut net,
        &Rsd {
            services,
            port: params.server_rsd_port,
            peer_uuid,
        },
    )
}

/// One manifest service on the tunnel. A RemoteXPC service opens on the
/// private endpoint its `connect` request orders (its manifest port is a
/// shim that closes on the service's own protocol; measured on iOS 27.0
/// with the AFC shim); a plain lockdown service opens on its port, past
/// the check-in gate.
fn open_service<'a>(
    net: &'a mut mobdev::tunnel::Net,
    rsd: &Rsd,
    name: &str,
) -> XResult<mobdev::tunnel::Conn<'a>> {
    let service = rsd
        .services
        .iter()
        .find(|s| s.name == name)
        .ok_or_else(|| Error::Message(format!("the device manifest has no {name}")))?;
    let port = if service.remote_xpc {
        mobdev::rsd::start_service(net, rsd.port, rsd.peer_uuid, name)?
    } else {
        service.port
    };
    let mut stream = net.connect(port)?;
    if std::env::var("XTOOL_RSD_DEBUG").is_ok() {
        eprintln!(
            "xtool: {name} on :{port} (remote-xpc: {})",
            service.remote_xpc
        );
    }
    if !service.remote_xpc {
        mobdev::rsd::checkin(&mut stream)?;
    }
    Ok(stream)
}

/// The tunnel, the manifest, the crash-copy socket past its check-in gate,
/// and one AFC task on it.
fn with_crash_service(
    task: &mut dyn FnMut(&mut mobdev::afc::Afc<'_>) -> XResult<()>,
) -> XResult<()> {
    with_tunnel(None, &mut |net, rsd| {
        let stream = open_service(net, rsd, SVC_CRASH_COPY)?;
        task(&mut mobdev::afc::Afc::new(stream))
    })
}

async fn ddi(cmd: DdiCmd) -> Result<()> {
    match cmd {
        DdiCmd::Status => {
            on_device(|| {
                let mut client = mobdev::Lockdown::connect(None)?;
                let mut mounter = mobdev::services::ImageMounter::start(&mut client)?;
                match mounter.lookup(mobdev::services::DDI_TYPE)? {
                    Some(signature) => println!(
                        "developer image mounted (signature {} bytes)",
                        signature.len()
                    ),
                    None => println!("no developer image mounted"),
                }
                println!("developer mode: {}", mounter.developer_mode()?);
                Ok(())
            })
            .await
        }
        DdiCmd::Mount { image, signature } => {
            on_device(move || {
                let bytes = std::fs::read(&image)
                    .map_err(|e| Error::msg(format!("cannot read {}: {e}", image.display())))?;
                let signature_path = signature.unwrap_or_else(|| {
                    let mut name = image.file_name().unwrap_or_default().to_owned();
                    name.push(".signature");
                    image.with_file_name(name)
                });
                let signature = std::fs::read(&signature_path).map_err(|e| {
                    Error::msg(format!(
                        "cannot read the image signature {}: {e}",
                        signature_path.display()
                    ))
                })?;
                let mut client = mobdev::Lockdown::connect(None)?;
                let mut mounter = mobdev::services::ImageMounter::start(&mut client)?;
                match mounter.mount_developer_if_needed(&bytes, &signature)? {
                    mobdev::services::MountOutcome::Mounted => println!("mounted"),
                    _ => println!("already mounted"),
                }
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
struct Prompt;

impl gs::TwoFactorDelegate for Prompt {
    fn fetch_code(&mut self) -> XResult<String> {
        dialoguer::Input::<String>::new()
            .with_prompt("6-digit code")
            .interact_text()
            .map_err(|e| Error::msg(e.to_string()))
    }

    fn notify(&mut self, message: &str) {
        println!("→ {message}");
    }
}
