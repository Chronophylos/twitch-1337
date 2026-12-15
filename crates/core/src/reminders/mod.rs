//! One-shot, id-owned Reminders shared by chat, Aurora and the Utility fire loop.
//!
//! `!remind <user|me> <when> <text>` and `!remindme <when> <text>` create
//! main-channel-only notes. `!remind list [user]` lists the setter's pending
//! ids/times; `!remind del <id>` deletes an owned note (Mods may manage others).
//! Aurora can set notes for the speaker or id-backed users in that Turn's
//! rendered Recent Chat; Grok cannot. Berlin civil times follow the next future
//! occurrence, shifting spring gaps forward. Every note is at least 60 seconds
//! ahead, with 1–300 non-control Unicode characters. Live settings limit pending
//! notes per setter and missed-note catch-up; lowering the cap evicts nothing.
//!
//! Mutations persist before becoming visible. Delivery removes first: a crash or
//! failed send can lose a line, but never replays it after restart.

mod store;
mod time;

pub use store::{Reminder, ReminderError, ReminderHandle};
pub(crate) use time::{parse_local, parse_when};

use jiff::Timestamp;

use crate::twitch::echo::EchoGuard;

pub mod msg {
    use super::format_due;
    use jiff::Timestamp;

    pub const DESCRIPTION: &str = "Einmalige Erinnerungen setzen, eigene auflisten und löschen";
    pub const USAGE: &str =
        "!remind <user|me> <wann> <text> | !remind list [user] | !remind del <id>";
    pub const TOO_SOON: &str = "Die Erinnerung muss mindestens 60 Sekunden in der Zukunft liegen.";
    pub const INVALID_TEXT: &str =
        "Der Text muss 1–300 Zeichen lang sein und darf keine Steuerzeichen enthalten.";
    pub const INVALID_TARGET: &str = "Bitte gib einen gültigen Twitch-Namen an.";
    pub const UNKNOWN_TARGET: &str = "Diesen Twitch-Nutzer gibt es nicht.";
    pub const LOOKUP_UNAVAILABLE: &str =
        "Ich kann den Twitch-Namen gerade nicht prüfen. Für dich selbst geht !remind me.";
    pub const BOT_TARGET: &str = "Für meine eigenen Bot-Accounts setze ich keine Erinnerung.";
    pub const RECENT_ONLY: &str = "Ich kann nur dich oder Nutzer aus diesem Recent Chat erinnern.";
    pub const IDENTITY_UNAVAILABLE: &str = "Für diese Person fehlt mir eine sichere Twitch-ID.";
    pub const WRONG_CHANNEL: &str = "Erinnerungen kannst du nur im Hauptkanal setzen.";
    pub const LIMIT: &str = "Du hast die maximale Zahl offener Erinnerungen erreicht.";
    pub const NOT_FOUND: &str = "Diese Erinnerung gibt es nicht.";
    pub const DENIED: &str = "Diese Erinnerung darfst du nicht löschen.";
    pub const PERSIST_FAILED: &str =
        "Die Erinnerung konnte nicht gespeichert werden. Versuch es später erneut.";
    pub const EMPTY: &str = "Du hast keine offenen Erinnerungen.";
    pub const ID_EXHAUSTED: &str = "Es können keine weiteren Erinnerungen angelegt werden.";
    pub const INVALID_ARGUMENTS: &str = "Bitte gib target, when und text als Zeichenketten an.";
    pub const INVALID_LOCAL: &str = "Bitte gib die Berliner Zeit als YYYY-MM-DD HH:MM an.";
    pub const INVALID_WHEN: &str = "Bitte nutze in 2h30m, HH:MM, morgen [HH:MM], übermorgen [HH:MM], montag … sonntag [HH:MM], dd.mm. [HH:MM] oder dd.mm.yyyy [HH:MM]. Ohne Uhrzeit gilt 09:00.";

    pub fn confirmation(id: u64, due: Timestamp) -> String {
        format!("Erinnerung #{id} für {} gesetzt.", format_due(due))
    }

    pub fn deletion(id: u64) -> String {
        format!("Erinnerung #{id} gelöscht.")
    }

    pub fn list_entry(id: u64, due: Timestamp) -> String {
        format!("#{id} {}", format_due(due))
    }

    pub fn delivery(reminder: &super::Reminder, setter: &str, target: &str, late: bool) -> String {
        use crate::twitch::chat_sender::MAX_OUTBOUND_BYTES;
        let prefix = if reminder.setter_id == reminder.target_id {
            format!("@{target} Erinnerung: ")
        } else {
            format!("@{target} Erinnerung von @{setter}: ")
        };
        let suffix = if late { " (verspätet)" } else { "" };
        let budget = MAX_OUTBOUND_BYTES - prefix.len() - suffix.len();
        let text = &reminder.text;
        if text.len() <= budget {
            return format!("{prefix}{text}{suffix}");
        }
        let mut end = budget - "…".len();
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        format!("{prefix}{}…{suffix}", &text[..end])
    }
}

pub(crate) fn format_due(due: Timestamp) -> String {
    crate::util::to_berlin(due)
        .strftime("%d.%m.%Y %H:%M:%S %Z")
        .to_string()
}

pub(crate) fn is_bot_target(
    user_id: &str,
    login: &str,
    bot_username: &str,
    echo: &EchoGuard,
) -> bool {
    login.eq_ignore_ascii_case(bot_username) || echo.is_mouth(user_id, login)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reminder(setter_id: &str, target_id: &str, text: &str) -> Reminder {
        let now = "2026-12-15T11:00:00Z".parse().unwrap();
        Reminder {
            setter_id: setter_id.into(),
            setter_login: "old_setter".into(),
            target_id: target_id.into(),
            target_login: "old_target".into(),
            due_at: now,
            created_at: now,
            text: text.into(),
        }
    }

    #[test]
    fn remind_delivery_uses_identity_not_login_snapshot() {
        let own = reminder("1", "1", "Wasser");
        assert_eq!(
            msg::delivery(&own, "old_name", "new_name", false),
            "@new_name Erinnerung: Wasser"
        );
        let other = reminder("1", "2", "Wasser");
        assert_eq!(
            msg::delivery(&other, "same_name", "same_name", false),
            "@same_name Erinnerung von @same_name: Wasser"
        );
    }

    #[test]
    fn remind_delivery_truncates_only_note_and_preserves_late_suffix() {
        use crate::twitch::chat_sender::{MAX_OUTBOUND_BYTES, sanitize_outbound};
        let item = reminder("1", "2", &"🦀".repeat(300));
        let rendered = msg::delivery(&item, "setter", "target", true);
        assert!(rendered.starts_with("@target Erinnerung von @setter: 🦀"));
        assert!(rendered.ends_with("… (verspätet)"));
        assert!(rendered.len() <= MAX_OUTBOUND_BYTES);
        assert_eq!(sanitize_outbound(&rendered), rendered);
    }
}
