use std::collections::HashMap;

/// Map whitespace-separated chat tokens to emote ids using an active-name index.
///
/// One output id per matching token, in chat order. Names are matched exactly
/// (case-sensitive). Tokens that do not appear in `active_names` are skipped.
pub fn match_usage_tokens(text: &str, active_names: &HashMap<String, String>) -> Vec<String> {
    text.split_whitespace()
        .filter_map(|token| active_names.get(token).cloned())
        .collect()
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::match_usage_tokens;

    #[test]
    fn matches_whole_case_sensitive_tokens_once_per_occurrence() {
        let map: HashMap<String, String> = [("Kappa", "e1"), ("Pog", "e2")]
            .map(|(n, id)| (n.into(), id.into()))
            .into();
        for (text, expected) in [
            ("hello Kappa world Pog", &["e1", "e2"][..]),
            ("Kappa Kappa", &["e1", "e1"]),
            ("Kappa123 xKappa", &[]),
            ("kappa", &[]),
        ] {
            assert_eq!(match_usage_tokens(text, &map), expected, "{text}");
        }
    }
}
