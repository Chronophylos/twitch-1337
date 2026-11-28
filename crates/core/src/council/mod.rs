//! The Council: chat-democracy features reached by whispering the bot.
//!
//! Its first feature is the Rat (`rat/`): anonymous messages relayed by
//! whisper or in chat (ADR-0018). Every Council whisper starts with `!rat`;
//! [`parse_whisper`] dispatches on the verb after it, so a later feature can
//! claim one (`!rat vote …`) without breaking the existing syntax.

pub mod rat;

use rat::parse::{Delivery, Parsed};

/// The Council's command word, compared case-insensitively.
const TRIGGER: &str = "!rat";

/// Classify one whisper to the bot. Anything that is not a `!rat` whisper,
/// and any `!rat` that does not parse, is [`Parsed::Help`].
pub fn parse_whisper(text: &str) -> Parsed<'_> {
    let (head, rest) = split_token(text.trim());
    if !head.eq_ignore_ascii_case(TRIGGER) {
        return Parsed::Help;
    }
    let (verb, args) = split_token(rest);
    if verb.is_empty() || verb.eq_ignore_ascii_case("hilfe") {
        Parsed::Help
    } else if verb.eq_ignore_ascii_case("chat") {
        rat::parse::parse_args(Delivery::Chat, args)
    } else {
        rat::parse::parse_args(Delivery::Whisper, rest)
    }
}

/// `(first whitespace-separated token, the rest with leading whitespace
/// trimmed)`. The rest keeps its inner whitespace.
fn split_token(text: &str) -> (&str, &str) {
    match text.split_once(char::is_whitespace) {
        Some((token, rest)) => (token, rest.trim_start()),
        None => (text, ""),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(text: &str) -> (Delivery, String, String) {
        match parse_whisper(text) {
            Parsed::Request(r) => (r.delivery, r.recipient, r.text.to_owned()),
            Parsed::Help => panic!("{text:?} parsed as help"),
            Parsed::EmptyText { .. } => panic!("{text:?} parsed as empty"),
        }
    }

    #[test]
    fn whisper_delivery_with_and_without_at() {
        assert_eq!(
            request("!rat @Alice hallo du"),
            (Delivery::Whisper, "alice".into(), "hallo du".into())
        );
        assert_eq!(
            request("  !RAT bob   hallo   du  "),
            (Delivery::Whisper, "bob".into(), "hallo   du".into())
        );
    }

    #[test]
    fn chat_delivery() {
        assert_eq!(
            request("!rat chat @x_1 du bist toll"),
            (Delivery::Chat, "x_1".into(), "du bist toll".into())
        );
        assert_eq!(
            request("!rat CHAT x text"),
            (Delivery::Chat, "x".into(), "text".into())
        );
    }

    #[test]
    fn help_cases() {
        for text in [
            "",
            "hallo",
            "!ratte @x hi",
            "!rat",
            "!rat hilfe",
            "!rat HILFE bitte",
            "!rat chat",
            "!rat @",
            "!rat @bad-login hi",
            "!rat chat @a.b hi",
            "!rat abcdefghijklmnopqrstuvwxyz hi",
        ] {
            assert!(
                matches!(parse_whisper(text), Parsed::Help),
                "{text:?} should be help"
            );
        }
    }

    #[test]
    fn missing_text_is_empty() {
        assert!(matches!(
            parse_whisper("!rat @x"),
            Parsed::EmptyText {
                delivery: Delivery::Whisper
            }
        ));
        assert!(matches!(
            parse_whisper("!rat chat @x   "),
            Parsed::EmptyText {
                delivery: Delivery::Chat
            }
        ));
    }

    #[test]
    fn text_keeps_line_breaks_for_the_text_check() {
        let (_, _, text) = request("!rat @x eins\nzwei");
        assert_eq!(text, "eins\nzwei");
    }
}
