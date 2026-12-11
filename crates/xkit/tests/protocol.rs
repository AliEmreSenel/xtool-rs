//! Wire formats and file formats, tested without a device, a network or an
//! Apple account.

use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};

use plist::Value;
use xkit::mobdev::{pairing, pairing::PairRecord, Stream};
use xkit::model::{Certificate, Keypair, Mobileprovision};
use xkit::pack::{self, AppInfo};
use xkit::plistx::{self, DictExt};
use xkit::provision;
use xkit::{lsp, macho, sign, toolchain};

const UDID: &str = "00008120-0012345678901234";

// ---------- plist helpers ---------------------------------------------------

#[test]
fn plist_roundtrip_xml_and_binary() {
    let value = plistx::dict_with(|d| {
        d.insert("Request".into(), Value::from("GetValue"));
        d.insert("Key".into(), Value::from("ProductVersion"));
        d.insert("Flag".into(), Value::from(true));
        d.insert("Number".into(), Value::from(62078i64));
        d.insert("Blob".into(), Value::Data(vec![0, 1, 2, 255]));
    });

    let xml = plistx::encode_xml(&value).unwrap();
    let binary = plistx::encode_binary(&value).unwrap();
    for bytes in [xml, binary] {
        let dict = plistx::expect_dict(plistx::decode(&bytes).unwrap()).unwrap();
        assert_eq!(dict.str("Request"), Some("GetValue"));
        assert_eq!(dict.str("Key"), Some("ProductVersion"));
        assert_eq!(dict.boolean("Flag"), Some(true));
        assert_eq!(dict.int("Number"), Some(62078));
        assert_eq!(dict.data("Blob"), Some(&[0u8, 1, 2, 255][..]));
    }
}

// ---------- lockdownd framing ----------------------------------------------

/// lockdownd framing is a 4-byte big-endian length followed by the plist.
#[test]
fn stream_prefixes_plists_with_a_be_length() {
    let (a, mut b) = UnixStream::pair().unwrap();
    let mut out = Stream::plain(a).unwrap();
    let value = plistx::dict_with(|d| {
        d.insert("Request".into(), Value::from("GetValue"));
        d.insert("Key".into(), Value::from("ProductVersion"));
    });
    out.send_plist(&value).unwrap();

    let mut len = [0u8; 4];
    b.read_exact(&mut len).unwrap();
    let len = u32::from_be_bytes(len) as usize;
    assert!(len > 40 && len < 4096, "sane body length, got {len}");
    let mut body = vec![0u8; len];
    b.read_exact(&mut body).unwrap();
    assert!(body.starts_with(b"<?xml"), "lockdownd is XML plists");
    let dict = plistx::expect_dict(plistx::decode(&body).unwrap()).unwrap();
    assert_eq!(dict.str("Request"), Some("GetValue"));
}

#[test]
fn stream_reads_a_binary_plist_reply() {
    let (a, mut b) = UnixStream::pair().unwrap();
    let reply = plistx::dict_with(|d| {
        d.insert("Type".into(), Value::from("com.apple.mobile.device"));
        d.insert("Value".into(), Value::from("18.5"));
    });
    let body = plistx::encode_binary(&reply).unwrap();
    let mut framed = Vec::new();
    framed.extend_from_slice(&(body.len() as u32).to_be_bytes());
    framed.extend_from_slice(&body);
    b.write_all(&framed).unwrap();

    let mut stream = Stream::plain(a).unwrap();
    let got = plistx::expect_dict(stream.recv_plist().unwrap()).unwrap();
    assert_eq!(got.str("Value"), Some("18.5"));
    assert_eq!(got.str("Type"), Some("com.apple.mobile.device"));
}

#[test]
fn stream_turns_a_device_error_key_into_an_error() {
    let reply = plistx::dict_with(|d| {
        d.insert("Error".into(), Value::from("PasswordProtected"));
        d.insert(
            "ErrorDescription".into(),
            Value::from("the device is locked"),
        );
    });
    let mut stream = Stream::plain(UnixStream::pair().unwrap().0).unwrap();
    let err = stream
        .check_result(reply)
        .expect_err("an Error key is an error");
    let text = err.to_string();
    assert!(text.contains("PasswordProtected"), "{text}");
    assert!(text.contains("device is locked"), "{text}");
}

#[test]
fn an_absurd_announced_length_is_refused() {
    let (a, mut b) = UnixStream::pair().unwrap();
    b.write_all(&0x7fff_ffffu32.to_be_bytes()).unwrap();
    let mut stream = Stream::plain(a).unwrap();
    assert!(stream.recv_plist().is_err());
}

// ---------- pairing ---------------------------------------------------------

/// The pairing record is a certificate chain: a self-signed root, a host
/// certificate and a device certificate built from the device's key, all
/// signed by the root.
#[test]
fn pairing_record_is_a_verifiable_chain() {
    let dir = tempfile::tempdir().unwrap();
    // Pairing records live where usbmuxd keeps them; redirect for the test.
    std::env::set_var("XTOOL_LOCKDOWN_DIR", dir.path());

    let device = openssl::rsa::Rsa::generate(2048).unwrap();
    let der = device.public_key_to_der().unwrap();
    let record = PairRecord::generate(&der).unwrap();

    let root = openssl::x509::X509::from_pem(record.root_cert_pem().unwrap()).unwrap();
    let host = openssl::x509::X509::from_pem(record.host_cert_pem().unwrap()).unwrap();
    let device_cert = openssl::x509::X509::from_pem(record.device_cert_pem().unwrap()).unwrap();

    assert!(
        root.verify(&root.public_key().unwrap()).unwrap(),
        "the root is self-signed"
    );
    assert!(host.verify(&root.public_key().unwrap()).unwrap());
    assert!(device_cert.verify(&root.public_key().unwrap()).unwrap());
    assert_eq!(
        device_cert
            .public_key()
            .unwrap()
            .public_key_to_der()
            .unwrap(),
        der,
        "the device certificate must carry the device's public key"
    );
    assert_eq!(
        root.serial_number().to_bn().unwrap(),
        openssl::bn::BigNum::from_u32(0).unwrap(),
        "pairing certificates carry serial 0"
    );

    // What goes to the device carries no private key.
    let view = record.public_view();
    assert!(view.get("RootPrivateKey").is_none());
    assert!(view.get("HostPrivateKey").is_none());
    assert!(view.get("RootCertificate").is_some());

    // On disk it is what usbmuxd expects: a plist named after the UDID.
    record.save("TESTUDID").unwrap();
    assert!(pairing::exists("TESTUDID"));
    let loaded = PairRecord::load("TESTUDID").unwrap().expect("record saved");
    assert_eq!(loaded.host_id().unwrap(), record.host_id().unwrap());
    assert_eq!(loaded.system_buid().unwrap(), record.system_buid().unwrap());
    assert!(loaded.escrow_bag().is_none());

    // The device's answer is merged in: the EscrowBag unlocks service starts.
    let mut with_bag = loaded;
    let response = plistx::dict_of(|d| {
        d.insert("EscrowBag".into(), Value::Data(vec![9, 8, 7]));
    });
    with_bag.with_pair_response(&response);
    assert_eq!(with_bag.escrow_bag(), Some(&[9u8, 8, 7][..]));

    pairing::delete("TESTUDID").unwrap();
    assert!(!pairing::exists("TESTUDID"));
}

// ---------- packaging ------------------------------------------------------

#[test]
fn info_plist_carries_what_ios_needs_to_launch_the_app() {
    let plist = pack::info_plist(&AppInfo {
        bundle_id: "com.example.Hello",
        name: "Hello",
        executable: "Hello",
        version: "1.2",
        build: "7",
        min_os: "16.0",
        icon: Some("AppIcon"),
        info_path: None,
    });
    let dict = plist.as_dictionary().unwrap();
    assert_eq!(dict.str("CFBundleIdentifier"), Some("com.example.Hello"));
    assert_eq!(dict.str("CFBundleExecutable"), Some("Hello"));
    assert_eq!(dict.str("CFBundlePackageType"), Some("APPL"));
    assert_eq!(dict.str("CFBundleVersion"), Some("7"));
    assert_eq!(dict.str("MinimumOSVersion"), Some("16.0"));
    assert_eq!(dict.boolean("LSRequiresIPhoneOS"), Some(true));
    assert!(
        dict.dict("UILaunchScreen").is_some(),
        "iOS 14+ kills apps with no launch screen"
    );
    assert!(dict.dict("CFBundleIcons").is_some());
    assert_eq!(
        dict.array("CFBundleSupportedPlatforms").map(|a| a.len()),
        Some(1)
    );
}

#[test]
fn app_info_path_is_the_source_like_in_xcode() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let binary = root.join("Hello");
    std::fs::write(&binary, b"\xcf\xfa\xed\xfe fake mach-o").unwrap();
    let user = root.join("Info.plist");
    std::fs::write(
        &user,
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>NSCameraUsageDescription</key><string>Scan codes in $(PRODUCT_NAME).</string>
<key>NSBonjourServices</key><array><string>_hello._udp</string></array>
<key>CFBundleIdentifier</key><string>$(PRODUCT_BUNDLE_IDENTIFIER)</string>
<key>CFBundleShortVersionString</key><string>2.5</string>
<key>Unknown</key><string>a${NOT_A_SETTING}b</string>
</dict></plist>"#,
    )
    .unwrap();
    let info = AppInfo {
        bundle_id: "com.example.Hello",
        name: "Hello",
        executable: "Hello",
        version: "1.0",
        build: "7",
        min_os: "16.0",
        icon: None,
        info_path: Some(user.to_str().unwrap()),
    };
    let app =
        pack::assemble_app(&root.join("out"), "Hello", &binary, &info, &[], &[], &[]).unwrap();
    let plist = Value::from_file(app.dir.join("Info.plist"))
        .unwrap()
        .into_dictionary()
        .unwrap();
    let get = |k: &str| plist.get(k).and_then(|v| v.as_string()).map(str::to_owned);
    // The project's keys are there, with build settings expanded...
    assert_eq!(
        get("NSCameraUsageDescription").as_deref(),
        Some("Scan codes in Hello.")
    );
    assert!(plist
        .get("NSBonjourServices")
        .and_then(|v| v.as_array())
        .is_some());
    assert_eq!(
        get("CFBundleIdentifier").as_deref(),
        Some("com.example.Hello")
    );
    assert_eq!(get("Unknown").as_deref(), Some("ab"));
    // ...its values win over generated ones...
    assert_eq!(get("CFBundleShortVersionString").as_deref(), Some("2.5"));
    // ...and what it leaves out is still generated.
    assert_eq!(get("CFBundleExecutable").as_deref(), Some("Hello"));
    assert_eq!(get("CFBundleVersion").as_deref(), Some("7"));
    assert!(plist.get("UILaunchScreen").is_some());
}

