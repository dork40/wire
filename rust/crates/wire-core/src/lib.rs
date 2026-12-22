//! Everything about Wire that needs no peer-to-peer transport. See `rust/PROTOCOL.md`.
pub mod crypto;
pub mod directory;
pub mod error;
pub mod frame;
pub mod identity;
pub mod room;
pub mod session;
pub mod settings;
pub mod share;
pub mod store;
pub mod transfer;
pub mod update;
pub mod voice;

pub use error::{Error, Result};

/// The protocol generation the directory checks, not the program version.
pub const PROTOCOL_VERSION: &str = "1.6.0";
pub const MAX_MESSAGE_CHARS: usize = 32_000;

/// 32 lower-case hex characters, as used for messages, transfers and signalling sessions.
pub fn new_id() -> Result<String> {
    Ok(hex::encode(crypto::random::<16>()?))
}

pub fn valid_id(value: &str) -> bool {
    value.len() == 32 && value.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

pub fn valid_user_name(name: &str) -> bool {
    (3..=24).contains(&name.chars().count()) && name.chars().all(char::is_alphanumeric)
}

/// Removes terminal control characters from text that came from someone else.
pub fn printable(text: &str) -> String {
    text.chars().filter(|c| matches!(c, '\n' | '\t') || !c.is_control()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_are_checked_strictly() {
        assert!(valid_id(&new_id().unwrap()));
        for bad in ["", "abc", &"A".repeat(32), &"g".repeat(32), &"a".repeat(33)] {
            assert!(!valid_id(bad), "{bad}");
        }
    }

    #[test]
    fn terminal_escapes_are_removed() {
        assert_eq!(printable("a\x1b[2Jb\nc\u{9b}d\u{7f}ü"), "a[2Jb\ncdü");
    }
}
