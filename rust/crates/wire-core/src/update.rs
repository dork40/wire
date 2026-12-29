//! The signed note that says which version is the newest one, and the signed list of its files.
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::crypto::{self, unb64, unb64_array};
use crate::{Error, Result};

/// Wire 1.x reads `release-manifest.json`, on every system. As long as Wire 2 is not there for Windows it has a note of its own, so
/// that nobody is offered something that does not run on their computer.
pub const MANIFEST: &str = "https://api.github.com/repos/dork40/wire/contents/release-manifest-2.json?ref=main";
const SIGNED_BY: &str = "BRO0YhoJwdmaB3ezYutx7VVbaSI205xR2x0pjS+H53M=";

/// The newest version, if the note is signed with Wire's release key. Where it came from proves nothing.
pub fn newest(manifest: &Value) -> Result<String> {
    let version = manifest["version"].as_str().filter(|version| numbers(version).is_some());
    let version = version.ok_or(Error::Invalid("release manifest has an invalid version"))?;
    let commit = manifest["commit"].as_str().filter(|c| c.len() == 40 && c.bytes().all(|b| b.is_ascii_hexdigit()));
    let commit = commit.ok_or(Error::Invalid("release manifest has an invalid commit"))?;
    let signature = unb64(manifest["signature"].as_str().ok_or(Error::Invalid("release manifest has no signature"))?)?;
    let signed = format!("wire-update-v1\0{commit}\0{version}");
    crypto::verify(&unb64_array(SIGNED_BY)?, signed.as_bytes(), &signature)
        .map_err(|_| Error::Invalid("release manifest signature verification failed"))?;
    Ok(version.to_owned())
}

/// Where the files of a release are.
pub fn address(version: &str, file: &str) -> String {
    format!("https://github.com/dork40/wire/releases/download/v{version}/{file}")
}

/// The list of checksums that comes with a release: a first line `wire <version>`, then those that `sha256sum` writes.
pub struct Files(String);

impl Files {
    /// Only if it is signed and belongs to this version. An old signed list must not bring back an old program.
    pub fn signed(list: &str, signature: &str, version: &str) -> Result<Files> {
        Files::signed_by(&unb64_array(SIGNED_BY)?, list, signature, version)
    }

    fn signed_by(key: &[u8; 32], list: &str, signature: &str, version: &str) -> Result<Files> {
        let signed = [b"wire-files-v1\0", list.as_bytes()].concat();
        crypto::verify(key, &signed, &unb64(signature.trim())?)
            .map_err(|_| Error::Invalid("the signature of the update is wrong"))?;
        if list.lines().next() != Some(&format!("wire {version}")) {
            return Err(Error::Invalid("the update is of another version"));
        }
        Ok(Files(list.to_owned()))
    }

    pub fn check(&self, name: &str, data: &[u8]) -> Result<()> {
        let sum = self.0.lines().skip(1).find_map(|line| line.split_once("  ").filter(|(_, file)| *file == name));
        let (sum, _) = sum.ok_or(Error::Invalid("the update has no program for this system"))?;
        if sum != hex::encode(Sha256::digest(data)) {
            return Err(Error::Invalid("the checksum of the update is wrong"));
        }
        Ok(())
    }
}

fn numbers(version: &str) -> Option<[u32; 3]> {
    let parts: Option<Vec<u32>> = version.split('.').map(|part| part.parse().ok()).collect();
    parts?.try_into().ok()
}

/// `current` may be an early version of the one it names, like `2.0.0-alpha.1`.
pub fn is_newer(version: &str, current: &str) -> bool {
    let (release, early) = current.split_once('-').map_or((current, false), |(release, _)| (release, true));
    match (numbers(version), numbers(release)) {
        (Some(new), Some(old)) => new > old || (early && new == old),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_signed_note_counts() {
        let real: Value = serde_json::from_str(include_str!("../../../../release-manifest-2.json")).unwrap();
        assert_eq!(newest(&real).unwrap(), real["version"]);
        for (field, value) in
            [("version", "9.9.9"), ("version", "1.x.0"), ("commit", &"0".repeat(40)), ("signature", "AAAA")]
        {
            let mut forged = real.clone();
            forged[field] = value.into();
            assert!(newest(&forged).is_err(), "{field}");
        }
    }

    #[test]
    fn only_files_from_the_signed_list_of_this_version_are_taken() {
        let me = crate::identity::Identity::from_keys("release", [1; 32], [2; 32]);
        let key = me.sign_public();
        let list = format!("wire 2.0.1\n{}  wire-linux-x86_64\n", hex::encode(Sha256::digest(b"program")));
        let sign = |list: &str| crate::crypto::b64(&me.sign(&[b"wire-files-v1\0", list.as_bytes()].concat()));
        let signature = sign(&list) + "\n";
        let files = Files::signed_by(&key, &list, &signature, "2.0.1").unwrap();
        files.check("wire-linux-x86_64", b"program").unwrap();
        assert!(files.check("wire-linux-x86_64", b"another").is_err());
        assert!(files.check("wire-windows-x86_64.exe", b"program").is_err());
        assert!(Files::signed_by(&key, &list, &signature, "2.0.2").is_err(), "an older list");
        assert!(Files::signed_by(&key, &list.replace("2.0.1", "2.0.2"), &signature, "2.0.2").is_err());
        assert!(Files::signed(&list, &signature, "2.0.1").is_err(), "another key");
    }

    #[test]
    fn versions_are_compared_as_numbers() {
        assert!(is_newer("1.10.0", "1.9.9") && is_newer("2.0.0", "2.0.0-alpha.1") && is_newer("2.0.1", "2.0.0"));
        assert!(!is_newer("2.0.0", "2.0.0") && !is_newer("1.8.1", "2.0.0-alpha.1") && !is_newer("x", "1.0.0"));
    }
}
