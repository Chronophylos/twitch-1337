//! Shared bot/clanker login filters for 1337 tracker and emote usage flagging.

const CLANKERS: &[&str] = &[
    "supibot",
    "potatbotat",
    "streamelements",
    "koknuts",
    "thedagothur",
];

/// Returns true when `login` is a known third-party bot account ignored by 1337.
pub fn is_clanker(login: &str) -> bool {
    CLANKERS.contains(&login)
}

/// Returns true when usage from this sender should be stored with
/// `flagged = 1`. `deny_list` holds Twitch user ids (ADR-0021).
pub fn should_flag_usage(
    login: &str,
    user_id: &str,
    bot_username: &str,
    deny_list: &[String],
) -> bool {
    login == bot_username || is_clanker(login) || deny_list.iter().any(|d| d == user_id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn should_flag_usage_cases() {
        let deny = ["8".to_string()];
        // (login, user id, deny_list, expected): own bot login, builtin
        // clanker, deny-listed id under any login, normal chatter.
        let cases: &[(&str, &str, &[String], bool)] = &[
            ("mybot", "1", &[], true),
            ("supibot", "2", &[], true),
            ("renamedbot", "8", &deny, true),
            ("alice", "3", &deny, false),
        ];
        for &(login, user_id, deny_list, expected) in cases {
            assert_eq!(
                should_flag_usage(login, user_id, "mybot", deny_list),
                expected,
                "{login}"
            );
        }
    }
}