#[test]
fn app_bundle_is_assembled_and_zipped_like_an_ipa() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let binary = root.join("Hello");
    std::fs::write(&binary, b"\xcf\xfa\xed\xfe fake mach-o").unwrap();
    let icon = root.join("AppIcon60x60.png");
    std::fs::write(&icon, b"\x89PNG fake").unwrap();

    let info = AppInfo {
        bundle_id: "com.example.Hello",
        name: "Hello",
        executable: "Hello",
        version: "1.0",
        build: "1",
        min_os: "16.0",
        icon: Some("AppIcon60x60"),
        info_path: None,
    };
    let app = pack::assemble_app(
        &root.join("out"),
        "Hello",
        &binary,
        &info,
        std::slice::from_ref(&icon),
        &[],
        &[],
    )
    .unwrap();
    assert_eq!(app.name, "Hello");
    assert_eq!(app.bundle_id, "com.example.Hello");
    assert!(app.dir.join("Hello").is_file(), "the executable is copied");
    assert!(app.dir.join("Info.plist").is_file());
    assert!(
        app.dir.join("AppIcon60x60.png").is_file(),
        "the icon is packaged"
    );

    let ipa = root.join("Hello.ipa");
    pack::write_ipa(&app, &ipa).unwrap();
    let names = zip_names(&ipa);
    assert!(
        names.iter().any(|n| n == "Payload/Hello.app/Info.plist"),
        "an .ipa puts the bundle in Payload/: {names:?}"
    );
    assert!(names.iter().any(|n| n.ends_with("/Hello")));
    assert_eq!(
        sign::bundle_id_of(&app.dir).unwrap(),
        "com.example.Hello",
        "the bundle id is readable back out of the built app"
    );
}

fn zip_names(path: &Path) -> Vec<String> {
    let file = std::fs::File::open(path).unwrap();
    let mut archive = zip::ZipArchive::new(file).unwrap();
    (0..archive.len())
        .map(|i| {
            let entry = archive.by_index(i).unwrap();
            entry.name().unwrap().to_string()
        })
        .collect()
}

#[test]
fn xtool_yml_derives_the_bundle_id() {
    let dir = tempfile::tempdir().unwrap();
    // Upstream spells these orgID / bundleID; both spellings are accepted.
    std::fs::write(
        dir.path().join("xtool.yml"),
        "version: 1\norgID: com.example\nproduct: Hello\n",
    )
    .unwrap();
    let schema = pack::PackSchema::load(&dir.path().join("xtool.yml"))
        .unwrap()
        .validated()
        .unwrap();
    assert_eq!(schema.bundle_id_for("Hello"), "com.example.Hello");
    // A `product` is enough: the bundle id is derived from org + product.
    assert_eq!(schema.bundle_id().as_deref(), Some("com.example.Hello"));

    std::fs::write(
        dir.path().join("camel.yml"),
        "version: 1\norgId: com.example\n",
    )
    .unwrap();
    let schema = pack::PackSchema::load(&dir.path().join("camel.yml"))
        .unwrap()
        .validated()
        .unwrap();
    assert_eq!(schema.bundle_id_for("App"), "com.example.App");

    std::fs::write(
        dir.path().join("fixed.yml"),
        "version: 1\nbundleID: com.example.fixed\n",
    )
    .unwrap();
    let schema = pack::PackSchema::load(&dir.path().join("fixed.yml"))
        .unwrap()
        .validated()
        .unwrap();
    assert_eq!(schema.bundle_id().as_deref(), Some("com.example.fixed"));
}

// ---------- JWT (App Store Connect) ----------------------------------------

/// Apple requires ES256 with the key id in the header; a token that will not
/// verify is a 401 with no explanation, so this is worth pinning down.
#[test]
fn jwt_signs_and_verifies_es256() {
    let pem = p256_pem();
    let signer = xkit::ds::jwt::JwtSigner::from_pem(&pem, "KEYID12345", "issuer-uuid").unwrap();
    let token = signer.token("appstoreconnect-v1", 600).unwrap();

    let claims = signer.verify(&token).unwrap();
    assert_eq!(claims.aud, "appstoreconnect-v1");
    assert_eq!(claims.iss, "issuer-uuid");
    assert_eq!(claims.kid, "KEYID12345");
    assert!(claims.exp > claims.iat);

    let header = header_of(&token);
    assert!(header.contains("\"alg\":\"ES256\""), "{header}");
    assert!(header.contains("\"kid\":\"KEYID12345\""), "{header}");

    // Flipping one character of the signature must break verification.
    let mut tampered = token.clone();
    let last = tampered.pop().unwrap();
    tampered.push(if last == 'A' { 'B' } else { 'A' });
    assert!(signer.verify(&tampered).is_err());
    assert!(signer.verify("not-a-jwt").is_err());
    // A key that did not sign it must refuse it.
    let other =
        xkit::ds::jwt::JwtSigner::from_pem(&p256_pem(), "KEYID12345", "issuer-uuid").unwrap();
    assert!(other.verify(&token).is_err());
}

fn p256_pem() -> String {
    // A fresh P-256 key in PKCS#8 PEM, the shape of Apple's AuthKey_*.p8.
    use base64::Engine as _;
    use openssl::ec::EcGroup;
    use openssl::ec::EcKey;
    use openssl::nid::Nid;
    use openssl::pkey::PKey;

    let group = EcGroup::from_curve_name(Nid::X9_62_PRIME256V1).unwrap();
    let key = EcKey::generate(&group).unwrap();
    // `private_key_to_pkcs8` hands back DER, so the PEM armour the signer wants
    // is built by hand: the same 64-column layout `openssl` itself writes.
    let der = PKey::from_ec_key(key)
        .unwrap()
        .private_key_to_pkcs8()
        .unwrap();
    let body = base64::engine::general_purpose::STANDARD.encode(&der);
    let mut pem = String::from("-----BEGIN PRIVATE KEY-----\n");
    for line in body.as_bytes().chunks(64) {
        pem.push_str(std::str::from_utf8(line).unwrap());
        pem.push('\n');
    }
    pem.push_str("-----END PRIVATE KEY-----\n");
    pem
}

fn header_of(token: &str) -> String {
    use base64::Engine as _;
    let part = token.split('.').next().unwrap();
    String::from_utf8(
        base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(part)
            .unwrap(),
    )
    .unwrap()
}

// ---------- Mach-O signature detection ------------------------------------

#[test]
fn signed_binaries_are_detected() {
    assert_eq!(sign::check_signed(&macho_with_cmd(0x1d)), Some(true)); // LC_CODE_SIGNATURE
    assert_eq!(sign::check_signed(&macho_with_cmd(0x32)), Some(false)); // LC_BUILD_VERSION
    assert_eq!(sign::check_signed(b"#!/bin/sh\necho hi\n"), None);
    assert_eq!(sign::check_signed(b"\xcf\xfa"), None);
}

/// A 64-bit little-endian Mach-O whose one load command is a
/// `linkedit_data_command` pointing at the 16 bytes that end the file.
fn macho_with_cmd(cmd: u32) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&0xfeedfacfu32.to_le_bytes());
    out.extend_from_slice(&0x0100000cu32.to_le_bytes()); // CPU_TYPE_ARM64
    out.extend_from_slice(&0x0000000cu32.to_le_bytes()); // subtype
    out.extend_from_slice(&2u32.to_le_bytes()); // MH_EXECUTE
    out.extend_from_slice(&1u32.to_le_bytes()); // ncmds, at mach_header+16
    out.extend_from_slice(&16u32.to_le_bytes()); // sizeofcmds
    out.extend_from_slice(&0u32.to_le_bytes()); // flags
    out.extend_from_slice(&0u32.to_le_bytes()); // reserved
    out.extend_from_slice(&cmd.to_le_bytes()); // load command starts at +32
    out.extend_from_slice(&16u32.to_le_bytes()); // cmdsize
    out.extend_from_slice(&48u32.to_le_bytes()); // dataoff
    out.extend_from_slice(&16u32.to_le_bytes()); // datasize
    out.extend_from_slice(&0xfade0cc0u32.to_be_bytes()); // a SuperBlob magic
    out.resize(64, 0);
    out
}

// ---------- provisioning profiles and certificates ------------------------

/// Serial numbers come back from Apple in decimal, hex, upper- and lowercase,
/// and as fixed-width strings; matching them is how a profile finds its
/// certificate.
#[test]
fn certificate_serials_match_in_every_spelling() {
    let pem = self_signed_pem();
    let cert = Certificate::from_pem(&pem).unwrap();
    // 0x00AB… is stored with a leading zero byte in DER; the hex form drops
    // the zero byte, which is the behaviour serial-number bugs come from.
    assert_eq!(cert.serial_hex(), "ABCD1234");
    assert!(cert.has_serial_number("ABCD1234"));
    assert!(cert.has_serial_number("abcd1234"));
    assert!(cert.has_serial_number("0000abcd1234"));
    assert!(cert.has_serial_number("00ABCD1234"));
    assert!(!cert.has_serial_number("deadbeef"));
    assert!(!cert.is_expired(cert.not_before()));
    assert!(cert.is_expired(cert.not_after() + 1));
    assert_eq!(cert.common_name(), "iPhone Developer: Test (TEAMID1234)");
    assert_eq!(cert.team_id(), Some("TEAMID1234"));
}

fn self_signed_pem() -> String {
    self_signed_identity().0
}

/// A self-signed certificate and its private key, in the form signing wants.
fn self_signed_identity() -> (String, String) {
    use openssl::asn1::{Asn1Integer, Asn1Time};
    use openssl::bn::BigNum;
    use openssl::hash::MessageDigest;
    use openssl::pkey::PKey;
    use openssl::rsa::Rsa;
    use openssl::x509::{X509Name, X509};

    let key = PKey::from_rsa(Rsa::generate(2048).unwrap()).unwrap();
    let mut name = X509Name::builder().unwrap();
    name.append_entry_by_text("CN", "iPhone Developer: Test (TEAMID1234)")
        .unwrap();
    // Apple puts the team identifier in `OU`; the CN repeats it in parentheses
    // for humans, but code reads the attribute.
    name.append_entry_by_text("OU", "TEAMID1234").unwrap();
    let name = name.build();
    let mut builder = X509::builder().unwrap();
    builder.set_version(2).unwrap();
    builder
        .set_serial_number(
            &Asn1Integer::from_bn(&BigNum::from_hex_str("ABCD1234").unwrap()).unwrap(),
        )
        .unwrap();
    builder.set_subject_name(&name).unwrap();
    builder.set_issuer_name(&name).unwrap();
    builder.set_pubkey(&key).unwrap();
    builder
        .set_not_before(&Asn1Time::days_from_now(0).unwrap())
        .unwrap();
    builder
        .set_not_after(&Asn1Time::days_from_now(30).unwrap())
        .unwrap();
    builder.sign(&key, MessageDigest::sha256()).unwrap();
    (
        String::from_utf8(builder.build().to_pem().unwrap().to_vec()).unwrap(),
        String::from_utf8(key.private_key_to_pem_pkcs8().unwrap()).unwrap(),
    )
}

