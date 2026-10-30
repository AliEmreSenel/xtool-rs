//! SRP-6a as Apple's Grand Slam service uses it.
//!
//! Grand Slam uses the RFC 5054 2048-bit group with SHA-256, a PBKDF2-derived
//! passkey, and the `a + u*x` session exponent. The protocol details follow
//! upstream Xtool's `SRPClient.swift`, which implements Apple's
//! `AppleIDAuthSupport` behaviour.

use aes::Aes256;
use cipher::{block_padding::Pkcs7, BlockModeDecrypt, KeyIvInit};
use hmac::{Hmac, KeyInit, Mac};
use num_bigint::BigUint;
use sha2::{Digest, Sha256};

use crate::{Error, Result};

/// The RFC 5054 2048-bit group, as Grand Slam uses it.
const N_HEX: &str = concat!(
    "AC6BDB41324A9A9BF166DE5E1389582FAF72B6651987EE07FC319294",
    "3DB56050A37329CBB4A099ED8193E0757767A13DD52312AB4B03310D",
    "CD7F48A9DA04FD50E8083969EDB767B0CF6095179A163AB3661A05FB",
    "D5FAAAE82918A9962F0B93B855F97993EC975EEAA80D740ADBF4FF74",
    "7359D041D5C33EA71D281E446B14773BCA97B43A23FB801676BD207A",
    "436C6481F1D2B9078717461A5B9D32E688F87748544523B524B0D57D",
    "5EA77A2775D2ECFA032CFBDBF52FB3786160279004E57AE6AF874E73",
    "03CE53299CCC041C7BC308D82A5698F3A8D0C38271AE35F8E9DBFBB6",
    "94B5C803D89F7AE435DE236D525F54759B65E372FCD68EF20FA7111F",
    "9E4AFF73",
);

/// Length of the group in bytes; values are hashed padded to this size.
pub const PAD_LEN: usize = 256;

pub fn group_n() -> BigUint {
    BigUint::parse_bytes(N_HEX.as_bytes(), 16).expect("valid hex")
}

pub fn group_g() -> BigUint {
    BigUint::from(2u32)
}

pub fn h(data: &[u8]) -> Vec<u8> {
    Sha256::digest(data).to_vec()
}

/// Minimal big-endian encoding (no leading zero bytes), matching Swift's
/// `BigUInt.serialize()`.
pub fn serialize(x: &BigUint) -> Vec<u8> {
    let bytes = x.to_bytes_be();
    if bytes == [0] {
        Vec::new()
    } else {
        bytes
    }
}

/// Left-pad to `PAD_LEN` bytes.
pub fn pad(x: &BigUint) -> Vec<u8> {
    pad_bytes(&serialize(x), PAD_LEN)
}

fn pad_bytes(bytes: &[u8], len: usize) -> Vec<u8> {
    if bytes.len() >= len {
        bytes.to_vec()
    } else {
        let mut out = vec![0u8; len - bytes.len()];
        out.extend_from_slice(bytes);
        out
    }
}

/// `k = H(PAD(N) || PAD(g))`
pub fn multiplier() -> BigUint {
    let mut buf = pad(&group_n());
    buf.extend(pad(&group_g()));
    BigUint::from_bytes_be(&h(&buf))
}

/// `u = H(PAD(A) || PAD(B))`
pub fn multiplier_u(a: &BigUint, b: &BigUint) -> BigUint {
    let mut buf = pad(a);
    buf.extend(pad(b));
    BigUint::from_bytes_be(&h(&buf))
}

/// PBKDF2-HMAC-SHA256 passkey from the password.
///
/// `legacy` (protocol `s2k_fo`) feeds the hex string of the SHA-256 password
/// digest to PBKDF2; the modern protocol (`s2k`) feeds the raw digest bytes.
pub fn passkey(password: &str, salt: &[u8], iterations: u32, legacy: bool) -> Vec<u8> {
    let hashed = h(password.as_bytes());
    let input: Vec<u8> = if legacy {
        hex::encode(&hashed).into_bytes()
    } else {
        hashed
    };
    let mut out = vec![0u8; 32];
    pbkdf2::pbkdf2_hmac::<Sha256>(&input, salt, iterations, &mut out);
    out
}

/// `x = H(salt || H(":" || passkey))`
pub fn scramble_x(salt: &[u8], passkey: &[u8]) -> BigUint {
    let mut buf = salt.to_vec();
    buf.extend(h(&[b":", passkey].concat()));
    BigUint::from_bytes_be(&h(&buf))
}

fn hmac_key(key: &[u8], name: &str) -> Result<Vec<u8>> {
    let mut mac = Hmac::<Sha256>::new_from_slice(key)
        .map_err(|e| Error::msg(format!("invalid HMAC key: {e}")))?;
    mac.update(name.as_bytes());
    Ok(mac.finalize().into_bytes().to_vec())
}

