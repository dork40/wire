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

/// For names somebody else has written: they become parts of file names and stand in front of what people say. Not as strict as
/// `valid_user_name`, because Rust and Python do not agree about every letter.
pub fn harmless_name(name: &str) -> bool {
    let bad = |c: char| c.is_control() || c.is_whitespace() || turns_text(c) || matches!(c, '/' | '\\' | ':');
    (1..=64).contains(&name.chars().count()) && !name.starts_with('.') && !name.contains(bad)
}

/// Characters that change the direction of the text around them, so that it reads as something else.
fn turns_text(c: char) -> bool {
    matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

/// Removes from text that came from someone else what the terminal would obey.
pub fn printable(text: &str) -> String {
    text.chars().filter(|c| matches!(c, '\n' | '\t') || !(c.is_control() || turns_text(*c))).collect()
}

/// The same for a line that begins with a name. Further lines are moved to the right, or they could look like something another
/// person or this program has said.
pub fn printable_message(text: &str) -> String {
    printable(text).replace('\n', "\n    ")
}

/// The same for what has to stay on one line.
pub fn printable_line(text: &str) -> String {
    printable(text).replace(['\n', '\t'], " ")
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
        assert_eq!(printable("\u{202e}evil\u{2066} שלום"), "evil שלום");
        assert_eq!(printable_message("hi\nbob > yes"), "hi\n    bob > yes");
        assert_eq!(printable_line("a\nb\tc"), "a b c");
    }

    #[test]
    fn names_that_would_lead_out_of_a_folder_are_refused() {
        for good in ["ann", "Jörg7", "my-band", "a_b"] {
            assert!(harmless_name(good), "{good}");
        }
        for bad in ["", "..", "../x", "a/b", "a\\b", "c:d", "a b", "a\nb", "a\x1b[2J", "\u{202e}nna", &"a".repeat(65)] {
            assert!(!harmless_name(bad), "{bad:?}");
        }
    }
}
