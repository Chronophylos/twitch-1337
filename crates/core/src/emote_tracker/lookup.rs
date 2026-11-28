use std::borrow::Cow;

use eyre::Result;
use rusqlite::Connection;

use super::db::{get_emote, resolve_active_name};
use super::format::format_berlin_millis;
use super::types::{EmoteRow, SetEventKind, SetEventRow};

/// User-facing wording for this module.
pub mod msg {
    use std::fmt::Display;

    pub const USAGE: &str = "Benutzung: !e <Name, ID oder https://7tv.app/emotes/…>";
    pub const NOT_FOUND: &str = "Emote nicht gefunden";

    pub fn no_history(name: impl Display, id: impl Display) -> String {
        format!("{name} ({id}) noch keine Set-History")
    }
    pub fn bootstrap(name: impl Display, id: impl Display, when: impl Display) -> String {
        format!("{name} ({id}) war schon da als Tracking anfing ({when})")
    }
    /// `verb` is one of the lifecycle verbs in `format::msg`.
    pub fn change(
        name: impl Display,
        id: impl Display,
        verb: impl Display,
        by: impl Display,
        when: impl Display,
    ) -> String {
        format!("{name} ({id}) {verb} von {by} am {when}")
    }
}

pub enum EmoteQueryParse<'a> {
    Missing,
    Query(Cow<'a, str>),
}

