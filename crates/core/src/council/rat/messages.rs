//! Every line the Rat posts or whispers (spec § Messages). Emotes are
//! separate words from the live `council.rat.emotes` knobs; an empty emote
//! leaves no stray space. Rat rejections never use the `reply_emotes` pools.

use crate::settings::council::RatEmotes;

/// Why a Rat Message was refused, one per rejection line (R1–R15).
pub enum Reject<'a> {
    /// R1
    Disabled,
    /// R2
    EmptyText,
    /// R3: `room` is what fits of the text.
    TooLong { room: usize },
    /// R4
    Multiline,
    /// R5
    SenderInterval,
    /// R6
    SenderDaily,
    /// R7
    RecipientHourly { login: &'a str },
    /// R8
    ChatGlobal,
    /// R9
    Budget,
    /// R10
    UnknownRecipient { login: &'a str },
    /// R11a
    ToSelf,
    /// R11b
    Excluded,
    /// R12
    GuardBlocked,
    /// R13
    GuardUnavailable,
    /// R14
    RecipientBlocks { login: &'a str },
    /// R15
    TwitchError,
}

/// The message lines under one emote snapshot.
pub struct Catalog<'a> {
    emotes: &'a RatEmotes,
}

impl<'a> Catalog<'a> {
    pub fn new(emotes: &'a RatEmotes) -> Self {
        Self { emotes }
    }

    /// D1, posted in chat. Starts with the `working` emote.
    pub fn chat_delivery(&self, login: &str, text: &str) -> String {
        lead(
            &self.emotes.working,
            &format!("@{login}, die Ratten haben was für dich: {text}"),
        )
    }

    /// D2, whispered to the recipient.
    pub fn whisper_delivery(&self, text: &str) -> String {
        lead(
            &self.emotes.working,
            &format!("Die Ratten haben was für dich: {text}"),
        )
    }

    /// C1: whisper handed to Twitch ("on the way", never "delivered").
    pub fn whisper_confirmed(&self) -> String {
        lead(&self.emotes.working, "Unterwegs.")
    }

    /// C2: posted in chat.
    pub fn chat_confirmed(&self) -> String {
        lead(&self.emotes.working, "Abgeliefert.")
    }

    /// H
    pub fn help(&self) -> String {
        trail(
            "!rat @wer text oder !rat chat @wer text.",
            &self.emotes.shake,
        )
    }

    pub fn reject(&self, reject: &Reject<'_>) -> String {
        let sleeping = &self.emotes.sleeping;
        let stern = &self.emotes.stern;
        match reject {
            Reject::Disabled => trail("Der Rattenkönig schläft.", sleeping),
            Reject::EmptyText => trail("Und was sollen wir tragen?", stern),
            Reject::TooLong { room } => trail(
                &format!("Zu schwer. Mehr als {room} Zeichen schleppen wir nicht."),
                stern,
            ),
            Reject::Multiline => trail("Eine Zeile reicht.", stern),
            Reject::SenderInterval => trail("Wir sind noch aus der Puste.", sleeping),
            Reject::SenderDaily => trail("Für heute reicht's.", sleeping),
            Reject::RecipientHourly { login } => {
                trail(&format!("@{login} hat erstmal genug Ratten."), stern)
            }
            Reject::ChatGlobal => trail("Der Chat hat erstmal genug von uns.", stern),
            Reject::Budget => trail("Alle Ratten sind ausgeflogen.", stern),
            Reject::UnknownRecipient { login } => trail(&format!("Wer soll @{login} sein?"), stern),
            Reject::ToSelf => trail("An dich selbst?", stern),
            Reject::Excluded => trail("Nö.", stern),
            Reject::GuardBlocked => trail("Der Rattenkönig sagt nein.", stern),
            Reject::GuardUnavailable => trail("Im Chat streiken wir gerade.", stern),
            Reject::RecipientBlocks { login } => {
                trail(&format!("@{login} macht nicht auf."), stern)
            }
            Reject::TwitchError => trail("Eine Ratte ist verschwunden.", stern),
        }
    }
}

/// `emote text`, or `text` without an emote.
fn lead(emote: &str, text: &str) -> String {
    if emote.is_empty() {
        text.to_owned()
    } else {
        format!("{emote} {text}")
    }
}

/// `text emote`, or `text` without an emote.
fn trail(text: &str, emote: &str) -> String {
    if emote.is_empty() {
        text.to_owned()
    } else {
        format!("{text} {emote}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_emotes_match_the_spec() {
        let emotes = RatEmotes::default();
        let c = Catalog::new(&emotes);
        assert_eq!(
            c.chat_delivery("x", "hi"),
            "Ratting @x, die Ratten haben was für dich: hi"
        );
        assert_eq!(
            c.whisper_delivery("hi"),
            "Ratting Die Ratten haben was für dich: hi"
        );
        assert_eq!(c.whisper_confirmed(), "Ratting Unterwegs.");
        assert_eq!(c.chat_confirmed(), "Ratting Abgeliefert.");
        assert_eq!(
            c.help(),
            "!rat @wer text oder !rat chat @wer text. RatShake"
        );
        assert_eq!(
            c.reject(&Reject::Disabled),
            "Der Rattenkönig schläft. ratBedge"
        );
        assert_eq!(
            c.reject(&Reject::TooLong { room: 12 }),
            "Zu schwer. Mehr als 12 Zeichen schleppen wir nicht. Ratgebod"
        );
        assert_eq!(
            c.reject(&Reject::RecipientBlocks { login: "x" }),
            "@x macht nicht auf. Ratgebod"
        );
        assert_eq!(
            c.reject(&Reject::SenderDaily),
            "Für heute reicht's. ratBedge"
        );
    }

    #[test]
    fn empty_emote_leaves_no_space() {
        let emotes = RatEmotes {
            working: String::new(),
            sleeping: String::new(),
            stern: String::new(),
            shake: String::new(),
        };
        let c = Catalog::new(&emotes);
        assert_eq!(c.whisper_confirmed(), "Unterwegs.");
        assert_eq!(c.reject(&Reject::Excluded), "Nö.");
    }
}
