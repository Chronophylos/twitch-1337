//! Does the final delivery line fit? Over-long text is rejected, never
//! truncated (spec § Lengths): shortening an anonymous message changes what
//! someone said, and the sender could not see or fix it.

use crate::twitch::chat_sender::{
    MAX_OUTBOUND_BYTES, collapse_control_and_whitespace, fits_outbound,
};
use crate::twitch::whisper::{FIRST_WHISPER_MAX_CHARS, WHISPER_MAX_CHARS};

use super::messages::Catalog;

/// D1 for `login` and `text` when the whole line passes the outbound clamp
/// untouched; otherwise `Err(room)`, the bytes left for the text.
pub fn chat_line(catalog: &Catalog<'_>, login: &str, text: &str) -> Result<String, usize> {
    let line = catalog.chat_delivery(login, text);
    if fits_outbound(&line) {
        return Ok(line);
    }
    let frame = collapse_control_and_whitespace(&catalog.chat_delivery(login, "")).len();
    Err(MAX_OUTBOUND_BYTES.saturating_sub(frame))
}

/// D2 for `text` when it fits Twitch's whisper limit: 500 characters to a
/// recipient the bot never whispered (`known_recipient` false), 10 000
/// otherwise. `Err(room)` is the characters left for the text.
pub fn whisper_line(
    catalog: &Catalog<'_>,
    text: &str,
    known_recipient: bool,
) -> Result<String, usize> {
    let limit = if known_recipient {
        WHISPER_MAX_CHARS
    } else {
        FIRST_WHISPER_MAX_CHARS
    };
    let line = catalog.whisper_delivery(text);
    if line.chars().count() <= limit {
        return Ok(line);
    }
    let frame = catalog.whisper_delivery("").chars().count();
    Err(limit.saturating_sub(frame))
}

#[cfg(test)]
mod tests {
    use crate::settings::council::RatEmotes;

    use super::*;

    #[test]
    fn chat_line_fills_exactly_to_the_clamp() {
        let emotes = RatEmotes::default();
        let catalog = Catalog::new(&emotes);
        let frame = catalog.chat_delivery("bob", "").len();
        let room = MAX_OUTBOUND_BYTES - frame;

        let fits = "a".repeat(room);
        assert_eq!(
            chat_line(&catalog, "bob", &fits).expect("fits").len(),
            MAX_OUTBOUND_BYTES
        );
        assert_eq!(chat_line(&catalog, "bob", &"a".repeat(room + 1)), Err(room));
    }

    #[test]
    fn chat_room_counts_bytes() {
        let emotes = RatEmotes::default();
        let catalog = Catalog::new(&emotes);
        let room = MAX_OUTBOUND_BYTES - catalog.chat_delivery("bob", "").len();
        // `ä` is two bytes: half the room in characters fills it.
        assert!(chat_line(&catalog, "bob", &"ä".repeat(room / 2)).is_ok());
        assert_eq!(
            chat_line(&catalog, "bob", &"ä".repeat(room / 2 + 1)),
            Err(room)
        );
    }

    #[test]
    fn longer_login_leaves_less_room() {
        let emotes = RatEmotes::default();
        let catalog = Catalog::new(&emotes);
        let text = "a".repeat(MAX_OUTBOUND_BYTES);
        let short = chat_line(&catalog, "x", &text).expect_err("too long");
        let long = chat_line(&catalog, &"x".repeat(25), &text).expect_err("too long");
        assert_eq!(short - long, 24);
    }

    #[test]
    fn whisper_limit_depends_on_known_recipient() {
        let emotes = RatEmotes::default();
        let catalog = Catalog::new(&emotes);
        let frame = catalog.whisper_delivery("").chars().count();
        let first_room = FIRST_WHISPER_MAX_CHARS - frame;

        assert!(whisper_line(&catalog, &"ä".repeat(first_room), false).is_ok());
        let over = "ä".repeat(first_room + 1);
        assert_eq!(whisper_line(&catalog, &over, false), Err(first_room));
        assert!(whisper_line(&catalog, &over, true).is_ok());
        assert_eq!(
            whisper_line(&catalog, &"a".repeat(WHISPER_MAX_CHARS), true),
            Err(WHISPER_MAX_CHARS - frame)
        );
    }
}
