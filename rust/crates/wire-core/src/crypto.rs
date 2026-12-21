//! Thin wrappers around maintained crates. No primitive is implemented here.
use base64::Engine;
use base64::engine::general_purpose::{STANDARD, URL_SAFE};
use ed25519_dalek::{Signature, VerifyingKey};
use hkdf::Hkdf;
use hmac::{Hmac, KeyInit, Mac};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

use crate::{Error, Result};

pub type Key = [u8; 32];
pub type Secret = Zeroizing<[u8; 32]>;

pub fn b64(raw: &[u8]) -> String {
    STANDARD.encode(raw)
}

pub fn unb64(text: &str) -> Result<Vec<u8>> {
    STANDARD.decode(text).map_err(|_| Error::Invalid("invalid base64"))
}

pub fn unb64_array<const N: usize>(text: &str) -> Result<[u8; N]> {
    unb64(text)?.try_into().map_err(|_| Error::Invalid("value has the wrong length"))
}

pub fn random<const N: usize>() -> Result<[u8; N]> {
    let mut out = [0; N];
    getrandom::fill(&mut out).map_err(|_| Error::Invalid("the system random generator failed"))?;
    Ok(out)
}

/// scrypt cost of one account.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Kdf {
    log_n: u8,
    p: u32,
}

impl Kdf {
    pub const CURRENT: Kdf = Kdf { log_n: 14, p: 5 };
    /// Accounts from before the parameters were stored.
    pub const LEGACY: Kdf = Kdf { log_n: 14, p: 1 };

    pub fn from_json(value: &Value) -> Result<Kdf> {
        if !value.is_object() {
            return Ok(Kdf::LEGACY);
        }
        let field = |name: &str, default: u64| value.get(name).map_or(Some(default), Value::as_u64);
        match (field("n", 1 << 14), field("r", 8), field("p", 1)) {
            (Some(n), Some(8), Some(p @ 1..=5)) if n.is_power_of_two() && (1 << 14..=1 << 17).contains(&n) => {
                Ok(Kdf { log_n: n.trailing_zeros() as u8, p: p as u32 })
            }
            _ => Err(Error::Invalid("unsupported password protection parameters")),
        }
    }

    pub fn to_json(self) -> Value {
        json!({"name": "scrypt", "n": 1u64 << self.log_n, "r": 8, "p": self.p})
    }
}

/// Slow on purpose (tens of milliseconds): call it off the async threads.
pub fn derive(password: &str, salt: &[u8], kdf: Kdf) -> Result<Secret> {
    let params = scrypt::Params::new(kdf.log_n, 8, kdf.p).map_err(|_| Error::Invalid("invalid scrypt parameters"))?;
    let mut out = Zeroizing::new([0; 32]);
    scrypt::scrypt(password.as_bytes(), salt, &params, &mut *out).map_err(|_| Error::Invalid("scrypt failed"))?;
    Ok(out)
}

/// Encrypts everything the client stores, with the password-derived secret.
#[derive(Clone)]
pub struct Vault(fernet::Fernet);

impl Vault {
    pub fn new(secret: &[u8; 32]) -> Vault {
        let key = Zeroizing::new(URL_SAFE.encode(secret));
        Vault(fernet::Fernet::new(&key).expect("32 bytes are always a valid Fernet key"))
    }

    pub fn seal(&self, plain: &[u8]) -> String {
        self.0.encrypt(plain)
    }

    pub fn open(&self, token: &str) -> Result<Vec<u8>> {
        // The crate refuses tokens dated in the future even without an expiry, so a clock that was
        // set back would look like a wrong password. These tokens never expire: ignore the date.
        const ANY_TIME: u64 = i64::MAX as u64;
        self.0.decrypt_at_time(token, None, ANY_TIME).map_err(|_| Error::Invalid("could not decrypt stored data"))
    }
}

pub fn fingerprint(public: &Key) -> String {
    let digest = hex::encode_upper(Sha256::digest(public));
    let groups: Vec<&str> = (0..digest.len()).step_by(4).map(|i| &digest[i..i + 4]).collect();
    groups.join(" ")
}

