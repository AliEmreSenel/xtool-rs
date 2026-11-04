//! The built-in anisette provider: the machine identity it stores, and
//! Apple's own attestation library, loaded for real.
//!
//! The library needs a directory with `libstoreservicescore.so` and
//! `libCoreADI.so` (xtool downloads them into its cache on first use):
//!
//! ```text
//! XTOOL_ANISETTE_LIBS=/path/to/natives cargo test -p xkit --test anisette
//! ```
//!
//! A host that names no such directory says so and passes for what it cannot
//! run. The test that mints passwords also needs a provisioning record made by
//! the reference tool: point `$XTOOL_ANISETTE_STATE` at a directory holding
//! its `adi.pb` and `device.json`. Only the last test, which talks to Apple's
//! provisioning service, stays behind `--ignored`.

use std::path::PathBuf;
use std::sync::Mutex;

use sha2::Digest as _;
use xkit::gs::anisette::adi::Adi;
use xkit::gs::anisette::AnisetteData;
use xkit::gs::GrandSlamClient;

/// The device slot every anisette provider provisions.
const DS_ID: u64 = -2i64 as u64;

/// `$XTOOL_HOME` is process-global, and these tests point it at their own
/// temporary directories, so they take turns.
static ENV: Mutex<()> = Mutex::new(());

/// One UUID is the whole machine: it is the device id, its SHA-256 is the
/// user id, and its bytes are what the library provisions. The reference's
/// `ADIDataProvider` keeps exactly this one UUID; it is frozen in
/// `device.json` after the first run.
#[test]
fn one_uuid_is_the_device_the_user_and_the_library_id() {
    let _turn = ENV.lock().unwrap();
    let home = tempfile::tempdir().unwrap();
    std::env::set_var("XTOOL_HOME", home.path());

    let device = xkit::gs::DeviceInfo::load().unwrap();
    let uuid = uuid::Uuid::parse_str(&device.device_id).expect("the device id is a UUID");
    assert_eq!(
        device.device_id,
        uuid.to_string().to_uppercase(),
        "the reference's device id is the upper-case UUID string"
    );
    let digest = sha2::Sha256::digest(device.device_id.as_bytes());
    assert_eq!(
        device.local_user_id,
        digest
            .iter()
            .map(|b| format!("{b:02X}"))
            .collect::<String>(),
        "the user id is the SHA-256 of the device id, in upper-case hex"
    );

    let again = xkit::gs::DeviceInfo::load().unwrap();
    assert_eq!(again.device_id, device.device_id, "ids are generated once");
    assert_eq!(again.local_user_id, device.local_user_id);
}

/// Apple's library loads, initialises, and reports a fresh machine as
/// unprovisioned — the state the provisioning handshake starts from.
#[test]
fn a_fresh_machine_reports_itself_unprovisioned() {
    let _turn = ENV.lock().unwrap();
    let Some(libs) = natives() else {
        eprintln!("skipped: set $XTOOL_ANISETTE_LIBS to a directory holding both natives");
        return;
    };
    let home = tempfile::tempdir().unwrap();
    std::env::set_var("XTOOL_HOME", home.path());

    let device = xkit::gs::DeviceInfo::load().unwrap();
    let adi = Adi::open(&libs, &device).expect("Apple's library should load");
    assert!(!adi.is_provisioned(DS_ID).unwrap());
    let error = adi.request_otp(DS_ID).unwrap_err().to_string();
    assert!(error.contains("not provisioned"), "{error}");
}