#[test]
fn garbage_profiles_are_rejected_with_a_message() {
    // A profile is a CMS blob, so anything else has to fail with a message.
    let result = Mobileprovision::from_der(b"not a pkcs#7 blob");
    assert!(result.is_err(), "garbage is rejected");
}

#[test]
fn keypair_makes_a_p10_request() {
    let key = Keypair::generate().unwrap();
    let csr = key.generate_csr("iPhone Developer: Test", "US").unwrap();
    assert!(csr.contains("BEGIN CERTIFICATE REQUEST"), "{csr}");
    let request = openssl::x509::X509Req::from_pem(csr.as_bytes()).unwrap();
    let subject = subject_of(&request);
    assert_eq!(
        subject,
        ["iPhone Developer: Test".to_owned(), "US".to_owned()].join(",")
    );
    // PKCS#8, the format sign.rs reads identities back from. (Apple issues the
    // developer certificate for this RSA key; the App Store Connect API key is
    // a separate P-256 key.)
    assert!(key.private_key_pem().unwrap().contains("BEGIN PRIVATE KEY"));
}

// ---------- toolchain helpers ---------------------------------------------

/// The subject as `CN,C`, in the order Apple expects it.
fn subject_of(request: &openssl::x509::X509Req) -> String {
    use openssl::nid::Nid;
    let name = request.subject_name();
    let take = |nid| {
        name.entries_by_nid(nid)
            .next()
            .map(|entry| String::from_utf8_lossy(entry.data().as_slice()).into_owned())
            .unwrap_or_default()
    };
    [take(Nid::COMMONNAME), take(Nid::COUNTRYNAME)].join(",")
}

#[test]
fn swift_products_are_found_in_the_manifest() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("Package.swift"),
        r#"// swift-tools-version:6.0
import PackageDescription
let package = Package(
    name: "Hello",
    targets: [
        .executableTarget(name: "Hello"),
        .executableTarget(name: "Helper"),
        .target(name: "Lib"),
    ]
)
"#,
    )
    .unwrap();
    assert_eq!(
        toolchain::swift_products(dir.path()).unwrap(),
        vec!["Hello".to_owned(), "Helper".to_owned()]
    );
}

#[test]
fn build_arguments_select_the_sdk_and_configuration() {
    let args = toolchain::build_args(
        Path::new("."),
        "arm64-apple-ios",
        toolchain::Configuration::Release,
        &["--xflags".to_owned(), "-w".to_owned()],
    );
    let joined = args.join(" ");
    assert!(joined.contains("--swift-sdk arm64-apple-ios"), "{joined}");
    assert!(joined.contains("--configuration release"), "{joined}");
    assert!(joined.ends_with("--xflags -w"), "{joined}");

    // Before the first build there is no .build directory to search.
    let empty = tempfile::tempdir().unwrap();
    assert!(toolchain::binary_path(
        empty.path(),
        "arm64-apple-ios",
        toolchain::Configuration::Debug,
        "Hello"
    )
    .is_err());
}

#[test]
fn paths_can_be_redirected_for_tests() {
    // The device-facing paths all honour an override, which is what makes the
    // pairing tests runnable unprivileged.
    let dir = tempfile::tempdir().unwrap();
    std::env::set_var("XTOOL_LOCKDOWN_DIR", dir.path());
    assert_eq!(xkit::paths::lockdown_dir(), dir.path().to_path_buf());
    std::env::set_var("XTOOL_USBMUXD_SOCKET", "/tmp/fake-usbmuxd");
    let socket: PathBuf = xkit::paths::usbmuxd_socket();
    assert_eq!(socket, PathBuf::from("/tmp/fake-usbmuxd"));
}

// ---------- iOS project layout --------------------------------------------

/// An xtool project declares its app as a *library* product, because SwiftPM has
/// no iOS app product type. Which product is the app, and the deployment target
/// it is built for, both come out of the manifest.
#[test]
fn the_app_and_its_deployment_target_come_from_the_manifest() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("Package.swift"),
        r#"// swift-tools-version: 6.0
import PackageDescription
let package = Package(
    name: "Hello",
    platforms: [
        .iOS(.v17),
        .macOS(.v14),
    ],
    products: [
        .library(
            name: "Hello",
            targets: ["Hello"]
        ),
    ],
    targets: [
        .target(
            name: "Hello"
        ),
    ]
)
"#,
    )
    .unwrap();

    assert_eq!(
        toolchain::swift_library_products(dir.path()).unwrap(),
        vec!["Hello".to_owned()]
    );
    assert!(
        toolchain::swift_executables(dir.path()).unwrap().is_empty(),
        "a plain .target is not an executable"
    );
    assert_eq!(
        toolchain::swift_products(dir.path()).unwrap(),
        vec!["Hello".to_owned()],
        "the library product is the app"
    );
    assert_eq!(
        toolchain::swift_deployment_target(dir.path()).unwrap(),
        "17.0"
    );
    assert!(toolchain::has_manifest(dir.path()));

    // The quoted spelling carries a minor version.
    std::fs::write(
        dir.path().join("Package.swift"),
        r#"let package = Package(platforms: [.iOS("18.2")])"#,
    )
    .unwrap();
    assert_eq!(
        toolchain::swift_deployment_target(dir.path()).unwrap(),
        "18.2"
    );

    // Nothing declared: the default, not a failure.
    std::fs::write(
        dir.path().join("Package.swift"),
        "let package = Package(name: \"Hello\")",
    )
    .unwrap();
    assert_eq!(
        toolchain::swift_deployment_target(dir.path()).unwrap(),
        xkit::pack::MIN_OS_VERSION
    );

    // Version-specific manifests are manifests too.
    let versioned = tempfile::tempdir().unwrap();
    std::fs::write(versioned.path().join("Package@swift-6.1.swift"), "// v6.1").unwrap();
    assert!(
        toolchain::has_manifest(versioned.path()),
        "Package@swift-6.1.swift counts"
    );
    assert!(!toolchain::has_manifest(&versioned.path().join("nowhere")));
}

