//! The signed note that says which version is the newest one.
use serde_json::Value;

use crate::crypto::{self, unb64, unb64_array};
use crate::{Error, Result};

pub const MANIFEST: &str = "https://api.github.com/repos/dork40/wire/contents/release-manifest.json?ref=main";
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
        let real: Value = serde_json::from_str(include_str!("../../../../release-manifest.json")).unwrap();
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
    fn versions_are_compared_as_numbers() {
        assert!(is_newer("1.10.0", "1.9.9") && is_newer("2.0.0", "2.0.0-alpha.1") && is_newer("2.0.1", "2.0.0"));
        assert!(!is_newer("2.0.0", "2.0.0") && !is_newer("1.8.1", "2.0.0-alpha.1") && !is_newer("x", "1.0.0"));
    }
}