/// A provisioning record made by the reference tool, opened by our library
/// loader under the identity we derive: the record is recognised, so the
/// identifier, the user id and the on-disk layout all agree with the tool's.
#[test]
fn a_record_from_the_reference_tool_mints_passwords() {
    let _turn = ENV.lock().unwrap();
    let (Some(libs), Some(state)) = (
        natives(),
        std::env::var_os("XTOOL_ANISETTE_STATE").map(PathBuf::from),
    ) else {
        eprintln!("skipped: set $XTOOL_ANISETTE_LIBS and $XTOOL_ANISETTE_STATE");
        return;
    };
    let reference: serde_json::Value =
        serde_json::from_slice(&std::fs::read(state.join("device.json")).unwrap()).unwrap();
    // The record is bound to the identifier it was provisioned with, and ours
    // derives from the device id, so the device id is those bytes spelled as
    // a UUID.
    let bytes = reference["identifier"].as_str().unwrap().as_bytes();
    let hex = bytes.iter().map(|b| format!("{b:02x}")).collect::<String>();
    let home = tempfile::tempdir().unwrap();
    std::env::set_var("XTOOL_HOME", home.path());
    std::env::set_var(
        "XTOOL_DEVICE_ID",
        format!(
            "{}-{}-{}-{}-{}",
            &hex[..8],
            &hex[8..12],
            &hex[12..16],
            &hex[16..20],
            &hex[20..]
        )
        .to_uppercase(),
    );

    std::fs::create_dir_all(home.path().join("anisette")).unwrap();
    std::fs::copy(state.join("adi.pb"), home.path().join("anisette/adi.pb")).unwrap();

    let device = xkit::gs::DeviceInfo::load().unwrap();
    let adi = Adi::open(&libs, &device).expect("Apple's library should load");
    assert!(
        adi.is_provisioned(DS_ID).unwrap(),
        "the record should be recognised as this machine's"
    );
    let (otp, machine_id) = adi.request_otp(DS_ID).unwrap();
    assert!(!otp.is_empty(), "the library mints a password");
    assert!(
        !machine_id.is_empty(),
        "and the machine id that goes with it"
    );
}

/// The full built-in flow against Apple: provision this machine (anonymously,
/// no Apple ID) and mint a real set of attestation headers.
#[tokio::test]
#[ignore = "talks to Apple's provisioning service"]
async fn the_builtin_provider_mints_real_headers() {
    let home = tempfile::tempdir().unwrap();
    {
        let _turn = ENV.lock().unwrap();
        std::env::set_var("XTOOL_HOME", home.path());
    }

    // Grand Slam's client carries the trust Apple's chain needs.
    let client = GrandSlamClient::new().unwrap();
    let data = AnisetteData::fetch(client.http())
        .await
        .expect("provisioning and one OTP request should work");
    assert!(!data.routing_info.is_empty());
    assert!(!data.machine_id.is_empty(), "X-Apple-I-MD-M is base64 data");
    assert!(
        !data.one_time_password.is_empty(),
        "X-Apple-I-MD is base64 data"
    );
    assert_eq!(data.local_user_id.len(), 64);
    let stored = xkit::gs::DeviceInfo::load().unwrap();
    assert_eq!(data.routing_info, stored.routing_info);
    assert_eq!(data.device.routing_info, stored.routing_info);

    // A password covers a 30-second window, so asking twice inside it is
    // stable, and the machine behind it never changes.
    let second = AnisetteData::fetch(client.http())
        .await
        .expect("the machine is provisioned now");
    assert_eq!(second.machine_id, data.machine_id, "the same machine");
    assert_eq!(second.routing_info, data.routing_info);
    assert_eq!(
        second.one_time_password, data.one_time_password,
        "a password covers a time window"
    );

    // Past the window's end the same machine answers with a fresh password.
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    tokio::time::sleep(std::time::Duration::from_secs(30 - now % 30 + 1)).await;
    let rotated = AnisetteData::fetch(client.http())
        .await
        .expect("a password for the next window");
    assert_eq!(rotated.machine_id, data.machine_id);
    assert_ne!(
        rotated.one_time_password, data.one_time_password,
        "passwords rotate"
    );
}

fn natives() -> Option<PathBuf> {
    std::env::var_os("XTOOL_ANISETTE_LIBS").map(PathBuf::from)
}

/// A corrupt `device.json` is not "absent": minting a fresh device id over a
/// file we failed to parse leaves the key material bound to the old one, and
/// every later request attests for a device Apple never provisioned, forever.
#[test]
fn a_corrupt_device_file_fails_loudly() {
    let _turn = ENV.lock().unwrap();
    std::env::remove_var("XTOOL_DEVICE_ID");
    let home = tempfile::tempdir().unwrap();
    std::env::set_var("XTOOL_HOME", home.path());
    std::fs::write(home.path().join("device.json"), b"{").unwrap();
    let error = xkit::gs::DeviceInfo::load().unwrap_err().to_string();
    assert!(error.contains("corrupt"), "{error}");
}

