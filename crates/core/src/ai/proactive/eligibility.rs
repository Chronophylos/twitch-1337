//! Which lines Aurora may react to: ordinary chat from people.

use crate::twitch::handlers::commands::is_command_text;

/// Whom a Twitch reply answers.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ReplyTo {
    Nobody,
    /// Aurora or Grok: a Follow-up.
    Agent,
    Someone,
}

/// What the caller knows about one line of the main channel.
#[derive(Clone, Copy, Debug)]
pub struct Message<'a> {
    pub text: &'a str,
    pub reply_to: ReplyTo,
    /// A Mouth, the utility account or a pending echo.
    pub own_account: bool,
    /// `clanker::should_flag_usage`.
    pub known_bot: bool,
}

pub fn is_candidate(message: &Message<'_>) -> bool {
    !message.own_account
        && !message.known_bot
        && message.reply_to != ReplyTo::Agent
        && !message.text.trim().is_empty()
        && !is_command_text(message.text, message.reply_to == ReplyTo::Someone)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_ordinary_chat_from_people_is_a_candidate() {
        use ReplyTo::{Agent, Nobody, Someone};
        let cases = [
            ("moin", Nobody, true),
            ("@bob moin", Nobody, true),
            ("@bob moin", Someone, true),
            ("aurora was meinst du", Nobody, true),
            ("frag mal @grok", Nobody, true),
            ("kostet $50", Nobody, true),
            ("$50 dafür", Nobody, true),
            ("#1 im chat", Nobody, true),
            ("  ", Nobody, false),
            ("!ai hallo", Nobody, false),
            ("!gibtsnicht", Nobody, false),
            ("@Grok stimmt das", Nobody, false),
            ("@bob @grok stimmt das", Nobody, false),
            ("@grok stimmt das", Someone, false),
            ("@bob @grok stimmt das", Someone, false),
            ("$rm", Nobody, false),
            ("#ping", Nobody, false),
            // Only a reply may have a mention before its command.
            ("@bob !1337", Nobody, true),
            ("@bob !1337", Someone, false),
            ("@aurora wieso", Agent, false),
        ];
        for (text, reply_to, expected) in cases {
            let message = Message {
                text,
                reply_to,
                own_account: false,
                known_bot: false,
            };
            assert_eq!(is_candidate(&message), expected, "{text:?} {reply_to:?}");
            for (own_account, known_bot) in [(true, false), (false, true)] {
                assert!(!is_candidate(&Message {
                    own_account,
                    known_bot,
                    ..message
                }));
            }
        }
    }
}
