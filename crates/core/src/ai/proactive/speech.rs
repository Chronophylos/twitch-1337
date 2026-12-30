//! What an unasked line may not be. Judged on the text that would be sent.

use crate::util::is_invisible;

/// Whether another bot, or Twitch itself, could run `text` as a command. An
/// answer to a viewer starts with their name in chat, an unasked line does not.
///
/// `!` and `/` always count. Any other mark counts right before a letter, so
/// `$50`, `#1`, `+1`, `-.-` and `...` stay text. Marks that often start normal
/// text never count: quotes, brackets, `@` (a name), `*` and `_` (`*hust*`),
/// `<` (`<3`) and the eyes of `:D`, `;P` and `=D`.
pub fn is_command(text: &str) -> bool {
    const NEVER: &str = "\"'()[]{}<@*_:;=";
    let mut visible = text
        .chars()
        .filter(|c| !is_invisible(*c))
        .skip_while(|c| c.is_whitespace());
    match visible.next() {
        Some('!' | '/') => true,
        Some(mark) if mark.is_ascii_punctuation() && !NEVER.contains(mark) => {
            visible.next().is_some_and(char::is_alphabetic)
        }
        _ => false,
    }
}

/// Whether Aurora has nothing to say. Models rarely send an empty answer, they
/// send `""`, `...` or `(leer)`.
pub fn is_silence(text: &str) -> bool {
    /// Twitch shows these as emotes. Those with a letter or digit are text
    /// anyway.
    const EMOTICONS: [&str; 15] = [
        ":)", ":-)", ":(", ":-(", ":/", ":-/", ":\\", ":-\\", ":|", ":-|", ";)", ";-)", ">(", ":>",
        "<]",
    ];
    let visible: String = text.chars().filter(|c| !is_invisible(*c)).collect();
    let says_empty = visible
        .trim_matches(|c: char| !c.is_alphanumeric())
        .eq_ignore_ascii_case("leer");
    says_empty
        || !visible.chars().any(|c| c.is_alphanumeric() || is_emoji(c))
            && !visible.split_whitespace().any(|w| EMOTICONS.contains(&w))
}

/// Blocks with emoji in them. They also hold arrows and other symbols, which are
/// better sent than lost.
fn is_emoji(c: char) -> bool {
    matches!(
        c,
        '\u{203C}' | '\u{2049}' | '\u{2190}'..='\u{21FF}' | '\u{2300}'..='\u{23FF}'
            | '\u{25A0}'..='\u{27BF}' | '\u{2900}'..='\u{297F}' | '\u{2B00}'..='\u{2BFF}'
            | '\u{3030}' | '\u{303D}' | '\u{1F000}'..='\u{1FAFF}'
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commands_of_any_bot_are_recognized() {
        for command in [
            "!gamba all",
            "! gamba all",
            "!1337",
            "/ban bob 600",
            "/me tanzt",
            ".timeout bob",
            "$suggest x",
            "#ping",
            "?help",
            "-play lied",
            "+rep bob",
            "~help",
            "%x",
            "&x",
            ",help",
            "|x",
            ">x",
            "^x",
            "\\x",
            "`x",
            "$übung",
            "  !gamba",
            "\u{E0000}!gamba",
            "\u{200B} \u{FEFF}$suggest x",
            "$\u{200D}suggest x",
            "\u{2800}/ban bob",
        ] {
            assert!(is_command(command), "{command:?}");
        }
        for text in [
            "ich nicht",
            ":)",
            ":D",
            ";P",
            "=D",
            "<3 bob",
            ">_>",
            ">:(",
            "^^ ja",
            "...",
            "... na gut",
            ".5 reicht",
            "\"wort\" sagt er",
            "'n abend",
            "@name moin",
            "@bob !gamba",
            "(leise)",
            "[zensiert]",
            "*hust*",
            "_so_",
            "$50 dafür",
            "#1 im chat",
            "+1",
            "-5 grad",
            "- ja",
            "-.-",
            "~ 5 minuten",
            "? was",
            "nimm !gamba all",
            "",
        ] {
            assert!(!is_command(text), "{text:?}");
        }
    }

    #[test]
    fn only_visible_words_and_emotes_are_said() {
        for silence in [
            "",
            " ",
            "\"\"",
            "''",
            "...",
            "…",
            "-",
            "?!",
            "()",
            "\u{200B}",
            "\u{E0000}",
            "leer",
            "Leer.",
            "(leer)",
            "[leer]",
            "\"leer\"",
            "*leer*",
            "„leer“",
            "( leer )",
        ] {
            assert!(is_silence(silence), "{silence:?}");
        }
        for said in [
            "ja",
            "?? ok",
            "7",
            "ß",
            "PepeLa",
            ":)",
            "... :/",
            "💀",
            "❤\u{FE0F}",
            "✨",
            "🇩🇪",
            "leere",
            "der Tank ist leer",
            "leer leer",
        ] {
            assert!(!is_silence(said), "{said:?}");
        }
    }
}
