use ed25519_dalek::{Signer, SigningKey};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use x25519_dalek::{PublicKey, StaticSecret};
use zeroize::Zeroizing;

use crate::crypto::{self, Kdf, Key, Secret, Vault, b64, unb64, unb64_array};
use crate::{Error, Result, valid_user_name};

/// The unlocked key pairs of the signed-in user.
#[derive(Clone)]
pub struct Identity {
    name: String,
    private: StaticSecret,
    signing: SigningKey,
}

impl Identity {
    pub fn from_keys(name: &str, private: Key, sign_private: Key) -> Identity {
        Identity {
            name: name.to_owned(),
            private: StaticSecret::from(private),
            signing: SigningKey::from_bytes(&sign_private),
        }
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn public(&self) -> Key {
        PublicKey::from(&self.private).to_bytes()
    }

    pub fn sign_public(&self) -> Key {
        self.signing.verifying_key().to_bytes()
    }

    pub fn sign(&self, message: &[u8]) -> [u8; 64] {
        self.signing.sign(message).to_bytes()
    }

    pub(crate) fn exchange(&self, peer: &Key) -> Result<Secret> {
        exchange(&self.private, peer)
    }
}

pub(crate) fn exchange(private: &StaticSecret, peer: &Key) -> Result<Secret> {
    let shared = private.diffie_hellman(&PublicKey::from(*peer));
    if !shared.was_contributory() {
        return Err(Error::Invalid("bad peer key"));
    }
    Ok(Zeroizing::new(shared.to_bytes()))
}

/// One entry of `users.json`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Account {
    pub name: String,
    salt: String,
    #[serde(default, skip_serializing_if = "Value::is_null")]
    kdf: Value,
    private: String,
    public: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    sign_private: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    sign_public: Option<String>,
    /// Fields of newer versions survive a rewrite of the file.
    #[serde(flatten)]
    other: Map<String, Value>,
}

#[derive(Clone)]
pub struct Unlocked {
    pub identity: Identity,
    pub vault: Vault,
    secret: Secret,
}

impl Account {
    /// Slow: runs scrypt.
    pub fn create(name: &str, password: &str) -> Result<(Account, Unlocked)> {
        if !valid_user_name(name) || !name.is_ascii() {
            return Err(Error::Invalid("username must be 3-24 letters/numbers"));
        }
        let salt = crypto::random::<16>()?;
        let secret = crypto::derive(password, &salt, Kdf::CURRENT)?;
        let vault = Vault::new(&secret);
        let (private, sign_private) =
            (Zeroizing::new(crypto::random::<32>()?), Zeroizing::new(crypto::random::<32>()?));
        let identity = Identity::from_keys(name, *private, *sign_private);
        let account = Account {
            name: name.to_owned(),
            salt: b64(&salt),
            kdf: Kdf::CURRENT.to_json(),
            private: vault.seal(&*private),
            public: b64(&identity.public()),
            sign_private: Some(vault.seal(&*sign_private)),
            sign_public: Some(b64(&identity.sign_public())),
            other: Map::new(),
        };
        Ok((account, Unlocked { identity, vault, secret }))
    }

    /// Slow: runs scrypt.
    pub fn unlock(&self, password: &str) -> Result<Unlocked> {
        let secret = crypto::derive(password, &unb64(&self.salt)?, Kdf::from_json(&self.kdf)?)?;
        let vault = Vault::new(&secret);
        let open = |token: &str| -> Result<Zeroizing<Key>> {
            let plain = Zeroizing::new(vault.open(token).map_err(|_| Error::WrongPassword)?);
            Ok(Zeroizing::new(plain.as_slice().try_into().map_err(|_| Error::WrongPassword)?))
        };
        let private = open(&self.private)?;
        let (Some(sign_private), Some(sign_public)) = (&self.sign_private, &self.sign_public) else {
            return Err(Error::Invalid("this account is from a very old Wire; sign in once with Wire 1.8 first"));
        };
        let identity = Identity::from_keys(&self.name, *private, *open(sign_private)?);
        if identity.public() != unb64_array(&self.public)? || identity.sign_public() != unb64_array(sign_public)? {
            return Err(Error::WrongPassword);
        }
        Ok(Unlocked { identity, vault, secret })
    }

    /// The encrypted copy the directory keeps so the account can be restored elsewhere.
    pub fn backup_packet(&self, unlocked: &Unlocked) -> Result<Value> {
        Ok(json!({"type": "identity_backup", "backup": {
            "salt": self.salt, "kdf": self.kdf,
            "ciphertext": unlocked.vault.seal(&serde_json::to_vec(self)?),
            "recovery_verifier": hex::encode(crypto::recovery_verifier(&unlocked.secret)),
            "recovery_proof": hex::encode(crypto::recovery_legacy_proof(&unlocked.secret)),
        }}))
    }
}

/// Client side of the password-proof restore. Slow: runs scrypt.
pub struct Recovery {
    secret: Secret,
    salt: String,
}

impl Recovery {
    /// Answers `identity_recovery_challenge`. The password never leaves this machine.
    pub fn answer(challenge: &Value, password: &str) -> Result<(Recovery, Value)> {
        let unavailable = Error::Invalid("identity recovery is unavailable");
        let salt = challenge["salt"].as_str().ok_or(unavailable)?;
        let secret = crypto::derive(password, &unb64(salt)?, Kdf::from_json(&challenge["kdf"])?)?;
        let proof = match challenge["challenge"].as_str() {
            Some(nonce) => crypto::recovery_answer(&crypto::recovery_verifier(&secret), &unb64(nonce)?),
            None => crypto::recovery_legacy_proof(&secret),
        };
        let packet = json!({"type": "identity_fetch_prove", "proof": hex::encode(proof)});
        Ok((Recovery { secret, salt: salt.to_owned() }, packet))
    }

    pub fn open(&self, backup: &Value, name: &str) -> Result<Account> {
        let ciphertext = backup["ciphertext"].as_str().ok_or(Error::Invalid("no encrypted backup found"))?;
        if backup["salt"].as_str() != Some(&self.salt) {
            return Err(Error::Invalid("backup salt did not match the recovery challenge"));
        }
        let account: Account = serde_json::from_slice(&Vault::new(&self.secret).open(ciphertext)?)?;
        if account.name.to_lowercase() != name.to_lowercase() {
            return Err(Error::Invalid("backup does not match that username"));
        }
        Ok(account)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_backup_restores_the_same_account() {
        let (account, unlocked) = Account::create("carol", "pw one").unwrap();
        let packet = account.backup_packet(&unlocked).unwrap();
        let challenge =
            json!({"salt": packet["backup"]["salt"], "kdf": packet["backup"]["kdf"], "challenge": b64(&[1; 32])});
        let (recovery, _) = Recovery::answer(&challenge, "pw one").unwrap();
        let restored = recovery.open(&packet["backup"], "Carol").unwrap();
        assert_eq!(restored.unlock("pw one").unwrap().identity.public(), unlocked.identity.public());
        assert!(recovery.open(&packet["backup"], "mallory").is_err());
        let (wrong, _) = Recovery::answer(&challenge, "pw two").unwrap();
        assert!(wrong.open(&packet["backup"], "carol").is_err());
    }

    #[test]
    fn swapped_public_key_in_the_file_is_noticed() {
        let (mut account, _) = Account::create("carol", "pw").unwrap();
        account.public = b64(&[7; 32]);
        assert!(account.unlock("pw").is_err());
    }
}
