//! Wire formats and file formats, tested without a device, a network or an
//! Apple account.

use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};

use plist::Value;
use xkit::mobdev::{
    pairing, pairing::PairRecord, Stream,
};
use xkit::model::{Certificate, Keypair, Mobileprovision};
use xkit::pack::{self, AppInfo};
use xkit::plistx::{self, DictExt};
use xkit::{lsp, sign, toolchain};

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
        device_cert.public_key().unwrap().public_key_to_der().unwrap(),
        der,
        "the device certificate must carry the device's public key"
    );
    assert_eq!(
        root.serial_number().to_bn().unwrap(),
        openssl::bn::BigNum::from_u32(0).unwrap(),
        "libimobiledevice writes serial 0"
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
    let other = xkit::ds::jwt::JwtSigner::from_pem(&p256_pem(), "KEYID12345", "issuer-uuid").unwrap();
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
    let der = PKey::from_ec_key(key).unwrap().private_key_to_pkcs8().unwrap();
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
    String::from_utf8(base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(part).unwrap())
        .unwrap()
}

// ---------- Mach-O signature detection ------------------------------------

#[test]
fn signed_binaries_are_detected() {
    assert_eq!(sign::check_signed(&macho_with_cmd(0x20)), Some(true)); // LC_CODE_SIGNATURE
    assert_eq!(sign::check_signed(&macho_with_cmd(0x32)), Some(false)); // LC_BUILD_VERSION
    assert_eq!(sign::check_signed(b"#!/bin/sh\necho hi\n"), None);
    assert_eq!(sign::check_signed(b"\xcf\xfa"), None);
}

/// A 64-bit little-endian Mach-O with one load command.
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
    builder.set_not_after(&Asn1Time::days_from_now(30).unwrap()).unwrap();
    builder.sign(&key, MessageDigest::sha256()).unwrap();
    String::from_utf8(builder.build().to_pem().unwrap().to_vec()).unwrap()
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
    assert_eq!(subject, ["iPhone Developer: Test".to_owned(), "US".to_owned()].join(","));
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
    assert_eq!(toolchain::swift_deployment_target(dir.path()).unwrap(), "17.0");
    assert!(toolchain::has_manifest(dir.path()));

    // The quoted spelling carries a minor version.
    std::fs::write(
        dir.path().join("Package.swift"),
        r#"let package = Package(platforms: [.iOS("18.2")])"#,
    )
    .unwrap();
    assert_eq!(toolchain::swift_deployment_target(dir.path()).unwrap(), "18.2");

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
    assert!(builder.dir.ends_with("xtool/.xtool-tmp"), "{:?}", builder.dir);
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
    assert!(lsp::ensure(dir.path(), "arm64-apple-ios", true, false).unwrap().is_none());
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
    assert!(config.contains(r#""swiftSDK": "arm64-apple-ios""#), "{config}");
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
    std::fs::create_dir_all(build.join("Kit.framework")).unwrap();
    std::fs::write(build.join("Kit.framework/Kit"), b"\xcf\xfa\xed\xfe dylib").unwrap();
    // A framework whose binary is a static archive is already linked into the
    // executable, and iOS refuses to load one from Frameworks/.
    std::fs::create_dir_all(build.join("Static.framework")).unwrap();
    std::fs::write(build.join("Static.framework/Static"), b"!<arch> archive").unwrap();
    std::fs::write(build.join("Hello"), b"\xcf\xfa\xed\xfe main").unwrap();

    let products = pack::swift_build_products(&build).unwrap();
    assert_eq!(base_names(&products.bundles), ["Hello_Hello.bundle"]);
    assert_eq!(base_names(&products.frameworks), ["Kit.framework", "libKit.dylib"]);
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
    };
    let app = pack::assemble_app(&root.join("out"), "Hello", &binary, &info, &[], &[], &[
        dylib,
        framework,
    ])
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
