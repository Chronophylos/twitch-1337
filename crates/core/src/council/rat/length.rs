//! Does the final delivery line fit? Over-long text is rejected, never
//! truncated (spec § Lengths): shortening an anonymous message changes what
//! someone said, and the sender could not see or fix it.

use crate::twitch::chat_sender::{
    MAX_OUTBOUND_BYTES, collapse_control_and_whitespace, fits_outbound,
};
use crate::twitch::whisper::{FIRST_WHISPER_MAX_CHARS, WHISPER_MAX_CHARS};

use super::messages::{Catalog, Courier};

// Fit is checked against the widest courier, so whether a text fits (and
// the room R3 names) never depends on which rat was drawn.

/// D1 by `courier` for `login` and `text` when the line passes the outbound
/// clamp untouched for every courier; otherwise `Err(room)`, the bytes left
/// for the text.
pub fn chat_line(
    catalog: &Catalog<'_>,
    courier: Courier,
    login: &str,
    text: &str,
) -> Result<String, usize> {
    let widest = Courier::widest(|c| catalog.chat_delivery(c, login, "").len());
    if fits_outbound(&catalog.chat_delivery(widest, login, text)) {
        return Ok(catalog.chat_delivery(courier, login, text));
    }
    let frame = collapse_control_and_whitespace(&catalog.chat_delivery(widest, login, "")).len();
    Err(MAX_OUTBOUND_BYTES.saturating_sub(frame))
}

/// D2 by `courier` for `text` when it fits Twitch's whisper limit for every
/// courier: 500 characters to a recipient the bot never whispered
/// (`known_recipient` false), 10 000 otherwise. `Err(room)` is the
/// characters left for the text.
pub fn whisper_line(
    catalog: &Catalog<'_>,
    courier: Courier,
    text: &str,
    known_recipient: bool,
) -> Result<String, usize> {
    let limit = if known_recipient {
        WHISPER_MAX_CHARS
    } else {
        FIRST_WHISPER_MAX_CHARS
    };
    let frame = Courier::all()
        .map(|c| catalog.whisper_delivery(c, "").chars().count())
        .max()
        .unwrap_or_default();
    if frame + text.chars().count() <= limit {
        return Ok(catalog.whisper_delivery(courier, text));
    }
    Err(limit.saturating_sub(frame))
}

#[cfg(test)]
mod tests {
    use crate::settings::council::RatEmotes;

    use super::*;

    const RAT: Courier = Courier::Rat("Bobby");

    /// The widest D1 frame for `login`, measured independently of `widest`.
    fn chat_frame(catalog: &Catalog<'_>, login: &str) -> usize {
        Courier::all()
            .map(|c| catalog.chat_delivery(c, login, "").len())
            .max()
            .unwrap()
    }

    #[test]
    fn chat_line_fills_exactly_to_the_clamp() {
        let emotes = RatEmotes::default();
        let catalog = Catalog::new(&emotes);
        let room = MAX_OUTBOUND_BYTES - chat_frame(&catalog, "bob");

        let fits = "a".repeat(room);
        let widest = Courier::all()
            .map(|c| chat_line(&catalog, c, "bob", &fits).expect("fits").len())
            .max();
        assert_eq!(widest, Some(MAX_OUTBOUND_BYTES));
        assert!(chat_line(&catalog, RAT, "bob", &fits).is_ok());
        assert_eq!(
            chat_line(&catalog, RAT, "bob", &"a".repeat(room + 1)),
            Err(room),
            "a short courier doesn't buy extra room"
        );
    }

    #[test]
    fn chat_room_counts_bytes() {
        let emotes = RatEmotes::default();
        let catalog = Catalog::new(&emotes);
        let room = MAX_OUTBOUND_BYTES - chat_frame(&catalog, "bob");
        // `ä` is two bytes: half the room in characters fills it.
        assert!(chat_line(&catalog, RAT, "bob", &"ä".repeat(room / 2)).is_ok());
        assert_eq!(
            chat_line(&catalog, RAT, "bob", &"ä".repeat(room / 2 + 1)),
            Err(room)
        );
    }

    #[test]
    fn longer_login_leaves_less_room() {
        let emotes = RatEmotes::default();
        let catalog = Catalog::new(&emotes);
        let text = "a".repeat(MAX_OUTBOUND_BYTES);
        let short = chat_line(&catalog, RAT, "x", &text).expect_err("too long");
        let long = chat_line(&catalog, RAT, &"x".repeat(25), &text).expect_err("too long");
        assert_eq!(short - long, 24);
    }

    #[test]
    fn whisper_limit_depends_on_known_recipient() {
        let emotes = RatEmotes::default();
        let catalog = Catalog::new(&emotes);
        let frame = Courier::all()
            .map(|c| catalog.whisper_delivery(c, "").chars().count())
            .max()
            .unwrap();
        let first_room = FIRST_WHISPER_MAX_CHARS - frame;

        assert!(whisper_line(&catalog, RAT, &"ä".repeat(first_room), false).is_ok());
        let over = "ä".repeat(first_room + 1);
        assert_eq!(whisper_line(&catalog, RAT, &over, false), Err(first_room));
        assert!(whisper_line(&catalog, RAT, &over, true).is_ok());
        assert_eq!(
            whisper_line(&catalog, RAT, &"a".repeat(WHISPER_MAX_CHARS), true),
            Err(WHISPER_MAX_CHARS - frame)
        );
    }
}