/// The user id is SHA-256 of the device id, always: a file that pairs a
/// device id with another device's user id (a persisted override) must not
/// ship two identities in one request.
#[test]
fn a_stale_user_id_is_rederived_on_load() {
    let _turn = ENV.lock().unwrap();
    std::env::remove_var("XTOOL_DEVICE_ID");
    let home = tempfile::tempdir().unwrap();
    std::env::set_var("XTOOL_HOME", home.path());
    let first = xkit::gs::DeviceInfo::load().unwrap();
    std::fs::write(
        home.path().join("device.json"),
        format!(
            "{{\"device_id\":\"0A9A1F8C-4A4F-4E37-9C52-000000000001\",\"client_info\":\"{}\",\"user_agent\":\"{}\",\"local_user_id\":\"{}\",\"routing_info\":\"17106176\"}}",
            first.client_info, first.user_agent, first.local_user_id
        ),
    )
    .unwrap();
    let device = xkit::gs::DeviceInfo::load().unwrap();
    let digest = sha2::Sha256::digest(device.device_id.as_bytes());
    assert_eq!(
        device.local_user_id,
        digest
            .iter()
            .map(|b| format!("{b:02X}"))
            .collect::<String>(),
        "the user id is re-derived from the device id it names"
    );
}

/// The process boundary must carry one complete identity and must not inherit
/// credentials or agent access from the calling shell.
#[test]
fn a_local_command_supplies_its_whole_identity_without_inheriting_secrets() {
    let _turn = ENV.lock().unwrap();
    let home = tempfile::tempdir().unwrap();
    std::env::set_var("XTOOL_HOME", home.path());
    std::env::remove_var("XTOOL_ANISETTE_URL");
    std::env::remove_var("XTOOL_ANISETTE_COMMAND");
    std::env::remove_var("XTOOL_DEVICE_ID");
    std::env::set_var("XTOOL_TEST_SECRET", "must-not-cross-the-provider-boundary");
    let original = xkit::gs::DeviceInfo::load().unwrap();
    let saved = std::fs::read(home.path().join("device.json")).unwrap();
    let mut headers = serde_json::json!({
        "X-MMe-Client-Info": "<MacBookPro16,2> <macOS;26.7.1;25G241> <com.apple.AuthKit/1 (com.apple.akd/1.0)>",
        "User-Agent": "akd/test-provider",
        "X-Mme-Device-Id": "01234567-89AB-CDEF-0123-456789ABCDEF",
        "X-Apple-I-MD-LU": "A".repeat(64),
        "X-Apple-I-MD-RINFO": 67437824,
        "X-Apple-I-MD": "b3Rw",
        "X-Apple-I-MD-M": "bWFjaGluZQ==",
        "X-Apple-I-Client-Time": "2026-11-04T20:00:00Z",
        "X-Apple-I-TimeZone": "UTC",
        "X-Apple-Locale": "en_US",
        "X-Apple-I-SRL-NO": "0"
    });
    let configure = |headers: &serde_json::Value| {
        std::fs::write(
            home.path().join("anisette.json"),
            serde_json::to_vec(&serde_json::json!({"command": [
                "/usr/bin/python3", "-I", "-S", "-c",
                "import os,sys; assert 'XTOOL_TEST_SECRET' not in os.environ; assert 'HOME' not in os.environ; assert 'SSH_AUTH_SOCK' not in os.environ; print(sys.argv[1])",
                headers.to_string()
            ]})).unwrap(),
        ).unwrap();
    };
    configure(&headers);
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let http = reqwest::Client::new();
    let data = runtime.block_on(AnisetteData::fetch(&http)).unwrap();
    assert_ne!(data.device.device_id, original.device_id);
    assert_eq!(data.device.device_id, headers["X-Mme-Device-Id"]);
    assert_eq!(data.device.user_agent, "akd/test-provider");
    assert_eq!(data.local_user_id, "A".repeat(64));
    assert_eq!(data.device.local_user_id, data.local_user_id);
    assert_eq!(data.device.routing_info, data.routing_info);
    assert_eq!(data.routing_info, "67437824");
    assert!(data
        .dictionary()
        .contains(&("X-Apple-I-SRL-NO".into(), "0".into())));
    assert_eq!(
        std::fs::read(home.path().join("device.json")).unwrap(),
        saved
    );

    // Incomplete helper output must fail, rather than falling back to the
    // Android identity on disk or fetching an identity over the network.
    headers.as_object_mut().unwrap().remove("User-Agent");
    configure(&headers);
    let error = runtime.block_on(AnisetteData::fetch(&http)).unwrap_err();
    assert!(error.to_string().contains("omitted User-Agent"));
    std::env::remove_var("XTOOL_TEST_SECRET");
}