/// The executable that carries a library product onto the device is generated:
/// a throwaway package that depends on the project by path.
#[test]
fn the_builder_package_gives_the_library_an_executable() {
    let dir = tempfile::tempdir().unwrap();
    let builder = pack::Builder::generate(dir.path(), "Hello", "17.0").unwrap();

    assert_eq!(builder.target, "Hello-App");
    assert!(
        builder.dir.ends_with("xtool/.xtool-tmp"),
        "{:?}",
        builder.dir
    );
    let manifest = std::fs::read_to_string(builder.dir.join("Package.swift")).unwrap();
    assert!(manifest.contains("name: \"Hello-Builder\""), "{manifest}");
    assert!(
        manifest.contains(r#".package(name: "RootPackage", path: "../..")"#),
        "the app is pulled in from the project: {manifest}"
    );
    assert!(manifest.contains(r#"name: "Hello-App""#), "{manifest}");
    assert!(
        manifest.contains(r#".product(name: "Hello", package: "RootPackage")"#),
        "{manifest}"
    );
    assert!(manifest.contains(r#".iOS("17.0")"#), "{manifest}");
    assert!(
        manifest.contains("@executable_path/Frameworks"),
        "frameworks are looked up next to the executable: {manifest}"
    );
    assert!(
        std::fs::read_to_string(builder.dir.join("Sources/Hello-App/stub.c"))
            .unwrap()
            .contains("__attribute__((weak)) int main"),
        "the binary carries a weak main, so the launcher links and an app's own @main wins"
    );
    assert!(
        builder.dir.join("Sources/Hello-App/stub.c").is_file(),
        "SwiftPM refuses a target with no sources; an empty C file is the filler"
    );

    // Regenerating replaces the package instead of nesting another one.
    pack::Builder::generate(dir.path(), "Hello", "18.0").unwrap();
    let manifest = std::fs::read_to_string(builder.dir.join("Package.swift")).unwrap();
    assert!(manifest.contains(r#".iOS("18.0")"#), "{manifest}");
}

// ---------- editor integration --------------------------------------------

/// sourcekit-lsp learns the iOS build settings from one of two files, picked by
/// toolchain version. xtool writes the one it needs and retires the other.
#[test]
fn the_editor_finds_the_build_server() {
    // Swift 6.4+: the editor launches `xtool dev build-server`.
    let dir = tempfile::tempdir().unwrap();
    let written = lsp::ensure(dir.path(), "arm64-apple-ios", true, false).unwrap();
    assert_eq!(written, Some(dir.path().join(lsp::BSP_PATH)));
    let bsp = std::fs::read_to_string(dir.path().join(lsp::BSP_PATH)).unwrap();
    assert!(bsp.contains(r#""bspVersion": "2.2.0""#), "{bsp}");
    assert!(bsp.contains(r#""dev", "build-server""#), "{bsp}");

    // An existing file is the user's, and is left exactly as it is.
    std::fs::write(dir.path().join(lsp::BSP_PATH), "mine").unwrap();
    assert!(lsp::ensure(dir.path(), "arm64-apple-ios", true, false)
        .unwrap()
        .is_none());
    assert_eq!(
        std::fs::read_to_string(dir.path().join(lsp::BSP_PATH)).unwrap(),
        "mine"
    );

    // The other generation's config is retired — but only if xtool wrote it.
    let ours = tempfile::tempdir().unwrap();
    write_nested(&ours, lsp::LSP_PATH, &lsp::lsp_text("arm64-apple-ios"));
    lsp::ensure(ours.path(), "arm64-apple-ios", true, false).unwrap();
    assert!(
        !ours.path().join(lsp::LSP_PATH).exists(),
        "xtool's own legacy config is removed"
    );

    let theirs = tempfile::tempdir().unwrap();
    write_nested(&theirs, lsp::LSP_PATH, r#"{"hand":"written"}"#);
    lsp::ensure(theirs.path(), "arm64-apple-ios", true, false).unwrap();
    assert!(
        theirs.path().join(lsp::LSP_PATH).exists(),
        "a config the user wrote is not touched"
    );

    // Older toolchains name the Swift SDK instead.
    let legacy = tempfile::tempdir().unwrap();
    lsp::ensure(legacy.path(), "arm64-apple-ios", false, false).unwrap();
    let config = std::fs::read_to_string(legacy.path().join(lsp::LSP_PATH)).unwrap();
    assert!(
        config.contains(r#""swiftSDK": "arm64-apple-ios""#),
        "{config}"
    );
    assert!(!legacy.path().join(lsp::BSP_PATH).exists());

    // skipLSP writes nothing at all.
    let skipped = tempfile::tempdir().unwrap();
    assert!(lsp::ensure(skipped.path(), "arm64-apple-ios", true, true)
        .unwrap()
        .is_none());
    assert_eq!(std::fs::read_dir(skipped.path()).unwrap().count(), 0);
}

/// Write a config file that lives in a directory, which `fs::write` will not
/// create for you.
fn write_nested(dir: &tempfile::TempDir, path: &str, text: &str) {
    let full = dir.path().join(path);
    std::fs::create_dir_all(full.parent().unwrap()).unwrap();
    std::fs::write(full, text).unwrap();
}

#[test]
fn xtool_yml_can_skip_the_editor_config() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("xtool.yml"),
        "version: 1\nbundleID: com.example.Hello\nskipLSP: true\n",
    )
    .unwrap();
    let schema = pack::PackSchema::load(&dir.path().join("xtool.yml")).unwrap();
    assert_eq!(schema.skip_lsp, Some(true));
    assert_eq!(schema.bundle_id().as_deref(), Some("com.example.Hello"));
}

// ---------- SwiftPM products that ship inside the app --------------------

fn base_names(paths: &[PathBuf]) -> Vec<String> {
    paths
        .iter()
        .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
        .collect()
}

#[test]
fn build_products_separate_bundles_dylibs_and_dynamic_frameworks() {
    let dir = tempfile::tempdir().unwrap();
    let build = dir.path().join("debug");
    std::fs::create_dir_all(build.join("Hello_Hello.bundle")).unwrap();
    std::fs::write(build.join("Hello_Hello.bundle/Info.plist"), b"<plist/>").unwrap();
    std::fs::write(build.join("libKit.dylib"), b"\xcf\xfa\xed\xfe dylib").unwrap();
    std::fs::write(build.join("libAndroid.so"), b"\xcf\xfa\xed\xfe dylib").unwrap();
    std::fs::create_dir_all(build.join("Kit.framework")).unwrap();
    std::fs::write(build.join("Kit.framework/Kit"), b"\xcf\xfa\xed\xfe dylib").unwrap();
    // A framework whose binary is a static archive is already linked into the
    // executable, and iOS refuses to load one from Frameworks/.
    std::fs::create_dir_all(build.join("Static.framework")).unwrap();
    std::fs::write(build.join("Static.framework/Static"), b"!<arch> archive").unwrap();
    std::fs::write(build.join("Hello"), b"\xcf\xfa\xed\xfe main").unwrap();

    let products = pack::swift_build_products(&build).unwrap();
    assert_eq!(base_names(&products.bundles), ["Hello_Hello.bundle"]);
    assert_eq!(
        base_names(&products.frameworks),
        ["Kit.framework", "libAndroid.so", "libKit.dylib"]
    );
}

#[test]
fn frameworks_are_packaged_into_the_frameworks_directory() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let binary = root.join("Hello");
    std::fs::write(&binary, b"\xcf\xfa\xed\xfe fake mach-o").unwrap();
    let dylib = root.join("libKit.dylib");
    std::fs::write(&dylib, b"\xcf\xfa\xed\xfe dylib").unwrap();
    let framework = root.join("Kit.framework");
    std::fs::create_dir_all(&framework).unwrap();
    std::fs::write(framework.join("Kit"), b"\xcf\xfa\xed\xfe dylib").unwrap();

    let info = AppInfo {
        bundle_id: "com.example.Hello",
        name: "Hello",
        executable: "Hello",
        version: "1.0",
        build: "1",
        min_os: "16.0",
        icon: None,
        info_path: None,
    };
    let app = pack::assemble_app(
        &root.join("out"),
        "Hello",
        &binary,
        &info,
        &[],
        &[],
        &[dylib, framework],
    )
    .unwrap();

    assert!(app.dir.join("Frameworks/libKit.dylib").is_file());
    assert!(
        app.dir.join("Frameworks/Kit.framework/Kit").is_file(),
        "a framework bundle is copied with its directory"
    );
}

// ---------- installing a bundle that was built elsewhere ------------------

#[test]
fn an_app_directory_installs_like_an_ipa() {
    // `xtool install` takes a built .app directly, so a bundle directory on
    // disk has to zip to the same Payload layout a built one does.
    let dir = tempfile::tempdir().unwrap();
    let app = dir.path().join("Hello.app");
    std::fs::create_dir_all(&app).unwrap();
    std::fs::write(app.join("Info.plist"), b"<plist/>").unwrap();

    let ipa = dir.path().join("Hello.ipa");
    pack::write_ipa_at(&app, &ipa).unwrap();
    let names = zip_names(&ipa);
    assert!(
        names.contains(&"Payload/Hello.app/Info.plist".to_owned()),
        "{names:?}"
    );
}

// ---------- Mach-O code signatures ---------------------------------------

fn sha256(bytes: &[u8]) -> Vec<u8> {
    use openssl::hash::{hash, MessageDigest};
    hash(MessageDigest::sha256(), bytes).unwrap().to_vec()
}

/// A 64-bit Mach-O with a page-zero segment, a `__TEXT` segment carrying one
/// section, an empty `__LINKEDIT` covering the end of the file, and an empty
/// `LC_SYMTAB` — everything a signature has to keep consistent.
fn synthetic_binary(len: usize) -> Vec<u8> {
    const SEGMENT: usize = 72;
    const SECTION: usize = 80;
    const SYMTAB: usize = 24;
    let sizeofcmds = (2 * SEGMENT + SEGMENT + SECTION + SYMTAB) as u32;

    fn put32(out: &mut [u8], at: usize, value: u32) {
        out[at..at + 4].copy_from_slice(&value.to_le_bytes());
    }
    fn put64(out: &mut [u8], at: usize, value: u64) {
        out[at..at + 8].copy_from_slice(&value.to_le_bytes());
    }
    fn name(out: &mut [u8], at: usize, text: &str) {
        out[at..at + text.len()].copy_from_slice(text.as_bytes());
    }

    let mut out = vec![0u8; len];
    put32(&mut out, 0, 0xfeed_facf); // MH_MAGIC_64
    put32(&mut out, 4, 0x0100_000c); // arm64
    put32(&mut out, 8, 0x0000_000c); // arm64e
    put32(&mut out, 12, 2); // MH_EXECUTE
    put32(&mut out, 16, 4); // ncmds
    put32(&mut out, 20, sizeofcmds);

    let mut at = 32;
    // __PAGEZERO: no file content.
    put32(&mut out, at, 0x19); // LC_SEGMENT_64
    put32(&mut out, at + 4, SEGMENT as u32);
    name(&mut out, at + 8, "__PAGEZERO");
    put64(&mut out, at + 32, 0x1_0000_0000); // vmsize
    at += SEGMENT;

    // __TEXT covers the whole file, with one section pointing at real bytes.
    put32(&mut out, at, 0x19);
    put32(&mut out, at + 4, (SEGMENT + SECTION) as u32);
    name(&mut out, at + 8, "__TEXT");
    put64(&mut out, at + 24, 0x1_0000_0000); // vmaddr
    put64(&mut out, at + 32, 0x4000); // vmsize
    put64(&mut out, at + 40, 0); // fileoff
    put64(&mut out, at + 48, len as u64); // filesize
    put32(&mut out, at + 64, 1); // nsects
    let section = at + SEGMENT;
    name(&mut out, section, "__text");
    name(&mut out, section + 16, "__TEXT");
    put64(&mut out, section + 32, 0x1_0000_1000); // addr
    put64(&mut out, section + 40, 64); // size
    put32(&mut out, section + 48, 0x1000); // offset
    at += SEGMENT + SECTION;

    // __LINKEDIT starts where the file does; the signer grows it to cover the
    // signature it appends.
    put32(&mut out, at, 0x19);
    put32(&mut out, at + 4, SEGMENT as u32);
    name(&mut out, at + 8, "__LINKEDIT");
    put64(&mut out, at + 24, 0x1_0004_0000); // vmaddr
    put64(&mut out, at + 32, 0x4000); // vmsize
    put64(&mut out, at + 40, len as u64); // fileoff
    at += SEGMENT;

    put32(&mut out, at, 0x2); // LC_SYMTAB
    put32(&mut out, at + 4, SYMTAB as u32);
    out
}

/// A code-signing blob: magic, big-endian length, payload. Special slots hash
/// the whole blob, header included.
fn cs_blob(magic: u32, payload: &[u8]) -> Vec<u8> {
    let mut out = magic.to_be_bytes().to_vec();
    out.extend_from_slice(&((8 + payload.len()) as u32).to_be_bytes());
    out.extend_from_slice(payload);
    out
}

fn entitlements_xml(bundle_id: &str) -> Vec<u8> {
    let dict = plistx::dict_with(|d| {
        d.insert(
            "application-identifier".into(),
            Value::from(format!("TEAMID1234.{bundle_id}")),
        );
        d.insert("get-task-allow".into(), Value::from(true));
    });
    plistx::encode_xml(&dict).unwrap()
}

/// The identifier, team and CMS presence a signed binary on disk carries.
fn signature_of_file(path: &Path) -> (String, Option<String>, bool) {
    let bytes = std::fs::read(path).unwrap();
    let signature = macho::signature_of(&bytes).expect("the binary is signed");
    let blobs = macho::blobs(signature).unwrap();
    let directory = blobs
        .iter()
        .find(|(kind, _)| *kind == 0)
        .map(|(_, blob)| *blob)
        .expect("a code directory");
    let cd = macho::code_directory(directory).unwrap();
    (
        cd.identifier.to_owned(),
        cd.team_id.map(str::to_owned),
        blobs.iter().any(|(kind, _)| *kind == 0x10000),
    )
}

#[test]
fn ad_hoc_signing_hashes_the_bytes_that_are_on_disk() {
    let mut image = synthetic_binary(0x4400);
    let entitlements = entitlements_xml("com.example.app");
    macho::sign_bytes(
        &mut image,
        &macho::Signing {
            identifier: "com.example.app",
            team_id: Some("TEAMID1234"),
            entitlements: Some(&entitlements),
            identity: None,
            page_size: 0,
            ..Default::default()
        },
    )
    .unwrap();

    assert_eq!(sign::check_signed(&image), Some(true));
    let signature = macho::signature_of(&image).unwrap();
    let blobs = macho::blobs(signature).unwrap();
    let slots: Vec<u32> = blobs.iter().map(|(kind, _)| *kind).collect();
    // Code directory, requirements and both entitlement encodings; no CMS.
    assert_eq!(slots, [0, 2, 5, 7]);

    let cd = macho::code_directory(blobs[0].1).unwrap();
    assert_eq!(cd.identifier, "com.example.app");
    assert_eq!(cd.team_id, Some("TEAMID1234"));
    assert_eq!(cd.hash_type, 2); // SHA-256
    assert_eq!(cd.hash_size, 32);
    assert_eq!(1u64 << cd.page_size, 16 * 1024);
    assert_eq!(cd.code_limit as usize + signature.len(), image.len());
    assert_eq!(cd.n_code_slots, 2); // 0x4410 of code, 16 KiB pages
    assert_eq!(cd.flags & 0x200, 0x200); // CS_KILL
    assert_eq!(cd.flags & 0x2, 0x2); // CS_ADHOC

    // Every page hash must describe the bytes that are really in the file.
    let page = 1usize << cd.page_size;
    let limit = cd.code_limit as usize;
    for index in 0..cd.n_code_slots as usize {
        let from = index * page;
        let to = ((index + 1) * page).min(limit);
        let at = index * 32;
        assert_eq!(
            &cd.page_hashes[at..at + 32],
            sha256(&image[from..to]).as_slice(),
            "page {index}"
        );
    }
    // Slot -5 is the entitlements digest, and the kernel compares it against
    // the entitlements blob. Slots run backwards from the page hashes, so the
    // lowest slot is the first entry in memory.
    assert_eq!(
        &cd.special_hashes[2 * 32..3 * 32],
        sha256(&cs_blob(0xfade_7171, &entitlements)).as_slice()
    );
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("AdHoc"), &image).unwrap();
    assert!(
        !sign::is_signed(dir.path(), "AdHoc").unwrap(),
        "ad-hoc signatures cannot authorize device installation"
    );
}

#[test]
fn signing_keeps_load_command_offsets_consistent() {
    // Adding a signature uses existing header padding. Segment/section file
    // offsets must retain their original relation to virtual addresses.
    let mut image = synthetic_binary(0x4400);
    let before = image.clone();
    macho::sign_bytes(
        &mut image,
        &macho::Signing {
            identifier: "com.example.app",
            team_id: None,
            entitlements: None,
            identity: None,
            page_size: 0,
            ..Default::default()
        },
    )
    .unwrap();

    let offset = |bytes: &[u8], segment: &str, field: usize| -> u64 {
        let mut at = 32usize;
        let ncmds = u32::from_le_bytes(bytes[16..20].try_into().unwrap()) as usize;
        for _ in 0..ncmds {
            let cmd = u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap());
            let size = u32::from_le_bytes(bytes[at + 4..at + 8].try_into().unwrap()) as usize;
            let segname = String::from_utf8_lossy(&bytes[at + 8..at + 24])
                .trim_matches('\0')
                .to_owned();
            if cmd == 0x19 && segname == segment {
                return u64::from_le_bytes(bytes[at + field..at + field + 8].try_into().unwrap());
            }
            at += size;
        }
        panic!("no {segment} segment");
    };

    assert_eq!(u32::from_le_bytes(image[16..20].try_into().unwrap()), 5);
    assert_eq!(u32::from_le_bytes(image[20..24].try_into().unwrap()), 336);
    assert_eq!(
        offset(&image, "__LINKEDIT", 40),
        offset(&before, "__LINKEDIT", 40),
        "the linkedit file offset stays aligned"
    );
    let linkedit_end = offset(&image, "__LINKEDIT", 40) + offset(&image, "__LINKEDIT", 48);
    assert_eq!(
        linkedit_end as usize,
        image.len(),
        "linkedit covers the signature"
    );
    let section_offset = u32::from_le_bytes(
        image[32 + 72 + 72 + 48..32 + 72 + 72 + 52]
            .try_into()
            .unwrap(),
    );
    assert_eq!(section_offset, 0x1000, "the section offset is preserved");
    assert_eq!(&image[0x1000..0x1040], &before[0x1000..0x1040]);
    assert!(offset(&image, "__LINKEDIT", 32) >= offset(&image, "__LINKEDIT", 48));
}

#[test]
fn signing_with_an_identity_attaches_a_cms_signature_over_the_code_directory() {
    use openssl::pkcs7::{Pkcs7, Pkcs7Flags};
    use openssl::stack::Stack;
    use openssl::x509::store::X509StoreBuilder;
    use openssl::x509::X509;

    let (cert_pem, key_pem) = self_signed_identity();
    let certificate = Certificate::from_pem(&cert_pem).unwrap();
    let entitlements = entitlements_xml("com.example.app");
    let mut image = synthetic_binary(0x2000);
    macho::sign_bytes(
        &mut image,
        &macho::Signing {
            identifier: "com.example.app",
            team_id: Some("TEAMID1234"),
            entitlements: Some(&entitlements),
            identity: Some((certificate.der(), &key_pem)),
            page_size: 0,
            ..Default::default()
        },
    )
    .unwrap();

    let signature = macho::signature_of(&image).unwrap();
    let blobs = macho::blobs(signature).unwrap();
    let slots: Vec<u32> = blobs.iter().map(|(kind, _)| *kind).collect();
    assert_eq!(slots, [0, 2, 5, 7, 0x10000]);

    let cms_blob = blobs
        .iter()
        .find(|(kind, _)| *kind == 0x10000)
        .map(|(_, blob)| *blob)
        .unwrap();
    assert_eq!(
        u32::from_be_bytes(cms_blob[..4].try_into().unwrap()),
        0xfade_0b01
    );
    let der = &cms_blob[8..];
    // The outer CMS ContentInfo is signedData; its detached inner content is data.
    let signed_data: [u8; 9] = [0x2A, 0x86, 0x48, 0x86, 0xF7, 0x0D, 0x01, 0x07, 0x02];
    assert!(
        der.windows(9).any(|w| w == signed_data),
        "outer ContentInfo is not signedData"
    );

    // The signature is detached and covers the code directory blob's bytes.
    let pkcs7 = Pkcs7::from_der(der).unwrap();
    let mut store = X509StoreBuilder::new().unwrap();
    store
        .add_cert(X509::from_pem(cert_pem.as_bytes()).unwrap())
        .unwrap();
    pkcs7
        .verify(
            &Stack::new().unwrap(),
            &store.build(),
            Some(blobs[0].1),
            None,
            Pkcs7Flags::NOCRL,
        )
        .expect("the code directory verifies against the signing certificate");
}

/// A `.mobileprovision` signed by the test certificate, with the fields profile
/// selection and entitlement derivation read.
fn test_profile(cert_der: &[u8], key_pem: &str) -> Vec<u8> {
    use openssl::cms::{CMSOptions, CmsContentInfo};
    use openssl::pkey::PKey;
    use openssl::stack::StackRef;
    use openssl::x509::X509;
    use plist::Date;
    use std::time::{Duration, UNIX_EPOCH};

    let payload = plistx::dict_with(|d| {
        d.insert(
            "Name".into(),
            Value::from("XTool Development com.example.app"),
        );
        d.insert(
            "UUID".into(),
            Value::from("11111111-2222-3333-4444-555555555555"),
        );
        d.insert(
            "TeamIdentifier".into(),
            Value::Array(vec![Value::from("TEAMID1234")]),
        );
        d.insert("AppIdentifierPrefix".into(), Value::from("TEAMID1234."));
        d.insert(
            "ProvisionedDevices".into(),
            Value::Array(vec![Value::from(UDID)]),
        );
        d.insert(
            "DeveloperCertificates".into(),
            Value::Array(vec![Value::Data(cert_der.to_vec())]),
        );
        d.insert(
            "CreationDate".into(),
            Value::from(Date::from(UNIX_EPOCH + Duration::from_secs(1_700_000_000))),
        );
        d.insert(
            "ExpirationDate".into(),
            Value::from(Date::from(UNIX_EPOCH + Duration::from_secs(4_000_000_000))),
        );
        d.insert(
            "Entitlements".into(),
            plistx::dict_with(|e| {
                e.insert(
                    "application-identifier".into(),
                    Value::from("TEAMID1234.com.example.app"),
                );
                e.insert("get-task-allow".into(), Value::from(true));
                e.insert(
                    "com.apple.developer.team-identifier".into(),
                    Value::from("TEAMID1234"),
                );
                // Every development profile grants the team's keychain.
                e.insert(
                    "keychain-access-groups".into(),
                    Value::Array(vec![Value::from("TEAMID1234.*")]),
                );
                // The group provisioning registered for `group.com.example.shared`.
                e.insert(
                    "com.apple.security.application-groups".into(),
                    Value::Array(vec![Value::from("group.XTL-TEAMID1234.com.example.shared")]),
                );
            }),
        );
    });
    let binary = plistx::encode_binary(&payload).unwrap();
    let cert = X509::from_der(cert_der).unwrap();
    let key = PKey::private_key_from_pem(key_pem.as_bytes()).unwrap();
    let cms = CmsContentInfo::sign(
        Some(&cert),
        Some(&key),
        None::<&StackRef<X509>>,
        Some(&binary),
        CMSOptions::BINARY,
    )
    .unwrap();
    cms.to_der().unwrap()
}

/// A bundle directory: an Info.plist and a synthetic executable.
fn write_bundle(dir: &Path, bundle_id: &str, executable: &str) {
    std::fs::create_dir_all(dir).unwrap();
    let plist = plistx::dict_with(|d| {
        d.insert("CFBundleIdentifier".into(), Value::from(bundle_id));
        d.insert("CFBundleExecutable".into(), Value::from(executable));
    });
    std::fs::write(dir.join("Info.plist"), plistx::encode_xml(&plist).unwrap()).unwrap();
    std::fs::write(dir.join(executable), synthetic_binary(0x2000)).unwrap();
}

#[test]
fn signing_selection_requires_the_actual_target_device() {
    let (cert_pem, key_pem) = self_signed_identity();
    let certificate = Certificate::from_pem(&cert_pem).unwrap();
    let profile = Mobileprovision::from_der(&test_profile(certificate.der(), &key_pem)).unwrap();
    let identities = [sign::Identity {
        team_id: "TEAMID1234".into(),
        certificate,
        key_pem,
    }];
    assert!(sign::select(
        "com.example.app",
        Some(UDID),
        &[Mobileprovision::from_der(profile.der()).unwrap()],
        &identities
    )
    .is_ok());
    assert!(sign::select(
        "com.example.app",
        Some("another-device"),
        &[profile],
        &identities
    )
    .is_err());
}

#[test]
fn signing_a_bundle_signs_nested_code_under_the_right_identifier() {
    let (cert_pem, key_pem) = self_signed_identity();
    let certificate = Certificate::from_pem(&cert_pem).unwrap();
    let profile = Mobileprovision::from_der(&test_profile(certificate.der(), &key_pem)).unwrap();
    assert!(profile.name_matches_bundle("com.example.app"));

    let dir = tempfile::tempdir().unwrap();
    let app = dir.path().join("Hello.app");
    write_bundle(&app, "com.example.app", "Hello");
    std::fs::write(app.join("resource.txt"), b"sealed resource").unwrap();
    let appex = app.join("PlugIns/Editor.appex");
    write_bundle(&appex, "com.example.app.editor", "Editor");
    let framework = app.join("Frameworks/Kit.framework");
    write_bundle(&framework, "com.example.kit", "Kit");
    let dylib = app.join("Frameworks/libswiftCore.dylib");
    std::fs::write(&dylib, synthetic_binary(0x2000)).unwrap();

    let selection = sign::Selection {
        profile,
        identity: sign::Identity {
            team_id: "TEAMID1234".to_owned(),
            certificate,
            key_pem,
        },
    };
    sign::sign_app(&app, &selection, true).unwrap();

    let image = std::fs::read(app.join("Hello")).unwrap();
    let blobs = macho::blobs(macho::signature_of(&image).unwrap()).unwrap();
    let cd = macho::code_directory(blobs[0].1).unwrap();
    for (slot, file) in [(1, "Info.plist"), (3, "_CodeSignature/CodeResources")] {
        let offset = (cd.n_special_slots as usize - slot) * usize::from(cd.hash_size);
        assert_eq!(
            &cd.special_hashes[offset..offset + 32],
            sha256(&std::fs::read(app.join(file)).unwrap()).as_slice()
        );
    }
    let resources = Value::from_file(app.join("_CodeSignature/CodeResources")).unwrap();
    let resource_hash = resources
        .as_dictionary()
        .unwrap()
        .get("files2")
        .unwrap()
        .as_dictionary()
        .unwrap()
        .get("resource.txt")
        .unwrap()
        .as_dictionary()
        .unwrap()
        .get("hash2")
        .unwrap()
        .as_data()
        .unwrap();
    assert_eq!(resource_hash, sha256(b"sealed resource"));

    // The profile and the entitlements file describe the signature, so they
    // describe the one that is now on disk.
    assert_eq!(
        std::fs::read(app.join("embedded.mobileprovision")).unwrap(),
        selection.profile.der()
    );
    let entitlements = std::fs::read_to_string(app.join("Hello.entitlements")).unwrap();
    assert!(
        entitlements.contains("TEAMID1234.com.example.app"),
        "{entitlements}"
    );

    let binaries = [
        app.join("Hello"),
        appex.join("Editor"),
        framework.join("Kit"),
        dylib.clone(),
    ];
    let identifiers: Vec<String> = binaries.iter().map(|p| signature_of_file(p).0).collect();
    assert_eq!(
        identifiers,
        [
            "com.example.app".to_owned(),
            "com.example.app.editor".to_owned(),
            "com.example.kit".to_owned(),
            // A loose dylib signs as a path inside its container.
            "com.example.app/Frameworks/libswiftCore.dylib".to_owned(),
        ]
    );
    for path in &binaries {
        let (_, team, cms) = signature_of_file(path);
        assert_eq!(team.as_deref(), Some("TEAMID1234"), "{}", path.display());
        assert!(cms, "{} is signed with the identity", path.display());
    }
    // Detection goes through the same load-command scan the CLI uses.
    for (dir, name) in [(&app, "Hello"), (&appex, "Editor"), (&framework, "Kit")] {
        assert!(sign::is_signed(dir, name).unwrap(), "{name} is signed");
    }
}

// ---------- app extensions -------------------------------------------------

#[test]
fn an_app_extension_becomes_a_plug_in_under_the_app_id() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let binary = root.join("Hello");
    std::fs::write(&binary, b"\xcf\xfa\xed\xfe fake mach-o").unwrap();

    // The project's own plist: keys it sets have to survive assembly.
    let info_path = root.join("Editor-Info.plist");
    let mut d = plist::Dictionary::new();
    d.insert("CFBundleExecutable".into(), Value::from("EditorProcess"));
    d.insert("CFBundleDisplayName".into(), Value::from("Editor"));
    plist::Value::Dictionary(d).to_file_xml(&info_path).unwrap();
    let entitlements = root.join("Editor.entitlements");
    std::fs::write(&entitlements, entitlements_xml("com.example.Hello.Editor")).unwrap();

    let extension = pack::Extension {
        product: "Editor".to_owned(),
        bundle_id: None,
        info_path: info_path.to_string_lossy().into_owned(),
        resources: None,
        entitlements_path: Some(entitlements.to_string_lossy().into_owned()),
    };
    let appex = pack::assemble_extension(
        &root.join("ext"),
        "com.example.Hello",
        &extension,
        &binary,
        "17.0",
        "7",
    )
    .unwrap();
    assert_eq!(
        appex.bundle_id, "com.example.Hello.Editor",
        "an extension id sits under the app's"
    );

    let plist = plist::Value::from_file(appex.dir.join("Info.plist")).unwrap();
    let d = plist.as_dictionary().unwrap();
    assert_eq!(
        d.str("CFBundleIdentifier"),
        Some("com.example.Hello.Editor")
    );
    assert_eq!(
        d.str("CFBundleExecutable"),
        Some("EditorProcess"),
        "the project's own executable name is kept"
    );
    assert_eq!(
        d.str("CFBundleDisplayName"),
        Some("Editor"),
        "keys the project set survive"
    );
    assert_eq!(d.str("DTPlatformName"), Some("iphoneos"));
    assert_eq!(d.str("CFBundleVersion"), Some("7"));
    assert_eq!(
        d.get("LSRequiresIPhoneOS").and_then(|v| v.as_boolean()),
        Some(true)
    );
    assert!(
        appex.dir.join("EditorProcess").is_file(),
        "the binary is named as Info.plist says"
    );
    assert!(
        appex.dir.join("EditorProcess.entitlements").is_file(),
        "signing reads the entitlements from the bundle"
    );

    let info = AppInfo {
        bundle_id: "com.example.Hello",
        name: "Hello",
        executable: "Hello",
        version: "1.0",
        build: "7",
        min_os: "17.0",
        icon: None,
        info_path: None,
    };
    let app = pack::assemble_app(
        &root.join("out"),
        "Hello",
        &binary,
        &info,
        &[],
        &[("Editor.appex".to_owned(), appex.dir.clone())],
        &[],
    )
    .unwrap();
    assert!(app.dir.join("PlugIns/Editor.appex/EditorProcess").is_file());
    assert!(app.dir.join("PlugIns/Editor.appex/Info.plist").is_file());
}

#[test]
fn a_bundle_with_its_own_entitlements_file_is_signed_with_them() {
    let dir = tempfile::tempdir().unwrap();
    let app = dir.path().join("Hello.app");
    write_bundle(&app, "com.example.Hello", "Hello");
    // A keychain group for another team, a get-task-allow that is wrong for a
    // debug build, and a grant the profile leaves out - iSH's fonts - which
    // iOS would refuse to install: signing fixes the first two and drops the
    // third.
    std::fs::write(
        app.join("Hello.entitlements"),
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>keychain-access-groups</key><array><string>OLDTEAM.shared</string></array>
<key>get-task-allow</key><false/>
<key>com.apple.developer.user-fonts</key><array><string>app-usage</string></array>
</dict></plist>"#,
    )
    .unwrap();

    let (cert_pem, key_pem) = self_signed_identity();
    let certificate = Certificate::from_pem(&cert_pem).unwrap();
    let profile = Mobileprovision::from_der(&test_profile(certificate.der(), &key_pem)).unwrap();
    let selection = sign::Selection {
        profile,
        identity: sign::Identity {
            team_id: "TEAMID1234".to_owned(),
            certificate,
            key_pem,
        },
    };
    sign::sign_app(&app, &selection, true).unwrap();

    // The entitlements that were signed are the ones written next to the binary.
    // Slot -5 hashes the whole embedded blob: magic, big-endian length, payload.
    let on_disk = std::fs::read(app.join("Hello.entitlements")).unwrap();
    let signed = std::fs::read(app.join("Hello")).unwrap();
    let signature = macho::signature_of(&signed).unwrap();
    let blobs = macho::blobs(signature).unwrap();
    let cd = macho::code_directory(blobs[0].1).unwrap();
    let digest = sha256(&cs_blob(0xfade_7171, &on_disk));
    assert_eq!(
        &cd.special_hashes[2 * usize::from(cd.hash_size)..3 * usize::from(cd.hash_size)],
        digest.as_slice(),
        "slot -5 is the SHA-256 of the entitlements blob on disk"
    );

    let xml = String::from_utf8(on_disk).unwrap();
    assert!(
        xml.contains("keychain-access-groups"),
        "the file's grants survive: {xml}"
    );
    assert!(
        xml.contains("<string>TEAMID1234.com.example.Hello</string>"),
        "the App ID is retargeted to the team: {xml}"
    );
    let mut cursor = std::io::Cursor::new(xml.as_bytes());
    let dict = plist::Value::from_reader(&mut cursor)
        .unwrap()
        .into_dictionary()
        .unwrap();
    assert_eq!(
        dict.get("get-task-allow").and_then(|v| v.as_boolean()),
        Some(true),
        "a debug build is debuggable whatever the file says"
    );
    assert!(
        !dict.contains_key("com.apple.developer.user-fonts"),
        "a grant the profile leaves out is not signed: {xml}"
    );
}

/// A bundle that names its app group as the project does is signed with the
/// group provisioning issued for it, which is the one its profile grants, and
/// its Info.plist - a File Provider's document group - names that group too.
/// A group the profile does not grant is left out of the signature.
#[test]
fn an_app_group_is_signed_as_the_group_provisioning_issued() {
    let dir = tempfile::tempdir().unwrap();
    let app = dir.path().join("Hello.app");
    write_bundle(&app, "com.example.Hello", "Hello");
    let mut info = plist::Value::from_file(app.join("Info.plist"))
        .unwrap()
        .into_dictionary()
        .unwrap();
    info.insert(
        "NSExtension".into(),
        plistx::dict_with(|d| {
            d.insert(
                "NSExtensionFileProviderDocumentGroup".into(),
                Value::from("group.com.example.shared"),
            );
        }),
    );
    plist::Value::Dictionary(info)
        .to_file_xml(app.join("Info.plist"))
        .unwrap();
    std::fs::write(
        app.join("Hello.entitlements"),
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>com.apple.security.application-groups</key>
<array><string>group.com.example.shared</string><string>group.com.example.other</string></array>
</dict></plist>"#,
    )
    .unwrap();

    let (cert_pem, key_pem) = self_signed_identity();
    let certificate = Certificate::from_pem(&cert_pem).unwrap();
    let profile = Mobileprovision::from_der(&test_profile(certificate.der(), &key_pem)).unwrap();
    let selection = sign::Selection {
        profile,
        identity: sign::Identity {
            team_id: "TEAMID1234".to_owned(),
            certificate,
            key_pem,
        },
    };
    sign::sign_app(&app, &selection, true).unwrap();

    let signed = plist::Value::from_file(app.join("Hello.entitlements"))
        .unwrap()
        .into_dictionary()
        .unwrap();
    assert_eq!(
        signed["com.apple.security.application-groups"],
        Value::Array(vec![Value::from("group.XTL-TEAMID1234.com.example.shared")])
    );
    let info = plist::Value::from_file(app.join("Info.plist")).unwrap();
    assert_eq!(
        info.as_dictionary().unwrap()["NSExtension"]
            .as_dictionary()
            .unwrap()
            .str("NSExtensionFileProviderDocumentGroup"),
        Some("group.XTL-TEAMID1234.com.example.shared")
    );
}

// ---------- provisioning ---------------------------------------------------

#[test]
fn bundle_ids_are_rewritten_under_the_account_prefix() {
    assert_eq!(
        provision::sanitize("com.example.Hello"),
        "com.example.Hello"
    );
    // An id xtool issued itself loses its account component, so re-provisioning
    // is stable and picks up the current account's uuid.
    assert_eq!(
        provision::sanitize("XTL-ABCD1234.com.example.Hello"),
        "com.example.Hello"
    );
    assert_eq!(
        provision::identifier("com.example.Hello", "abcd-5678"),
        "XTL-ABCD.com.example.Hello"
    );
    assert_eq!(
        provision::app_name("com.example.Hello"),
        "XTool com example Hello"
    );
    assert_eq!(provision::group_name("shared"), "XTool group shared");
}

#[test]
fn provisioning_timestamps_parse_without_a_date_crate() {
    assert_eq!(provision::parse_epoch("1970-01-01T00:00:00.000Z"), Some(0));
    assert_eq!(
        provision::parse_epoch("2000-01-01T00:00:00.000Z"),
        Some(946_684_800)
    );
    assert_eq!(
        provision::parse_epoch("2026-11-05T12:22:10Z"),
        Some(1_793_881_330)
    );
    // A leap day, the trickiest date in the range
    assert_eq!(
        provision::parse_epoch("2024-02-29T00:00:00Z"),
        Some(1_709_164_800)
    );
    assert_eq!(provision::parse_epoch("nope"), None);
}

#[test]
fn a_provisioned_bundle_signs_as_the_id_it_was_issued() {
    let dir = tempfile::tempdir().unwrap();
    let app = dir.path().join("Hello.app");
    write_bundle(&app, "com.example.Hello", "Hello");

    let (cert_pem, key_pem) = self_signed_identity();
    let certificate = Certificate::from_pem(&cert_pem).unwrap();
    let profile = Mobileprovision::from_der(&test_profile(certificate.der(), &key_pem)).unwrap();
    let provisioned = provision::Provisioned {
        bundle_id: "XTL-ABCD.com.example.Hello".to_owned(),
        profile,
    };
    provision::retarget_bundle(&app, &provisioned).unwrap();

    let plist = plist::Value::from_file(app.join("Info.plist")).unwrap();
    assert_eq!(
        plist.as_dictionary().unwrap().str("CFBundleIdentifier"),
        Some("XTL-ABCD.com.example.Hello"),
        "the bundle is rewritten to the issued id"
    );
    assert_eq!(
        std::fs::read(app.join("embedded.mobileprovision")).unwrap(),
        provisioned.profile.der(),
        "the bundle carries the profile that authorises it"
    );
}

// ---------- capabilities ----------------------------------------------------

fn setting(key: &str, options: &[&str]) -> xkit::ds::CapabilitySetting {
    xkit::ds::CapabilitySetting {
        key: key.to_owned(),
        options: options.iter().map(|option| (*option).to_owned()).collect(),
    }
}

fn portal_capability(
    id: &str,
    capability_type: &str,
    settings: &[xkit::ds::CapabilitySetting],
) -> xkit::ds::AscCapability {
    xkit::ds::AscCapability {
        id: id.to_owned(),
        capability_type: capability_type.to_owned(),
        settings: settings.to_vec(),
    }
}

#[test]
fn entitlements_name_the_capabilities_the_portal_understands() {
    use xkit::provision::{capability_for, wanted_capabilities};

    let healthkit = capability_for("com.apple.developer.healthkit").unwrap();
    assert_eq!(healthkit.capability_type, "HEALTHKIT");
    assert!(healthkit.is_free, "a personal team can enable HealthKit");
    assert!(healthkit.settings.is_empty());

    let push = capability_for("aps-environment").unwrap();
    assert_eq!(
        (push.capability_type, push.is_free),
        ("PUSH_NOTIFICATIONS", false)
    );
    assert_eq!(
        capability_for("com.apple.developer.wifi-aware")
            .unwrap()
            .capability_type,
        "WIFI_AWARE",
        "the raw name is sent: the API enum has no case for it"
    );

    let sign_in = capability_for("com.apple.developer.applesignin").unwrap();
    assert_eq!(sign_in.capability_type, "APPLE_ID_AUTH");
    assert_eq!(
        sign_in.settings,
        vec![setting(
            "APPLE_ID_AUTH_APP_CONSENT",
            &["PRIMARY_APP_CONSENT"]
        )],
        "Sign in with Apple is registered as a primary App ID, as upstream does"
    );

    // Upstream's entitlement decoder does not read these, so no capability is
    // registered for them.
    for key in [
        "com.apple.developer.associated-domains",
        "com.apple.developer.networking.networkextension",
        "com.apple.developer.default-data-protection",
    ] {
        assert!(
            capability_for(key).is_none(),
            "{key} registers no capability"
        );
    }
    // Entitlements that name no capability are not "unknown" in a special way.
    assert!(capability_for("application-identifier").is_none());
    assert!(capability_for("get-task-allow").is_none());

    let ents = plistx::dict_of(|d| {
        d.insert("com.apple.developer.healthkit".into(), Value::from(true));
        d.insert(
            "com.apple.security.application-groups".into(),
            Value::Array(vec![Value::from("group.shared")]),
        );
        d.insert("get-task-allow".into(), Value::from(true));
        d.insert("com.apple.developer.siri".into(), Value::from(true));
    });
    let types: Vec<&str> = wanted_capabilities(&ents)
        .iter()
        .map(|(capability_type, _)| *capability_type)
        .collect();
    assert_eq!(types, ["HEALTHKIT", "APP_GROUPS", "SIRIKIT"]);
}

#[test]
fn the_plan_updates_deletes_and_creates_what_the_entitlements_ask_for() {
    use provision::CapabilityChange;

    let push = setting("APPLE_ID_AUTH_APP_CONSENT", &["PRIMARY_APP_CONSENT"]);
    let existing = [
        portal_capability("iap", "IN_APP_PURCHASE", &[]),
        portal_capability("push", "PUSH_NOTIFICATIONS", &[]),
        portal_capability("gc", "GAME_CENTER", &[]),
    ];
    let wanted = [
        ("PUSH_NOTIFICATIONS", vec![push.clone()]),
        ("APP_GROUPS", Vec::new()),
    ];
    assert_eq!(
        provision::plan_capabilities(&existing, &wanted),
        vec![
            CapabilityChange::Update {
                id: "push".to_owned(),
                capability_type: "PUSH_NOTIFICATIONS".to_owned(),
                settings: vec![push],
            },
            CapabilityChange::Delete {
                id: "gc".to_owned()
            },
            CapabilityChange::Create {
                capability_type: "APP_GROUPS".to_owned(),
                settings: Vec::new(),
            },
        ],
        "in-app purchase is never deleted, the rest is made to match"
    );

    // Key-for-key equality is enough: the portal's copy carries display names and
    // flags, and a run that asks for what is already there writes nothing.
    let wanted = [
        ("PUSH_NOTIFICATIONS", Vec::new()),
        ("GAME_CENTER", Vec::new()),
    ];
    assert!(
        provision::plan_capabilities(&existing, &wanted).is_empty(),
        "an App ID that already matches is left alone"
    );
}

#[test]
fn a_personal_team_signs_with_only_the_grants_it_can_have() {
    let ents = plistx::dict_of(|d| {
        d.insert(
            "application-identifier".into(),
            Value::from("OLDTEAM.com.example.Hello"),
        );
        d.insert("get-task-allow".into(), Value::from(true));
        d.insert(
            "com.apple.security.application-groups".into(),
            Value::Array(vec![Value::from("group.shared")]),
        );
        d.insert("aps-environment".into(), Value::from("development"));
        d.insert("com.apple.developer.healthkit".into(), Value::from(true));
    });
    let kept = provision::filter_free_team(&ents, "com.example.Hello").unwrap();
    let keys: Vec<&str> = kept.keys().map(String::as_str).collect();
    // Dictionaries keep the order the file declared, so the filter keeps it too.
    assert_eq!(
        keys,
        [
            "application-identifier",
            "get-task-allow",
            "com.apple.security.application-groups",
            "com.apple.developer.healthkit",
        ],
        "push is dropped, free capabilities and plain entitlements stay"
    );

    let ents = plistx::dict_of(|d| {
        d.insert(
            "com.apple.security.application-groups".into(),
            Value::Array(vec![Value::from("group.a"), Value::from("group.b")]),
        );
    });
    let error = provision::filter_free_team(&ents, "com.example.Hello")
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("multiple app groups: group.a, group.b"),
        "{error}"
    );
}

#[test]
fn signing_rewrites_the_keychain_group_to_the_issued_app_id() {
    let (cert_pem, key_pem) = self_signed_identity();
    let certificate = Certificate::from_pem(&cert_pem).unwrap();
    let profile = Mobileprovision::from_der(&test_profile(certificate.der(), &key_pem)).unwrap();
    let dict =
        sign::entitlements_for_bundle(&profile, "XTL-ABCD.com.example.Hello", "TEAMID1234", true);
    let expected = [Value::from("TEAMID1234.XTL-ABCD.com.example.Hello")];
    assert_eq!(
        dict.array("keychain-access-groups"),
        Some(&expected[..]),
        "keychain access follows the App ID, as upstream's update(teamID:bundleID:) does"
    );
}

#[test]
fn group_ids_reach_the_portal_under_the_account_prefix() {
    assert_eq!(provision::sanitize_group("group.shared"), "shared");
    assert_eq!(provision::sanitize_group("XTL-ABCD.shared"), "shared");
    assert_eq!(
        provision::sanitize_group("group.XTL-ABCD.shared"),
        "shared",
        "re-provisioning a provisioned group id is stable, as with bundle ids"
    );
    assert_eq!(
        provision::group_id("shared", "abcd-5678"),
        "group.XTL-ABCD.shared",
        "a group id is the App ID's shape with a group. prefix, as upstream builds it"
    );
}

// ---------- 32-bit images: the signature of iOS 5 to 10 ------------------

/// A 32-bit armv7 executable laid out like `synthetic_binary`: `__PAGEZERO`,
/// a `__TEXT` holding the file with one section, `__LINKEDIT` at the end,
/// and header padding for the signature command.
fn synthetic_armv7(len: usize) -> Vec<u8> {
    const SEGMENT: usize = 56;
    const SECTION: usize = 68;
    let sizeofcmds = (3 * SEGMENT + SECTION) as u32;
    fn put32(out: &mut [u8], at: usize, value: u32) {
        out[at..at + 4].copy_from_slice(&value.to_le_bytes());
    }
    fn name(out: &mut [u8], at: usize, text: &str) {
        out[at..at + text.len()].copy_from_slice(text.as_bytes());
    }
    let mut out = vec![0u8; len];
    put32(&mut out, 0, 0xfeed_face); // MH_MAGIC
    put32(&mut out, 4, 12); // CPU_TYPE_ARM
    put32(&mut out, 8, 9); // CPU_SUBTYPE_ARM_V7
    put32(&mut out, 12, 2); // MH_EXECUTE
    put32(&mut out, 16, 3); // ncmds
    put32(&mut out, 20, sizeofcmds);
    let mut at = 28;
    put32(&mut out, at, 0x1); // LC_SEGMENT
    put32(&mut out, at + 4, SEGMENT as u32);
    name(&mut out, at + 8, "__PAGEZERO");
    put32(&mut out, at + 28, 0x4000); // vmsize
    at += SEGMENT;
    put32(&mut out, at, 0x1);
    put32(&mut out, at + 4, (SEGMENT + SECTION) as u32);
    name(&mut out, at + 8, "__TEXT");
    put32(&mut out, at + 24, 0x4000); // vmaddr
    put32(&mut out, at + 28, 0x4000); // vmsize
    put32(&mut out, at + 32, 0); // fileoff
    put32(&mut out, at + 36, len as u32); // filesize
    put32(&mut out, at + 48, 1); // nsects
    let section = at + SEGMENT;
    name(&mut out, section, "__text");
    name(&mut out, section + 16, "__TEXT");
    put32(&mut out, section + 32, 0x5000); // addr
    put32(&mut out, section + 36, 64); // size
    put32(&mut out, section + 40, 0x1000); // offset
    at += SEGMENT + SECTION;
    put32(&mut out, at, 0x1);
    put32(&mut out, at + 4, SEGMENT as u32);
    name(&mut out, at + 8, "__LINKEDIT");
    put32(&mut out, at + 24, 0x8000); // vmaddr
    put32(&mut out, at + 28, 0x1000); // vmsize
    put32(&mut out, at + 32, len as u32); // fileoff
    for (i, byte) in out[0x1000..].iter_mut().enumerate() {
        *byte = (i % 251) as u8;
    }
    out
}

fn sha1(bytes: &[u8]) -> Vec<u8> {
    openssl::hash::hash(openssl::hash::MessageDigest::sha1(), bytes)
        .unwrap()
        .to_vec()
}

#[test]
fn a_32_bit_image_gets_a_sha1_directory_over_4_kib_pages() {
    let mut image = synthetic_armv7(0x2400);
    let entitlements = entitlements_xml("com.example.legacy");
    macho::sign_bytes(
        &mut image,
        &macho::Signing {
            identifier: "com.example.legacy",
            team_id: Some("TEAMID1234"),
            entitlements: Some(&entitlements),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(sign::check_signed(&image), Some(true));
    let signature = macho::signature_of(&image).unwrap();
    let blobs = macho::blobs(signature).unwrap();
    let slots: Vec<u32> = blobs.iter().map(|(kind, _)| *kind).collect();
    // No DER entitlements: iOS 15 brought them, and no 32-bit device runs it.
    assert_eq!(slots, [0, 2, 5]);
    let cd = macho::code_directory(blobs[0].1).unwrap();
    assert_eq!(cd.hash_type, 1, "CS_HASHTYPE_SHA1");
    assert_eq!(cd.hash_size, 20);
    assert_eq!(1u32 << cd.page_size, 4096);
    assert_eq!(cd.n_special_slots, 5);
    assert_eq!(cd.code_limit as usize + signature.len(), image.len());
    assert_eq!(cd.n_code_slots, 3, "0x2400 of code in 4 KiB pages");
    let limit = cd.code_limit as usize;
    for index in 0..cd.n_code_slots as usize {
        let (from, to) = (index * 4096, ((index + 1) * 4096).min(limit));
        assert_eq!(
            &cd.page_hashes[index * 20..index * 20 + 20],
            sha1(&image[from..to]).as_slice(),
            "page {index}"
        );
    }
    // Slot -5, the first of five in memory, is the entitlements digest.
    assert_eq!(
        &cd.special_hashes[..20],
        sha1(&cs_blob(0xfade_7171, &entitlements)).as_slice()
    );
    // The signature lies inside __LINKEDIT, which grew to a 4 KiB multiple.
    let linkedit = 28 + 56 + 56 + 68;
    let filesize = u32::from_le_bytes(image[linkedit + 36..linkedit + 40].try_into().unwrap());
    let vmsize = u32::from_le_bytes(image[linkedit + 28..linkedit + 32].try_into().unwrap());
    assert_eq!(0x2400 + filesize as usize, image.len());
    assert_eq!(vmsize % 4096, 0);
    assert!(vmsize >= filesize);
}

#[test]
fn a_32_bit_images_cms_signs_its_directory_with_sha1() {
    use openssl::pkcs7::{Pkcs7, Pkcs7Flags};
    use openssl::stack::Stack;
    use openssl::x509::store::X509StoreBuilder;
    use openssl::x509::X509;

    let (cert_pem, key_pem) = self_signed_identity();
    let certificate = Certificate::from_pem(&cert_pem).unwrap();
    let mut image = synthetic_armv7(0x2000);
    macho::sign_bytes(
        &mut image,
        &macho::Signing {
            identifier: "com.example.legacy",
            team_id: Some("TEAMID1234"),
            identity: Some((certificate.der(), &key_pem)),
            ..Default::default()
        },
    )
    .unwrap();
    let signature = macho::signature_of(&image).unwrap();
    let blobs = macho::blobs(signature).unwrap();
    assert_eq!(
        blobs.iter().map(|(kind, _)| *kind).collect::<Vec<_>>(),
        [0, 2, 0x10000]
    );
    let der = &blobs[2].1[8..];
    // The signer's digest algorithm is SHA-1 (1.3.14.3.2.26), and no
    // SHA-256 (2.16.840.1.101.3.4.2.1) appears anywhere in the signature.
    assert!(der
        .windows(7)
        .any(|w| w == [0x06, 0x05, 0x2b, 0x0e, 0x03, 0x02, 0x1a]));
    let sha256_oid = [0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x02, 0x01];
    assert!(!der.windows(9).any(|w| w == sha256_oid));
    let pkcs7 = Pkcs7::from_der(der).unwrap();
    let mut store = X509StoreBuilder::new().unwrap();
    store
        .add_cert(X509::from_pem(cert_pem.as_bytes()).unwrap())
        .unwrap();
    pkcs7
        .verify(
            &Stack::new().unwrap(),
            &store.build(),
            Some(blobs[0].1),
            None,
            Pkcs7Flags::NOCRL,
        )
        .expect("the SHA-1 code directory verifies against the signing certificate");
}

/// A cached profile is reused only when it grants the app groups the bundle
/// asks for; otherwise selection fails, so signing provisions the group
/// instead of signing the app without its shared container.
#[test]
fn a_cached_profile_without_the_bundles_app_group_is_not_reused() {
    let (cert_pem, key_pem) = self_signed_identity();
    let certificate = Certificate::from_pem(&cert_pem).unwrap();
    let der = test_profile(certificate.der(), &key_pem);
    let identities = [sign::Identity {
        team_id: "TEAMID1234".into(),
        certificate,
        key_pem,
    }];
    let bundle = |group: &str| {
        let dir = tempfile::tempdir().unwrap();
        let app = dir.path().join("App.app");
        write_bundle(&app, "com.example.app", "App");
        std::fs::write(
            app.join("App.entitlements"),
            format!(
                r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>com.apple.security.application-groups</key>
<array><string>{group}</string></array>
</dict></plist>"#
            ),
        )
        .unwrap();
        (dir, app)
    };
    let profiles = || vec![Mobileprovision::from_der(&der).unwrap()];

    let (_keep, granted) = bundle("group.com.example.shared");
    assert!(
        sign::select_bundle_tree(&granted, "TEAMID1234", Some(UDID), &profiles(), &identities)
            .is_ok()
    );

    let (_keep, missing) = bundle("group.com.example.other");
    let err =
        sign::select_bundle_tree(&missing, "TEAMID1234", Some(UDID), &profiles(), &identities)
            .err()
            .expect("a profile without the group is not reused");
    assert!(err.to_string().contains("group.com.example.other"), "{err}");
}

/// iOS accepts a background task id only under the bundle's own id, so the
/// ids move with a bundle renamed for a personal team.
#[test]
fn background_task_ids_follow_a_renamed_bundle() {
    let mut info = plistx::dict_with(|d| {
        d.insert("CFBundleIdentifier".into(), Value::from("com.example.app"));
        d.insert(
            "BGTaskSchedulerPermittedIdentifiers".into(),
            Value::Array(vec![
                Value::from("com.example.app.transfer.*"),
                Value::from("com.example.appendix.refresh"),
                Value::from("com.other.task"),
            ]),
        );
    })
    .into_dictionary()
    .unwrap();
    xkit::provision::rename_bundle(&mut info, "XTL-TEAMID1234.com.example.app");
    assert_eq!(
        info.str("CFBundleIdentifier"),
        Some("XTL-TEAMID1234.com.example.app")
    );
    assert_eq!(
        info["BGTaskSchedulerPermittedIdentifiers"],
        Value::Array(vec![
            Value::from("XTL-TEAMID1234.com.example.app.transfer.*"),
            Value::from("com.example.appendix.refresh"),
            Value::from("com.other.task"),
        ])
    );
}