/// The same number on both sides, to compare in person.
pub fn safety_number(public_a: &Key, sign_a: &Key, public_b: &Key, sign_b: &Key) -> String {
    let mut sides = [[*public_a, *sign_a].concat(), [*public_b, *sign_b].concat()];
    sides.sort();
    let digest =
        Sha256::new_with_prefix(b"wire-safety-number-v1\0").chain_update(&sides[0]).chain_update(&sides[1]).finalize();
    let group = |i: usize| digest[i..i + 5].iter().fold(0u64, |n, b| n << 8 | u64::from(*b)) % 100_000;
    (0..30).step_by(5).map(|i| format!("{:05}", group(i))).collect::<Vec<_>>().join(" ")
}

fn labelled(label: &[u8], name: &str, parts: &[&[u8]]) -> Vec<u8> {
    let mut out = [label, b"\0", name.to_lowercase().as_bytes(), b"\0"].concat();
    for part in parts {
        out.extend_from_slice(part);
    }
    out
}

pub fn login_proof_bytes(name: &str, nonce: &[u8]) -> Vec<u8> {
    labelled(b"wire-login-v1", name, &[nonce])
}

pub fn directory_proof_bytes(name: &str, public: &Key, sign_public: &Key, nonce: &[u8]) -> Vec<u8> {
    labelled(b"wire-directory-v1", name, &[public, sign_public, nonce])
}

pub fn directory_identity_bytes(name: &str, public: &Key, sign_public: &Key) -> Vec<u8> {
    labelled(b"wire-directory-identity-v1", name, &[public, sign_public])
}

pub fn peer_hello_bytes(
    name: &str,
    public: &Key,
    sign_public: &Key,
    ephemeral: &Key,
    nonce: &[u8; 16],
    time: i64,
) -> Vec<u8> {
    labelled(b"wire-peer-hello-v3", name, &[public, sign_public, ephemeral, nonce, &time.to_be_bytes()])
}

pub fn verify(sign_public: &Key, message: &[u8], signature: &[u8]) -> Result<()> {
    let bad = |_| Error::Invalid("signature check failed");
    let signature = Signature::from_slice(signature).map_err(bad)?;
    VerifyingKey::from_bytes(sign_public).map_err(bad)?.verify_strict(message, &signature).map_err(bad)
}

/// One side's public contribution to a session key.
pub struct KeyShare<'a> {
    pub nonce: &'a [u8; 16],
    pub ephemeral: &'a Key,
}

pub(crate) fn session_key(static_shared: &[u8; 32], ephemeral_shared: &[u8; 32], a: KeyShare, b: KeyShare) -> Secret {
    let mut nonces = [a.nonce, b.nonce];
    let mut ephemerals = [a.ephemeral, b.ephemeral];
    nonces.sort();
    ephemerals.sort();
    let salt = Sha256::new()
        .chain_update(nonces[0])
        .chain_update(nonces[1])
        .chain_update(ephemerals[0])
        .chain_update(ephemerals[1])
        .finalize();
    let input = Zeroizing::new([*static_shared, *ephemeral_shared].concat());
    let mut key = Zeroizing::new([0; 32]);
    Hkdf::<Sha256>::new(Some(&salt), &input)
        .expand(b"wire-v3-session", &mut *key)
        .expect("32 bytes is a valid HKDF length");
    key
}

fn hmac_sha256(key: &[u8], message: &[u8]) -> [u8; 32] {
    let mac = Hmac::<Sha256>::new_from_slice(key).expect("HMAC accepts any key length");
    mac.chain_update(message).finalize().into_bytes().into()
}

pub fn recovery_verifier(secret: &[u8; 32]) -> [u8; 32] {
    hmac_sha256(secret, b"wire-v2-identity-recovery")
}

pub fn recovery_legacy_proof(secret: &[u8; 32]) -> [u8; 32] {
    hmac_sha256(secret, b"wire-v1-identity-recovery")
}

pub fn recovery_answer(verifier: &[u8; 32], challenge: &[u8]) -> [u8; 32] {
    hmac_sha256(verifier, challenge)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kdf_limits_match_python() {
        assert_eq!(Kdf::from_json(&Value::Null).unwrap(), Kdf::LEGACY);
        assert_eq!(Kdf::from_json(&Kdf::CURRENT.to_json()).unwrap(), Kdf::CURRENT);
        for bad in [
            json!({"n": 1024}),
            json!({"n": 1u64 << 18}),
            json!({"r": 1}),
            json!({"p": 0}),
            json!({"p": 6}),
            json!({"n": "x"}),
        ] {
            assert!(Kdf::from_json(&bad).is_err(), "{bad}");
        }
    }
}
