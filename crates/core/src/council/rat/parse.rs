//! `!rat [chat] @x text` arguments after the verb.

/// How a Rat Message reaches its recipient. [`as_str`](Self::as_str) is the
/// `rat.delivery` span attribute.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Delivery {
    Whisper,
    Chat,
}

impl Delivery {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Whisper => "whisper",
            Self::Chat => "chat",
        }
    }
}

/// A parsed Council whisper. No `Debug`: it holds the message text
/// (ADR-0018).
pub enum Parsed<'a> {
    /// `!rat hilfe`, or anything that does not parse.
    Help,
    /// A valid recipient but no text.
    EmptyText {
        delivery: Delivery,
    },
    Request(RatRequest<'a>),
}

/// One Rat Message as the sender wrote it. No `Debug` (ADR-0018).
pub struct RatRequest<'a> {
    pub delivery: Delivery,
    /// Twitch login, lowercased, without `@`.
    pub recipient: String,
    /// Everything after the recipient, trimmed. Not yet checked for control
    /// characters.
    pub text: &'a str,
}

/// Longest Twitch login.
const MAX_LOGIN_LEN: usize = 25;

/// Parse `@x text` (the `@` optional) for `delivery`.
pub fn parse_args(delivery: Delivery, args: &str) -> Parsed<'_> {
    let (token, text) = match args.split_once(char::is_whitespace) {
        Some((token, text)) => (token, text.trim()),
        None => (args, ""),
    };
    let Some(recipient) = login(token) else {
        return Parsed::Help;
    };
    if text.is_empty() {
        return Parsed::EmptyText { delivery };
    }
    Parsed::Request(RatRequest {
        delivery,
        recipient,
        text,
    })
}

/// `token` as a lowercased Twitch login (`[A-Za-z0-9_]{1,25}`, optional
/// leading `@`).
fn login(token: &str) -> Option<String> {
    let login = token.strip_prefix('@').unwrap_or(token);
    let valid = (1..=MAX_LOGIN_LEN).contains(&login.len())
        && login
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_');
    valid.then(|| login.to_ascii_lowercase())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn login_rules() {
        assert_eq!(login("@Alice_01").as_deref(), Some("alice_01"));
        assert_eq!(login("bob").as_deref(), Some("bob"));
        assert_eq!(login(&"a".repeat(25)).as_deref(), Some(&*"a".repeat(25)));
        assert_eq!(login(&"a".repeat(26)), None);
        assert_eq!(login("@"), None);
        assert_eq!(login(""), None);
        assert_eq!(login("@@x"), None);
        assert_eq!(login("ä"), None);
        assert_eq!(login("x-y"), None);
    }

    #[test]
    fn text_is_trimmed() {
        let Parsed::Request(r) = parse_args(Delivery::Whisper, "@x   hallo welt  ") else {
            panic!("request");
        };
        assert_eq!(r.recipient, "x");
        assert_eq!(r.text, "hallo welt");
    }
}
