//! Every line the Rat posts or whispers (spec § Messages). Emotes are
//! separate words from the live `council.rat.emotes` knobs; an empty emote
//! leaves no stray space. Rat rejections never use the `reply_emotes` pools.
//!
//! The voice is Deadlock's Rat King: each delivery is carried by one of his
//! named rats ([`Courier`]), drawn fresh per delivery and never from the
//! sender, so the courier can't fingerprint anyone (ADR-0018).

use rand::seq::IndexedRandom as _;
use rand::{Rng, RngExt as _};

use crate::settings::council::RatEmotes;

/// The Rat King's Rat Swarm roster (deadlock.wiki, Rat King/Lore), minus
/// Rabies Ronnie, who is [`Courier::Ronnie`].
pub const ROSTER: &[&str] = &[
    "Abbi with an I",
    "Abby with a Y",
    "Achilles",
    "Ajax",
    "Ares",
    "Arizona",
    "Ash",
    "Aspen",
    "Auggie",
    "Big Sal",
    "Bitin' Mike",
    "Blaine",
    "Bobby",
    "Bobby Detroit",
    "Boone",
    "Bruce",
    "Calhoun",
    "Caliope",
    "Carl",
    "2nd Carl",
    "Carlito",
    "Cash",
    "Cathy with a C",
    "Charlotte",
    "Chester",
    "Chubs",
    "Chuck",
    "Cumin",
    "Cupcake",
    "Dane",
    "Dante",
    "Dax",
    "Denise",
    "Dillon",
    "Donna",
    "Donovan",
    "Dutch",
    "Eddie",
    "Eli",
    "Erika",
    "Fat Face",
    "Frankie",
    "Freddie",
    "Gene",
    "George",
    "Gomez",
    "Gumdrop",
    "Hector",
    "Helen",
    "Hera",
    "Ingrid",
    "Jackie",
    "Jacques",
    "Jake",
    "Jamenez",
    "Jane",
    "Jasmine",
    "Jasper",
    "Jessie",
    "Jimmy",
    "Jimmy T",
    "Junior",
    "Kathy with a K",
    "Kelly",
    "Kingston",
    "Knick-Knack",
    "Kulas",
    "Levi",
    "Lexington",
    "Lilia",
    "Little Sal",
    "Liv",
    "Lou",
    "Louie",
    "Louise",
    "Mango",
    "Marcus",
    "Margot",
    "Matt",
    "Miguel",
    "Mildred",
    "Mocha",
    "Monty",
    "Nacho",
    "New Guy",
    "Nick",
    "Nutmeg",
    "Odie",
    "Oregano",
    "Palomo",
    "Paul",
    "Peanut",
    "Phoebe",
    "Phillip",
    "Polka Dot",
    "Potato",
    "Prosecco",
    "Pumpkin",
    "Rainbow",
    "Regianno",
    "Reginald",
    "Reno",
    "Rodrigo",
    "Rokko",
    "Sam",
    "Sanchez",
    "Sarah",
    "Snub Nose Molly",
    "Soda-Pop",
    "Stabbin' Mike",
    "Stuart",
    "Switchblade Mac",
    "TJ",
    "Tomaso",
    "Two-shoe Greg",
    "Valerie",
    "Vince",
    "Vino",
    "Wally",
    "Widget",
    "Zero",
];

/// His named gangs and the rats he sends in packs (Rat Swarm voice lines),
/// each with the verb that agrees with it.
pub const CREWS: &[&str] = &[
    "Die Pantegana Boys bringen",
    "Die Scarlito Sisters bringen",
    "Die Pendleton-Familie bringt",
    "Die Devens Brothers bringen",
    "Die Jasper-Cousins bringen",
    "Die McMullen Gang bringt",
    "Jimmy T und die Silver Bullet Crew bringen",
    "Bobby Detroit und seine Crew bringen",
    "Switchblade Mac und seine Crew bringen",
    "Gumdrops ganzes Polycule bringt",
    "Hera und ihre Pals bringen",
    "Kulas und die ganze Familie bringen",
    "Potato und seine ganze Familie bringen",
    "Mocha, Cash und Blaine bringen",
    "Cupcake, Rokko und Sanchez bringen",
    "Prosecco und Regianno bringen",
    "Bruce und Carlito bringen",
    "Dax und Phoebe bringen",
    "Zero und Polka Dot bringen",
];

/// One in this many deliveries is Rabies Ronnie's.
const RONNIE_ODDS: u32 = 50;
/// Of the rest, one in this many is a crew's.
const CREW_ODDS: u32 = 10;