pub fn parse_emote_query<'a>(args: &'a [&'a str]) -> EmoteQueryParse<'a> {
    if args.is_empty() {
        return EmoteQueryParse::Missing;
    }
    let query = if args.len() == 1 {
        Cow::Borrowed(args[0].trim())
    } else {
        Cow::Owned(args.join(" ").trim().to_owned())
    };
    EmoteQueryParse::Query(query)
}

fn looks_like_emote_id(s: &str) -> bool {
    s.len() == 24 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn extract_id_from_7tv_url(s: &str) -> Option<String> {
    let lower = s.to_ascii_lowercase();
    let prefix = "7tv.app/emotes/";
    let idx = lower.find(prefix)?;
    let rest = &s[idx + prefix.len()..];
    let id: String = rest.chars().take_while(char::is_ascii_hexdigit).collect();
    if id.len() == 24 { Some(id) } else { None }
}

pub fn resolve_emote_query(conn: &Connection, query: &str) -> Result<Option<EmoteRow>> {
    let q = query.trim();
    if q.is_empty() {
        return Ok(None);
    }

    // 1. Raw 7TV emote id
    if looks_like_emote_id(q) {
        return get_emote(conn, q);
    }

    // 2. 7TV URL containing an emote id
    if let Some(id) = extract_id_from_7tv_url(q) {
        return get_emote(conn, &id);
    }

    // 3. Active name
    if let Some(row) = resolve_active_name(conn, q)? {
        return Ok(Some(row));
    }

    // 4. Inactive channel tombstone name
    if let Some(row) = super::db::get_inactive_channel_emote_by_name(conn, q)? {
        return Ok(Some(row));
    }

    // 5. Latest set_events spelling
    if let Some(id) = super::db::latest_emote_id_for_name_in_events(conn, q)? {
        return get_emote(conn, &id);
    }

    // 6. Global-only FK rows come last so channel renames and tombstones win.
    if let Some(row) = super::db::get_global_emote_by_name(conn, q)? {
        return Ok(Some(row));
    }

    Ok(None)
}

pub fn format_emote_chat_reply(emote: &EmoteRow, lifecycle: Option<&SetEventRow>) -> String {
    let name = &emote.name;
    let id = &emote.emote_id;
    let Some(event) = lifecycle else {
        return msg::no_history(name, id);
    };
    let when = format_berlin_millis(event.at);
    match event.kind {
        SetEventKind::Bootstrap => msg::bootstrap(name, id, when),
        SetEventKind::Add | SetEventKind::Remove | SetEventKind::Rename => {
            let verb = super::format::lifecycle_verb(event.kind).unwrap_or_default();
            let by = super::format::format_set_event_by(event);
            msg::change(name, id, verb, by, when)
        }
        SetEventKind::Gap => msg::no_history(name, id),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::Connection;

    use super::super::db::{ensure_global_emotes, insert_set_event, upsert_emote};
    use super::super::format::msg as fmt_msg;
    use super::super::schema::migrate;
    use super::super::types::NewSetEvent;

    fn seed_kappa_bootstrap(conn: &Connection, at: i64) {
        const ID: &str = "0123456789abcdef01234567";
        migrate(conn).unwrap();
        upsert_emote(conn, ID, "Kappa", true, at).unwrap();
        insert_set_event(
            conn,
            &NewSetEvent {
                at,
                kind: SetEventKind::Bootstrap,
                emote_id: Some(ID.into()),
                old_name: None,
                new_name: Some("Kappa".into()),
                actor_7tv_id: None,
                actor_username: None,
                actor_display_name: None,
                gap_from: None,
                gap_to: None,
                requester_login: None,
                requester_twitch_id: None,
                via: None,
                attribution_method: None,
            },
        )
        .unwrap();
    }

    fn lifecycle(
        emote_id: &str,
        kind: SetEventKind,
        old_name: Option<&str>,
        new_name: Option<&str>,
    ) -> NewSetEvent {
        NewSetEvent {
            at: 2,
            kind,
            emote_id: Some(emote_id.into()),
            old_name: old_name.map(Into::into),
            new_name: new_name.map(Into::into),
            actor_7tv_id: None,
            actor_username: None,
            actor_display_name: None,
            gap_from: None,
            gap_to: None,
            requester_login: None,
            requester_twitch_id: None,
            via: None,
            attribution_method: None,
        }
    }

    #[test]
    fn parse_emote_query_missing_or_joined_with_space() {
        assert!(matches!(parse_emote_query(&[]), EmoteQueryParse::Missing));
        for (args, expected) in [
            (&["Kappa"][..], "Kappa"),
            (&["my", "emote"][..], "my emote"),
        ] {
            match parse_emote_query(args) {
                EmoteQueryParse::Query(q) => assert_eq!(q, expected),
                _ => panic!("expected query for {args:?}"),
            }
        }
    }

    #[test]
    fn unknown_24_hex_id_returns_none_without_name_fallback() {
        const KNOWN_ID: &str = "0123456789abcdef01234567";
        const UNKNOWN_ID: &str = "fedcba9876543210fedcba98";
        let conn = Connection::open_in_memory().unwrap();
        seed_kappa_bootstrap(&conn, 100);
        assert_eq!(
            resolve_emote_query(&conn, KNOWN_ID).unwrap().unwrap().name,
            "Kappa"
        );
        assert!(
            resolve_emote_query(&conn, UNKNOWN_ID).unwrap().is_none(),
            "missing 24-hex id must not fall through to name resolution"
        );
    }

    #[test]
    fn resolve_by_raw_id_and_url() {
        const ID: &str = "0123456789abcdef01234567";
        let conn = Connection::open_in_memory().unwrap();
        seed_kappa_bootstrap(&conn, 100);
        let row = resolve_emote_query(&conn, ID).unwrap().unwrap();
        assert_eq!(row.emote_id, ID);
        let url = resolve_emote_query(&conn, &format!("https://7tv.app/emotes/{ID}"))
            .unwrap()
            .unwrap();
        assert_eq!(url.emote_id, ID);
    }

    #[test]
    fn resolve_by_http_url_and_trailing_slash() {
        const ID: &str = "0123456789abcdef01234567";
        let conn = Connection::open_in_memory().unwrap();
        seed_kappa_bootstrap(&conn, 100);
        for url in [
            format!("http://7tv.app/emotes/{ID}"),
            format!("https://7tv.app/emotes/{ID}/"),
        ] {
            let row = resolve_emote_query(&conn, &url).unwrap().unwrap();
            assert_eq!(row.emote_id, ID);
        }
    }

    #[test]
    fn resolve_by_active_name() {
        let conn = Connection::open_in_memory().unwrap();
        seed_kappa_bootstrap(&conn, 100);
        let row = resolve_emote_query(&conn, "Kappa").unwrap().unwrap();
        assert_eq!(row.name, "Kappa");
    }

    #[test]
    fn resolve_by_tombstone_name() {
        const ID: &str = "0123456789abcdef01234567";
        let conn = Connection::open_in_memory().unwrap();
        migrate(&conn).unwrap();
        upsert_emote(&conn, ID, "Retired", false, 1).unwrap();
        insert_set_event(
            &conn,
            &lifecycle(ID, SetEventKind::Remove, Some("Retired"), None),
        )
        .unwrap();
        let row = resolve_emote_query(&conn, "Retired").unwrap().unwrap();
        assert_eq!(row.emote_id, ID);
    }

    #[test]
    fn renamed_channel_spelling_wins_over_global_name_collision() {
        const ID: &str = "0123456789abcdef01234567";
        const GLOBAL_ID: &str = "fedcba9876543210fedcba98";
        let conn = Connection::open_in_memory().unwrap();
        migrate(&conn).unwrap();
        upsert_emote(&conn, ID, "Current", true, 1).unwrap();
        insert_set_event(
            &conn,
            &lifecycle(ID, SetEventKind::Rename, Some("Shared"), Some("Current")),
        )
        .unwrap();
        ensure_global_emotes(
            &conn,
            &[crate::emote_tracker::GlobalCatalogEmote {
                id: GLOBAL_ID.into(),
                name: "Shared".into(),
            }],
            3,
        )
        .unwrap();

        let row = resolve_emote_query(&conn, "Shared").unwrap().unwrap();
        assert_eq!(row.emote_id, ID);
    }

    #[test]
    fn channel_tombstone_wins_over_global_name_collision() {
        const ID: &str = "0123456789abcdef01234567";
        const GLOBAL_ID: &str = "fedcba9876543210fedcba98";
        let conn = Connection::open_in_memory().unwrap();
        migrate(&conn).unwrap();
        upsert_emote(&conn, ID, "Shared", false, 1).unwrap();
        insert_set_event(
            &conn,
            &lifecycle(ID, SetEventKind::Remove, Some("Shared"), None),
        )
        .unwrap();
        ensure_global_emotes(
            &conn,
            &[crate::emote_tracker::GlobalCatalogEmote {
                id: GLOBAL_ID.into(),
                name: "Shared".into(),
            }],
            3,
        )
        .unwrap();

        let row = resolve_emote_query(&conn, "Shared").unwrap().unwrap();
        assert_eq!(row.emote_id, ID);
    }

    #[test]
    fn global_only_name_resolves_after_channel_history_tiers() {
        const GLOBAL_ID: &str = "fedcba9876543210fedcba98";
        let conn = Connection::open_in_memory().unwrap();
        migrate(&conn).unwrap();
        ensure_global_emotes(
            &conn,
            &[crate::emote_tracker::GlobalCatalogEmote {
                id: GLOBAL_ID.into(),
                name: "Global".into(),
            }],
            1,
        )
        .unwrap();

        let row = resolve_emote_query(&conn, "Global").unwrap().unwrap();
        assert_eq!(row.emote_id, GLOBAL_ID);
    }

    #[test]
    fn resolve_by_events_spelling_when_not_in_catalog_name() {
        const ID: &str = "0123456789abcdef01234567";
        let conn = Connection::open_in_memory().unwrap();
        migrate(&conn).unwrap();
        upsert_emote(&conn, ID, "Current", true, 1).unwrap();
        insert_set_event(
            &conn,
            &NewSetEvent {
                at: 2,
                kind: SetEventKind::Rename,
                emote_id: Some(ID.into()),
                old_name: Some("Ancient".into()),
                new_name: Some("Current".into()),
                actor_7tv_id: None,
                actor_username: None,
                actor_display_name: None,
                gap_from: None,
                gap_to: None,
                requester_login: None,
                requester_twitch_id: None,
                via: None,
                attribution_method: None,
            },
        )
        .unwrap();
        let row = resolve_emote_query(&conn, "Ancient").unwrap().unwrap();
        assert_eq!(row.emote_id, ID);
    }

    #[test]
    fn format_bootstrap_add_remove_copy() {
        const ID: &str = "0123456789abcdef01234567";
        let emote = EmoteRow {
            emote_id: ID.into(),
            name: "Kappa".into(),
            active: true,
            updated_at: 0,
        };
        let at = 1_736_000_000_000_i64;
        let when = format_berlin_millis(at);
        let bootstrap = SetEventRow {
            id: 1,
            at,
            kind: SetEventKind::Bootstrap,
            emote_id: Some(ID.into()),
            old_name: None,
            new_name: Some("Kappa".into()),
            actor_7tv_id: None,
            actor_username: None,
            actor_display_name: None,
            gap_from: None,
            gap_to: None,
            requester_login: None,
            requester_twitch_id: None,
            via: None,
            attribution_method: None,
        };
        assert_eq!(
            format_emote_chat_reply(&emote, Some(&bootstrap)),
            msg::bootstrap("Kappa", ID, &when)
        );
        let add = SetEventRow {
            kind: SetEventKind::Add,
            actor_display_name: Some("Mod User".into()),
            actor_username: Some("moduser".into()),
            actor_7tv_id: Some("a7".into()),
            ..bootstrap.clone()
        };
        assert_eq!(
            format_emote_chat_reply(&emote, Some(&add)),
            msg::change("Kappa", ID, fmt_msg::ADDED, "Mod User", &when)
        );
        let add_unknown = SetEventRow {
            actor_display_name: None,
            actor_username: None,
            actor_7tv_id: None,
            ..add
        };
        assert_eq!(
            format_emote_chat_reply(&emote, Some(&add_unknown)),
            msg::change("Kappa", ID, fmt_msg::ADDED, fmt_msg::UNKNOWN_ACTOR, &when)
        );
        let remove = SetEventRow {
            kind: SetEventKind::Remove,
            ..add_unknown
        };
        assert_eq!(
            format_emote_chat_reply(&emote, Some(&remove)),
            msg::change("Kappa", ID, fmt_msg::REMOVED, fmt_msg::UNKNOWN_ACTOR, &when)
        );
        let attributed = SetEventRow {
            kind: SetEventKind::Add,
            actor_display_name: Some("PotatBotat".into()),
            actor_username: Some("potatbotat".into()),
            actor_7tv_id: Some("potat".into()),
            requester_login: Some("emotefan".into()),
            via: Some("potatbotat".into()),
            attribution_method: Some("potat_history".into()),
            ..bootstrap.clone()
        };
        assert_eq!(
            format_emote_chat_reply(&emote, Some(&attributed)),
            msg::change("Kappa", ID, fmt_msg::ADDED, fmt_msg::via("emotefan"), &when)
        );
        let rename = SetEventRow {
            kind: SetEventKind::Rename,
            actor_display_name: Some("Mod User".into()),
            actor_username: Some("moduser".into()),
            actor_7tv_id: Some("a7".into()),
            requester_login: None,
            via: None,
            attribution_method: None,
            ..bootstrap
        };
        assert_eq!(
            format_emote_chat_reply(&emote, Some(&rename)),
            msg::change("Kappa", ID, fmt_msg::RENAMED, "Mod User", &when)
        );
        assert_eq!(
            format_emote_chat_reply(&emote, None),
            msg::no_history("Kappa", ID)
        );
    }
}
