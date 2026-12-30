//! Which lines must no longer be used because a mod removed them.

use std::collections::VecDeque;

use jiff::Timestamp;

use super::{Author, Line};

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Moderation {
    /// `login` and `text` find a line that was stored without its id.
    Deleted {
        message_id: String,
        login: String,
        text: String,
    },
    /// Timeout or ban.
    UserRemoved {
        user_id: String,
        login: String,
    },
    ChatCleared,
    /// Deletions may have gone unseen: messages skipped or IRC reconnected.
    Missed,
}

/// Rules kept. Dropping the oldest one hides everything up to its time.
const MAX_RULES: usize = 512;

/// Rules instead of deleting stored lines, so a line that reaches another
/// store later is still recognized.
#[derive(Clone, Debug)]
pub struct Hidden {
    everything_until: Timestamp,
    /// Each hides matching lines up to its time, oldest first.
    rules: VecDeque<(Timestamp, Moderation)>,
}

impl Hidden {
    /// Hides everything up to `start`: what was deleted before is unknown.
    pub fn new(start: Timestamp) -> Self {
        Self {
            everything_until: start,
            rules: VecDeque::new(),
        }
    }

    /// `until` must not be before any line the event is about.
    pub fn record(&mut self, event: Moderation, until: Timestamp) {
        if matches!(event, Moderation::ChatCleared | Moderation::Missed) {
            self.hide_all(until);
            return;
        }
        self.rules.push_back((until, event));
        if self.rules.len() > MAX_RULES
            && let Some((until, _)) = self.rules.pop_front()
        {
            self.hide_all(until);
        }
    }

    fn hide_all(&mut self, until: Timestamp) {
        self.everything_until = self.everything_until.max(until);
        self.rules.retain(|(at, _)| *at > self.everything_until);
    }

    pub fn hides(&self, line: &Line) -> bool {
        line.at <= self.everything_until
            || self
                .rules
                .iter()
                .any(|(until, rule)| line.at <= *until && rule.matches(line))
    }
}

impl Moderation {
    fn matches(&self, line: &Line) -> bool {
        match self {
            Self::Deleted {
                message_id,
                login,
                text,
            } => match &line.message_id {
                Some(id) => id == message_id,
                // Twitch puts `@name` in front of a reply, we store it without.
                None => line.login.eq_ignore_ascii_case(login) && text.ends_with(&line.text),
            },
            Self::UserRemoved { user_id, login } => match &line.author {
                Author::Chatter { user_id: Some(id) } => id == user_id,
                _ => line.login.eq_ignore_ascii_case(login),
            },
            Self::ChatCleared | Self::Missed => true,
        }
    }
}

#[cfg(test)]
mod tests {
    use jiff::ToSpan as _;

    use super::super::test_lines::{START, line};
    use super::*;

    fn deleted(id: &str) -> Moderation {
        Moderation::Deleted {
            message_id: id.into(),
            login: "alice".into(),
            text: "moin".into(),
        }
    }

    #[test]
    fn rules_match_by_id_first_and_only_lines_from_before() {
        let removed = Moderation::UserRemoved {
            user_id: "alice-id".into(),
            login: "alice".into(),
        };
        let mine = line(10, "alice", "moin");
        let without_id = Line {
            message_id: None,
            ..mine.clone()
        };
        let renamed = Line {
            login: "alice_neu".into(),
            author: Author::Chatter {
                user_id: Some("alice-id".into()),
            },
            ..mine.clone()
        };
        // Without a user id only the login is left.
        let without_user_id = Line {
            author: Author::Chatter { user_id: None },
            ..mine.clone()
        };
        let deleted_reply = Moderation::Deleted {
            message_id: "other".into(),
            login: "alice".into(),
            text: "@bob moin".into(),
        };
        let later = line(30, "alice", "moin");
        let until = START + 20.seconds();
        let own_id = mine.message_id.clone().unwrap();
        for (event, target, expected) in [
            (deleted(&own_id), &mine, true),
            // Same author and text, but another message.
            (deleted("other"), &mine, false),
            (deleted("other"), &without_id, true),
            (deleted_reply, &without_id, true),
            (removed.clone(), &renamed, true),
            (removed.clone(), &without_user_id, true),
            (removed.clone(), &line(10, "bob", "moin"), false),
            (removed, &later, false),
            (Moderation::ChatCleared, &mine, true),
            (Moderation::Missed, &mine, true),
            (Moderation::ChatCleared, &later, false),
        ] {
            let mut hidden = Hidden::new(START);
            hidden.record(event.clone(), until);
            assert_eq!(hidden.hides(target), expected, "{event:?} {target:?}");
        }
        assert!(Hidden::new(START + 10.seconds()).hides(&mine));
    }

    #[test]
    fn a_dropped_rule_still_hides_its_line() {
        let mut hidden = Hidden::new(START);
        let first = line(1, "alice", "moin");
        hidden.record(deleted(first.message_id.as_ref().unwrap()), first.at);
        for i in 0..MAX_RULES {
            hidden.record(deleted(&format!("x{i}")), START + 60.seconds());
        }
        assert!(hidden.hides(&first));
        assert!(!hidden.hides(&line(2, "bob", "hi")));
    }
}
