//! The messages sent before, for the message box to bring back: Up goes
//! to the one before, Down to the one after, and past the last what was
//! being written comes back.

/// The most messages kept to bring back, and the most they hold between
/// them in bytes: past either, the oldest is let go. A conversation
/// replayed into the box, and a long one written in it, are bounded alike.
const MOST: usize = 100;
const MOST_BYTES: usize = 1024 * 1024;

#[derive(Clone, Debug, Default)]
pub(crate) struct Past {
    sent: Vec<String>,
    /// The one the message box shows, while it goes through them.
    at: Option<usize>,
    /// What was written when it started going through them.
    written: String,
}

impl Past {
    /// `message` was sent: it is the newest, unless the newest is the same.
    /// As it was sent, whole: what is brought back is what was written,
    /// to be sent again or changed first.
    pub(crate) fn keep(&mut self, message: &str) {
        self.leave();
        if message.is_empty() || self.sent.last().map(String::as_str) == Some(message) {
            return;
        }
        self.sent.push(message.to_string());
        // The oldest go first, until both bounds hold again; a message
        // past the bytes bound on its own (none a message box holds is)
        // is let go with them rather than held unbounded.
        let mut held: usize = (self.sent.iter()).map(String::len).sum();
        while self.sent.len() > MOST || held > MOST_BYTES {
            let gone = self.sent.remove(0);
            held -= gone.len();
        }
    }

    #[must_use]
    pub(crate) fn is_empty(&self) -> bool {
        self.sent.is_empty()
    }

    /// The message box shows one of them, as it was sent.
    #[must_use]
    pub(crate) fn browsing(&self) -> bool {
        self.at.is_some()
    }

    /// The message before the one shown, `written` kept for the way back;
    /// `None` at the oldest.
    pub(crate) fn older(&mut self, written: &str) -> Option<&str> {
        let to = if let Some(at) = self.at {
            at.checked_sub(1)?
        } else {
            let newest = self.sent.len().checked_sub(1)?;
            self.written = written.to_string();
            newest
        };
        self.at = Some(to);
        Some(&self.sent[to])
    }

    /// The message after the one shown; past the newest, what was being
    /// written. `None` when none is shown.
    pub(crate) fn newer(&mut self) -> Option<String> {
        let to = self.at? + 1;
        if to < self.sent.len() {
            self.at = Some(to);
            return Some(self.sent[to].clone());
        }
        self.at = None;
        Some(std::mem::take(&mut self.written))
    }

    /// The message shown was changed: it is what is being written now.
    pub(crate) fn leave(&mut self) {
        self.at = None;
        self.written.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::{Past, MOST, MOST_BYTES};

    // Listed before the code, how the way back through the messages can fail:
    // - Up with nothing sent yet changes what is written;
    // - what was being written is lost once Up is pressed, or comes back
    //   changed after a round trip;
    // - Up at the oldest wraps around, or forgets where it was;
    // - Down while nothing is shown empties the message box;
    // - the same message sent twice in a row takes two steps;
    // - after a recalled message is changed, Up goes on from where it was
    //   and the change is lost without a way back.
    #[test]
    fn up_goes_back_through_the_messages_and_down_returns_to_what_was_written() {
        let mut past = Past::default();
        assert_eq!(past.older("draft"), None);
        assert_eq!(past.newer(), None);
        for message in ["one", "two", "two", "", "three"] {
            past.keep(message);
        }
        assert_eq!(past.newer(), None);
        assert_eq!(past.older("draft"), Some("three"));
        assert_eq!(past.older("three"), Some("two"));
        assert_eq!(past.older("two"), Some("one"));
        assert_eq!(past.older("one"), None);
        assert_eq!(past.newer().as_deref(), Some("two"));
        assert_eq!(past.newer().as_deref(), Some("three"));
        assert_eq!(past.newer().as_deref(), Some("draft"));
        assert_eq!(past.newer(), None);
    }

    #[test]
    fn a_recalled_message_that_is_changed_is_what_is_written() {
        let mut past = Past::default();
        past.keep("one");
        past.keep("two");
        assert_eq!(past.older(""), Some("two"));
        past.leave();
        assert_eq!(past.older("two, changed"), Some("two"));
        assert_eq!(past.older("two"), Some("one"));
        assert_eq!(past.newer().as_deref(), Some("two"));
        assert_eq!(past.newer().as_deref(), Some("two, changed"));
    }
    // How the kept messages could grow without bound: a long conversation
    // written, or a longer one replayed into the box, held whole forever;
    // the oldest kept past the bound, or the newest let go with them.
    #[test]
    fn the_oldest_are_let_go_past_the_most_kept_or_the_most_they_hold() {
        let mut past = Past::default();
        for at in 0..150 {
            past.keep(&format!("message {at}"));
        }
        let mut brought = Vec::new();
        let mut shown: Option<String> = past.older("").map(str::to_string);
        while let Some(message) = shown {
            brought.push(message.clone());
            shown = past.older(&message).map(str::to_string);
        }
        assert_eq!(brought.len(), MOST);
        assert_eq!(brought[0], "message 149");
        assert_eq!(brought[MOST - 1], "message 50");

        let mut past = Past::default();
        past.keep(&"a".repeat(MOST_BYTES / 2 + 1));
        past.keep(&"b".repeat(MOST_BYTES / 2 + 1));
        // Together past the bytes bound: the first is let go, the newest kept.
        assert_eq!(past.older("").map(str::len), Some(MOST_BYTES / 2 + 1));
        assert_eq!(past.older(""), None);
    }
}
