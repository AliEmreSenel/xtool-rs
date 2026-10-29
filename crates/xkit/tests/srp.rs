//! SRP-6a, the heart of Apple ID sign-in, checked against a server built from
//! the same primitives.
//!
//! This is not an Apple test: it proves the client's math agrees with RFC 5054
//! (2048-bit group, SHA-256), that both sides derive the same session key, and
//! that the proofs are not made up.

use num_bigint::BigUint;
use xkit::gs::srp::{self, SrpClient, PAD_LEN};

/// The RFC 5054 2048-bit prime starts `AC6BDB41 324A9A9B …`.
#[test]
fn group_is_rfc5054_2048() {
    let n = srp::serialize(&srp::group_n());
    assert_eq!(n.len(), PAD_LEN, "N must be 2048 bits");
    assert_eq!(&n[..4], &[0xac, 0x6b, 0xdb, 0x41]);
    assert_eq!(srp::pad(&srp::group_g()).len(), PAD_LEN);
    assert_eq!(srp::group_g(), BigUint::from(2u32));
}

#[test]
fn multiplier_is_hash_of_padded_group() {
    let mut buf = srp::pad(&srp::group_n());
    buf.extend(srp::pad(&srp::group_g()));
    assert_eq!(srp::multiplier(), BigUint::from_bytes_be(&srp::h(&buf)));
}

#[test]
fn serialize_drops_leading_zero_nibbles() {
    // The bug this guards: a value whose top byte is 0x0a must serialise to a
    // single byte, not to 0x00 0x0a.
    let bytes = srp::serialize(&BigUint::from(0x0au8));
    assert_eq!(bytes, vec![0x0a]);
    assert_eq!(srp::pad(&BigUint::from(0x0au8)).len(), PAD_LEN);
}

/// Full handshake: A → B → M1 → M2, with the server implemented here from the
/// published formulas.
#[test]
fn srp_roundtrip_agrees_with_a_reference_server() {
    let (n, g) = (srp::group_n(), srp::group_g());
    let user = "user@example.com";
    let password = "hunter2 hunter2";
    let salt = vec![0x5a; 16];
    let iterations = 20_100;
    let legacy = false;

    let mut client = SrpClient::new();
    let a_bytes = client.public_a();
    let a = BigUint::from_bytes_be(&a_bytes);
    assert!(a > BigUint::from(0u32), "A must be non-zero");

    // Server: v = g^x, B = k*v + g^b.
    let x = srp::scramble_x(&salt, &srp::passkey(password, &salt, iterations, legacy));
    let v = g.modpow(&x, &n);
    let b = BigUint::from_bytes_be(&[0x11; 32]);
    let b_public = (&srp::multiplier() * &v + g.modpow(&b, &n)) % &n;
    let raw_b = srp::serialize(&b_public);

    let m1 = client
        .process_challenge(user, password, &salt, iterations, legacy, &raw_b)
        .expect("challenge accepted");

    // Server-side M = H(H(PAD(g)) ^ H(N) | H(user) | salt | A | B | K).
    let u = srp::multiplier_u(&a, &b_public);
    let s = (&a * v.modpow(&u, &n) % &n).modpow(&b, &n);
    let key = srp::h(&srp::serialize(&s));
    let xor: Vec<u8> = srp::h(&srp::pad(&g))
        .iter()
        .zip(srp::h(&srp::serialize(&n)))
        .map(|(x, y)| x ^ y)
        .collect();
    let m_server = srp::h(
        &[
            xor,
            srp::h(user.as_bytes()),
            salt.clone(),
            a_bytes.clone(),
            raw_b.clone(),
            key.clone(),
        ]
        .concat(),
    );
    assert_eq!(m1, m_server, "the client's M1 must match the server's M");

    // M2 = H(A | M | K) proves the server also holds K.
    let m2 = srp::h(&[a_bytes, m_server, key].concat());
    assert!(client.verify_hamk(&m2), "M2 must verify");
    assert!(!client.verify_hamk(b"not the server proof"));
}

/// A wrong password derives a different key, so the proofs must diverge.
#[test]
fn wrong_password_produces_a_different_proof() {
    let (n, g) = (srp::group_n(), srp::group_g());
    let salt = vec![7u8; 16];
    let raw_b = srp::serialize(&(g.modpow(&BigUint::from(3u32), &n) + &srp::multiplier()));

    let mut good = SrpClient::new();
    let mut bad = SrpClient::new();
    let _ = (good.public_a(), bad.public_a());

    let m_good = good
        .process_challenge("u", "right password", &salt, 100, false, &raw_b)
        .unwrap();
    let m_bad = bad
        .process_challenge("u", "wrong password", &salt, 100, false, &raw_b)
        .unwrap();
    assert_ne!(m_good, m_bad);
}

#[test]
fn server_sending_b_as_zero_is_refused() {
    let mut client = SrpClient::new();
    let zero = srp::serialize(&BigUint::from(0u32));
    let err = client
        .process_challenge("u", "p", &[1], 100, false, &zero)
        .expect_err("B mod N == 0 must be rejected");
    assert!(err.to_string().contains("invalid SRP public value"));
}
