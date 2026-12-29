//! Whom the user asked for a room with /open, or answered with /accept. Nobody else gets one, whatever the directory says.
use std::collections::HashMap;

/// What the directory answers when it could not pass on the question. It does not say whom that is about.
const OPEN_FAILED: [&str; 2] = ["user is offline or does not exist", "cannot open a room with yourself"];
const ACCEPT_FAILED: [&str; 1] = ["requester is no longer online"];

struct Ask {
    refusals: &'static [&'static str],
    refused: bool,
    /// The directory said that the other side wants it too; the room is being opened.
    agreed: bool,
}

/// By lower-case name, until that room is open.
#[derive(Default)]
pub(crate) struct Asks {
    asked: HashMap<String, Ask>,
    /// The last question, until the directory has answered it.
    unanswered: Option<String>,
}

impl Asks {
    pub fn open(&mut self, name: &str) {
        self.ask(name, &OPEN_FAILED);
    }

    pub fn accept(&mut self, name: &str) {
        self.ask(name, &ACCEPT_FAILED);
    }

    fn ask(&mut self, name: &str, refusals: &'static [&'static str]) {
        let key = name.to_lowercase();
        self.asked.insert(key.clone(), Ask { refusals, refused: false, agreed: false });
        self.unanswered = Some(key);
    }

    /// The question was passed on.
    pub fn waiting(&mut self, name: &str) {
        self.answered(name);
        if let Some(ask) = self.asked.get_mut(&name.to_lowercase()) {
            ask.refused = false;
        }
    }

    fn answered(&mut self, name: &str) {
        self.unanswered.take_if(|last| *last == name.to_lowercase());
    }

    /// The directory reports an error, perhaps about something else. Then `waiting` still follows and puts this right.
    pub fn error(&mut self, message: &str) {
        let asked = self.unanswered.as_ref().and_then(|last| self.asked.get_mut(last));
        if let Some(ask) = asked.filter(|ask| ask.refusals.contains(&message)) {
            ask.refused = true;
        }
    }

    /// The directory is gone, and with it a question it had not answered.
    pub fn directory_lost(&mut self) {
        if let Some(last) = self.unanswered.take() {
            self.asked.remove(&last);
        }
    }

    /// The directory says that a room is agreed on. True if we asked for it.
    pub fn agreed(&mut self, name: &str) -> bool {
        let ours = self.asked.get_mut(&name.to_lowercase()).filter(|ask| !ask.refused);
        let known = ours.map(|ask| ask.agreed = true).is_some();
        if known {
            self.answered(name);
        }
        known
    }

    /// The room is open. A question typed since, which the other side has yet to answer, stays.
    pub fn opened(&mut self, name: &str) {
        let key = name.to_lowercase();
        if self.asked.get(&key).is_some_and(|ask| ask.agreed) {
            self.asked.remove(&key);
        }
    }

    pub fn forget(&mut self, name: &str) {
        self.asked.remove(&name.to_lowercase());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_people_we_asked_or_answered_get_a_room() {
        let mut asks = Asks::default();
        assert!(!asks.agreed("ann"));
        asks.open("ann");
        asks.waiting("Ann");
        asks.accept("Cat");
        assert!(asks.agreed("Ann") && asks.agreed("cat") && !asks.agreed("dan"));
    }

    #[test]
    fn a_try_that_failed_can_be_repeated_and_an_open_room_uses_it_up() {
        let mut asks = Asks::default();
        asks.open("ann");
        asks.waiting("ann");
        assert!(asks.agreed("ann") && asks.agreed("ann"));
        asks.opened("Ann");
        assert!(!asks.agreed("ann"));
        asks.open("ann");
        assert!(asks.agreed("ann"));
        asks.open("ann");
        asks.opened("ann");
        assert!(asks.agreed("ann"), "asked again while the first try ran");
    }

    #[test]
    fn a_question_that_never_got_through_does_not_count() {
        let mut asks = Asks::default();
        asks.open("ann");
        asks.error(OPEN_FAILED[0]);
        assert!(!asks.agreed("ann"));
        asks.accept("ann");
        asks.error(ACCEPT_FAILED[0]);
        assert!(!asks.agreed("ann"));
        asks.open("ann");
        asks.directory_lost();
        assert!(!asks.agreed("ann"));
        asks.open("ann");
        asks.waiting("ann");
        asks.directory_lost();
        assert!(asks.agreed("ann"), "she has the question and can still answer");
        asks.forget("ann");
        assert!(!asks.agreed("ann"));
    }

    #[test]
    fn an_error_about_something_else_does_not_take_it_back() {
        let mut asks = Asks::default();
        asks.open("ann");
        asks.error(OPEN_FAILED[0]); // a group link to somebody offline
        asks.waiting("ann");
        asks.error(OPEN_FAILED[0]);
        assert!(asks.agreed("ann"));
        asks.accept("cat");
        asks.error(OPEN_FAILED[0]);
        assert!(asks.agreed("cat"));
    }
}