/// One SRP login handshake. The running digest is fed the protocol strings and
/// response payloads in the order Grand Slam expects, so the server's `np`
/// proof can be checked for tampering.
pub struct SrpClient {
    private: BigUint,
    public: BigUint,
    digest: Sha256,
    client_key: Option<Vec<u8>>,
    hamk: Option<Vec<u8>>,
}

impl SrpClient {
    pub fn new() -> Self {
        let mut bytes = [0u8; 32];
        rand::fill(&mut bytes);
        let private = BigUint::from_bytes_be(&bytes);
        let public = group_g().modpow(&private, &group_n());
        Self {
            private,
            public,
            digest: Sha256::new(),
            client_key: None,
            hamk: None,
        }
    }

    /// `A2k`: the public value, minimally encoded.
    pub fn public_a(&self) -> Vec<u8> {
        serialize(&self.public)
    }

    pub fn add_str(&mut self, s: &str) {
        self.digest.update(s.as_bytes());
    }

    /// Length-prefixed with the byte count as a native-endian `u32`, as the
    /// upstream digest helper does.
    pub fn add_data(&mut self, data: &[u8]) {
        self.digest.update((data.len() as u32).to_ne_bytes());
        self.digest.update(data);
    }

    /// Derive the session key and the client proof `M1`.
    pub fn process_challenge(
        &mut self,
        username: &str,
        password: &str,
        salt: &[u8],
        iterations: u32,
        legacy: bool,
        raw_b: &[u8],
    ) -> Result<Vec<u8>> {
        let n = group_n();
        let g = group_g();
        let b = BigUint::from_bytes_be(raw_b);
        if (&b % &n) == BigUint::from(0u32) {
            return Err(Error::msg("server sent an invalid SRP public value"));
        }

        let key = passkey(password, salt, iterations, legacy);
        let x = scramble_x(salt, &key);

        let u = multiplier_u(&self.public, &b);
        let k = multiplier();

        // (B - k*g^x) mod N, computed without negative intermediates.
        let kgx = g.modpow(&x, &n) * &k % &n;
        let base = (&n + &b - &kgx) % &n;
        let exponent = &self.private + &u * &x;
        let raw_k = base.modpow(&exponent, &n);

        let client_key = h(&serialize(&raw_k));
        self.client_key = Some(client_key.clone());

        let a_data = serialize(&self.public);
        let g_hash = h(&pad_bytes(&serialize(&g), PAD_LEN));
        let n_hash = h(&serialize(&n));
        let xor_hash: Vec<u8> = g_hash.iter().zip(&n_hash).map(|(x, y)| x ^ y).collect();
        let hi = h(username.as_bytes());
        let m = h(&[
            xor_hash,
            hi,
            salt.to_vec(),
            a_data.clone(),
            raw_b.to_vec(),
            client_key.clone(),
        ]
        .concat());
        self.hamk = Some(h(&[a_data, m.clone(), client_key].concat()));
        Ok(m)
    }

    pub fn verify_hamk(&self, m2: &[u8]) -> bool {
        self.hamk.as_deref() == Some(m2)
    }

    /// The `np` negative-protocol proof: HMAC-SHA256 of the running digest.
    pub fn verify_neg_proto(&self, np: &[u8]) -> Result<bool> {
        let key = hmac_key(self.client_key()?, "HMAC key:")?;
        let hash = Sha256::clone(&self.digest).finalize();
        let mut mac = Hmac::<Sha256>::new_from_slice(&key)
            .map_err(|e| Error::msg(format!("invalid HMAC key: {e}")))?;
        mac.update(&hash);
        Ok(mac.verify_slice(np).is_ok())
    }

    /// Decrypt `spd`: AES-256-CBC with a key/iv derived from the session key.
    pub fn decrypt_cbc(&self, cbc: &[u8]) -> Result<Vec<u8>> {
        let key = hmac_key(self.client_key()?, "extra data key:")?;
        let iv = hmac_key(self.client_key()?, "extra data iv:")?;
        type Aes256CbcDec = cbc::Decryptor<Aes256>;
        let dec = Aes256CbcDec::new_from_slices(&key, &iv[..16])
            .map_err(|e| Error::msg(format!("invalid AES key/iv: {e}")))?;
        dec.decrypt_padded_vec::<Pkcs7>(cbc)
            .map_err(|_| Error::msg("cannot decrypt login payload"))
    }

    fn client_key(&self) -> Result<&[u8]> {
        self.client_key
            .as_deref()
            .ok_or_else(|| Error::msg("SRP handshake not processed"))
    }
}

impl Default for SrpClient {
    fn default() -> Self {
        Self::new()
    }
}
