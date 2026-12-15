//! One-shot, id-owned Reminders shared by chat, Aurora and the Utility fire loop.
//!
//! `!remind <user|me> [when] <text>` and `!remindme [when] <text>` create
//! main-channel-only notes. Without a schedule (or after `--`), delivery waits
//! for the target's next received chat message, including commands. Management
//! finishes first. Next-chat notes never expire; scheduled notes are at least
//! 60 seconds ahead and use Berlin civil time (date-only defaults to 09:00).
//! Both modes share ownership, 1–300 non-control characters and pending limits.
//! Aurora can set notes for the speaker or ID-backed Recent Chat users only.
//! Next-chat delivery runs in a separate supervised worker; a saturated receipt
//! queue leaves notes pending for a later message rather than blocking commands.
//!
//! Mutations persist before becoming visible. Delivery removes first: a crash or
//! failed send can lose a line, but never replays it after restart.

mod store;
mod time;

pub use store::{Reminder, ReminderError, ReminderHandle};
pub(crate) use time::{parse_local, parse_schedule};

use jiff::Timestamp;

use crate::twitch::echo::EchoGuard;

pub mod msg {
    use super::format_due;
    use jiff::Timestamp;

    pub const DESCRIPTION: &str = "Einmalige Erinnerungen setzen, anzeigen und löschen. Ohne Zeitangabe zählt die nächste Nachricht der angesprochenen Person im Hauptkanal.";
    pub const USAGE: &str = "!remind <user|me> [wann] <text> | !remindme [wann] <text> | !remindme -- <text> (ohne Zeitangabe) | !remind list [user] | !remind del <id>";
    pub const TOO_SOON: &str = "Die Erinnerung muss mindestens 60 Sekunden in der Zukunft liegen.";
    pub const INVALID_TEXT: &str =
        "Der Text muss 1–300 Zeichen lang sein und darf keine Steuerzeichen enthalten.";
    pub const INVALID_TARGET: &str = "Gib einen gültigen Twitch-Namen an.";
    pub const UNKNOWN_TARGET: &str = "Unter diesem Namen habe ich keinen Twitch-Account gefunden.";
    pub const LOOKUP_UNAVAILABLE: &str = "Ich kann den Twitch-Namen gerade nicht prüfen. Für dich selbst nutze !remindme [wann] <text>.";
    pub const BOT_TARGET: &str = "Für meine eigenen Bot-Accounts setze ich keine Erinnerung.";
    pub const RECENT_ONLY: &str =
        "Ich kann nur dich und Leute erinnern, die hier vor Kurzem geschrieben haben.";
    pub const IDENTITY_UNAVAILABLE: &str =
        "Ich kann die Twitch-ID dieser Person nicht eindeutig bestimmen.";
    pub const WRONG_CHANNEL: &str = "Erinnerungen kannst du nur im Hauptkanal setzen.";
    pub const LIMIT: &str = "Du hast die maximale Zahl offener Erinnerungen erreicht.";
    pub const NOT_FOUND: &str = "Diese Erinnerung gibt es nicht.";
    pub const DENIED: &str = "Diese Erinnerung darfst du nicht löschen.";
    pub const PERSIST_FAILED: &str = "Ich konnte die Änderung an der Erinnerung nicht speichern.";
    pub const EMPTY: &str = "Keine offenen Erinnerungen.";
    pub const ID_EXHAUSTED: &str = "Es können keine weiteren Erinnerungen angelegt werden.";
    pub const INVALID_ARGUMENTS: &str = "Gib target und text als Zeichenketten an. Setze mode auf next_chat oder scheduled. Bei scheduled ist auch when in Berliner Zeit erforderlich.";
    pub const INVALID_LOCAL: &str = "Bitte gib die Berliner Zeit als YYYY-MM-DD HH:MM an.";
    pub const INVALID_WHEN: &str = "Nutze z. B. in 2h30m, HH:MM, morgen, übermorgen, einen Wochentag oder TT.MM. bzw. TT.MM.JJJJ. Ohne Uhrzeit gilt 09:00 Uhr Berliner Zeit.";

    pub fn confirmation(id: u64, due: Timestamp) -> String {
        format!("Erinnerung #{id} für {} gespeichert.", format_due(due))
    }

    pub fn next_chat_confirmation(id: u64) -> String {
        format!(
            "Erinnerung #{id} gespeichert. Sie wird fällig, wenn die angesprochene Person wieder im Hauptkanal schreibt."
        )
    }

    pub fn next_chat_entry(id: u64) -> String {
        format!("#{id} bei der nächsten Nachricht der angesprochenen Person")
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
            next_chat: false,
            created_sequence: 0,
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