/// Who carries one delivery.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Courier {
    Rat(&'static str),
    /// "I got a whole lotta rats, baby!"
    Crew(&'static str),
    /// "Rabies Ronnie has a gift for ya: Surprise, it's rabies!"
    Ronnie,
}

impl Courier {
    pub fn pick<R: Rng + ?Sized>(rng: &mut R) -> Self {
        if rng.random_ratio(1, RONNIE_ODDS) {
            return Self::Ronnie;
        }
        if rng.random_ratio(1, CREW_ODDS) {
            return CREWS
                .choose(rng)
                .map_or(Self::Ronnie, |crew| Self::Crew(crew));
        }
        ROSTER
            .choose(rng)
            .map_or(Self::Ronnie, |name| Self::Rat(name))
    }

    /// Every courier a delivery can carry.
    pub fn all() -> impl Iterator<Item = Self> {
        ROSTER
            .iter()
            .map(|name| Self::Rat(name))
            .chain(CREWS.iter().map(|crew| Self::Crew(crew)))
            .chain([Self::Ronnie])
    }

    /// The courier whose frame `width` measures widest, so a length check
    /// against it holds for every courier.
    pub fn widest(width: impl Fn(Self) -> usize) -> Self {
        Self::all()
            .max_by_key(|&c| width(c))
            .unwrap_or(Self::Ronnie)
    }

    /// `<courier phrase>: <text>`
    fn carries(self, text: &str) -> String {
        match self {
            Self::Rat(name) => format!("{name} bringt dir was aus Ratannia: {text}"),
            Self::Crew(crew) => {
                format!("Ich hab 'ne ganze Menge Ratten, Baby! {crew} dir: {text}")
            }
            Self::Ronnie => format!(
                "Rabies Ronnie hat ein Geschenk für dich. Überraschung, es ist Tollwut! Und: {text}"
            ),
        }
    }
}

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
    pub fn chat_delivery(&self, courier: Courier, login: &str, text: &str) -> String {
        lead(
            &self.emotes.working,
            &format!("@{login}, {}", courier.carries(text)),
        )
    }

    /// D2, whispered to the recipient.
    pub fn whisper_delivery(&self, courier: Courier, text: &str) -> String {
        lead(&self.emotes.working, &courier.carries(text))
    }

    /// C1: whisper handed to Twitch ("on the way", never "delivered").
    pub fn whisper_confirmed(&self) -> String {
        lead(
            &self.emotes.working,
            "Twitch hat die Flüsternachricht angenommen. Ob sie ankommt, erfahren wir nicht.",
        )
    }

    /// C2: chat send attempted, with no delivery receipt.
    pub fn chat_confirmed(&self) -> String {
        lead(
            &self.emotes.working,
            "Wir haben versucht, deine Nachricht im Chat zu posten.",
        )
    }

    /// H: private and public delivery syntax.
    pub fn help(&self) -> String {
        trail(
            "Flüstere uns !rat @user <text> für eine private Nachricht oder !rat chat @user <text> für den öffentlichen Chat. \
             Wir geben deinen Namen nicht weiter. Antworten sind nicht möglich.",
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
                &format!(
                    "Zu schwer für die Ratten. Limit: {room} (im Chat in Bytes, beim Flüstern in Zeichen)."
                ),
                stern,
            ),
            Reject::Multiline => trail("Schreib die Nachricht in eine einzige Zeile.", stern),
            Reject::SenderInterval => trail("Wir sind noch aus der Puste.", sleeping),
            Reject::SenderDaily => trail("Für heute reicht's.", sleeping),
            Reject::RecipientHourly { login } => {
                trail(&format!("@{login} hat erstmal genug Ratten."), stern)
            }
            Reject::ChatGlobal => trail("Der Chat hat erstmal genug von uns.", stern),
            Reject::Budget => trail("Alle drei Millionen sind unterwegs.", stern),
            Reject::UnknownRecipient { login } => trail(
                &format!("Wir haben @{login} auf Twitch nicht gefunden."),
                stern,
            ),
            Reject::ToSelf => trail("Dir selbst kannst du keine Ratte schicken.", stern),
            Reject::Excluded => trail("An diesen Account liefern wir keine Rattenpost.", stern),
            Reject::GuardBlocked => trail(
                "Der Rattenkönig lässt diesen Text nicht in den Chat.",
                stern,
            ),
            Reject::GuardUnavailable => trail(
                "Wir können den Text gerade nicht prüfen und posten ihn deshalb nicht.",
                stern,
            ),
            Reject::RecipientBlocks { login } => trail(
                &format!("@{login} nimmt keine Flüsternachrichten von uns an."),
                stern,
            ),
            Reject::TwitchError => trail(
                "Twitch-Fehler. Wir können den Versand nicht bestätigen.",
                stern,
            ),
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
    fn each_line_carries_its_emote_in_place() {
        let emotes = RatEmotes {
            working: "W".into(),
            sleeping: "Z".into(),
            stern: "T".into(),
            shake: "H".into(),
        };
        let c = Catalog::new(&emotes);
        let d1 = c.chat_delivery(Courier::Rat("Big Sal"), "x", "hi");
        assert!(
            d1.starts_with("W @x, Big Sal ") && d1.ends_with(" hi"),
            "{d1}"
        );
        let d2 = c.whisper_delivery(Courier::Ronnie, "hi");
        assert!(
            d2.starts_with("W Rabies Ronnie ") && d2.ends_with(" hi"),
            "{d2}"
        );
        assert!(c.whisper_confirmed().starts_with("W "));
        assert!(c.chat_confirmed().starts_with("W "));
        assert!(c.help().ends_with(" H"));
        assert!(c.reject(&Reject::Disabled).ends_with(" Z"));
        assert!(c.reject(&Reject::SenderDaily).ends_with(" Z"));
        let r3 = c.reject(&Reject::TooLong { room: 12 });
        assert!(r3.contains(" 12 ") && r3.ends_with(" T"), "{r3}");
        let r14 = c.reject(&Reject::RecipientBlocks { login: "x" });
        assert!(r14.starts_with("@x ") && r14.ends_with(" T"), "{r14}");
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
        for line in [c.whisper_confirmed(), c.reject(&Reject::Excluded)] {
            assert_eq!(line, line.trim(), "stray space: {line:?}");
        }
    }

    #[test]
    fn ronnie_is_rare_and_every_courier_gets_picked() {
        use rand::SeedableRng as _;
        let mut rng = rand::rngs::SmallRng::seed_from_u64(1337);
        let picks: Vec<Courier> = (0..40_000).map(|_| Courier::pick(&mut rng)).collect();
        let ronnie = picks.iter().filter(|&&c| c == Courier::Ronnie).count();
        assert!((500..1100).contains(&ronnie), "Ronnie {ronnie}/40000");
        for courier in Courier::all() {
            assert!(picks.contains(&courier), "{courier:?} never picked");
        }
    }
}
