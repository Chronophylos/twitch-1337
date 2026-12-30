//! What an unasked line may not be. Judged on the text that would be sent.

use crate::util::is_invisible;

/// Whether another bot, or Twitch itself, could run `text` as a command. An
/// answer to a viewer starts with their name in chat, an unasked line does not.
///
/// `!` and `/` always count. Any other mark counts right before a letter, also
/// doubled (`$$alias`, `??help`) or with digits between (`$8ball`), so `$50`,
/// `#1`, `+1`, `-.-` and `...` stay text. Marks that often start normal text
/// never count: quotes, brackets, `@` (a name), `*` and `_` (`*hust*`), `<`
/// (`<3`) and the eyes of `:D`, `;P` and `=D`.
pub fn is_command(text: &str) -> bool {
    const NEVER: &str = "\"'()[]{}<@*_:;=";
    /// People double these themselves: `...ja`, `^^ja`.
    const NEVER_DOUBLED: &str = ".,^";
    /// They belong to a number: `-5grad`, `~20min`, `>3h`, `.5l`.
    const SIGNS: &str = "+-~>.,";
    let visible = visible(text);
    let mut rest = visible.trim_start().chars();
    let mark = match rest.next() {
        Some('!' | '/') => return true,
        Some(mark) if mark.is_ascii_punctuation() && !NEVER.contains(mark) => mark,
        _ => return false,
    };
    let mut rest = rest.as_str();
    if !NEVER_DOUBLED.contains(mark)
        && let Some(doubled) = rest.strip_prefix(mark)
    {
        rest = doubled;
    }
    // Supibot ignores spaces after it. For other marks, a space means text.
    if mark == '$' {
        rest = rest.trim_start();
    }
    if !SIGNS.contains(mark) {
        rest = rest.trim_start_matches(|c: char| c.is_ascii_digit());
    }
    rest.starts_with(char::is_alphabetic)
}

/// Whether Aurora has nothing to say. Models rarely send an empty answer, they
/// send `""`, `...`, `leer` or a remark in brackets like `(schweigt)`.
pub fn is_silence(text: &str) -> bool {
    /// They say something without a letter, digit or emoji. Twitch shows most of
    /// them as emotes.
    const REACTIONS: [&str; 18] = [
        ":)", ":-)", ":^)", ":(", ":-(", ">:(", ":/", ":-/", ":\\", ":-\\", ":|", ":-|", ";)",
        ";-)", ">(", ":>", "<]", "?",
    ];
    let visible = visible(text);
    let says_empty = visible
        .trim_matches(|c: char| !c.is_alphanumeric())
        .eq_ignore_ascii_case("leer");
    says_empty
        || is_remark(visible.trim())
        || !visible.chars().any(|c| c.is_alphanumeric() || is_emoji(c))
            && !visible.split_whitespace().any(|w| REACTIONS.contains(&w))
}

fn visible(text: &str) -> String {
    text.chars().filter(|c| !is_invisible(*c)).collect()
}

/// Nothing but words in one pair of brackets. Faces like `( ͡° ͜ʖ ͡°)` hold more
/// than words.
fn is_remark(text: &str) -> bool {
    let round = text.strip_prefix('(').and_then(|t| t.strip_suffix(')'));
    let square = || text.strip_prefix('[').and_then(|t| t.strip_suffix(']'));
    round.or_else(square).is_some_and(|inner| {
        inner
            .chars()
            .all(|c| c.is_alphabetic() || c.is_whitespace() || matches!(c, '.' | ','))
    })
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
            "$ suggest x",
            "$$ alias x",
            "$$alias x",
            "??help",
            "--play lied",
            "$8ball",
            "#8ball",
            "$\u{200B}$ alias",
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
            "$ 50 dafür",
            "$",
            "#1 im chat",
            "+1",
            "-5 grad",
            "- ja",
            "-.-",
            "~ 5 minuten",
            "? was",
            "?? ok",
            "-- ja",
            "...na gut",
            "^^ja",
            "-5grad",
            "~20min",
            "$$",
            "???",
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
            "(schweigt)",
            "(nichts)",
            "[silent]",
            "(keine Antwort)",
            "(sagt nichts, wartet...)",
            "\u{200B} (schweigt) ",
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
            "?",
            ":^)",
            ">:(",
            "( ͡° ͜ʖ ͡°)",
            "(o_o)",
            "(ja) und (nein)",
            "(leise) hallo",
            "schweigt",
        ] {
            assert!(!is_silence(said), "{said:?}");
        }
    }
}
