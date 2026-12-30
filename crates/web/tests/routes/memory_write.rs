//! Integration tests for the `/memory/*` write/create/delete routes (Task 6).
//!
//! Drives `build_router` directly via `tower::ServiceExt::oneshot`. Sessions
//! pre-seeded so require_mod admits without an OAuth round-trip; the fixed
//! test clock keeps them inside the recheck window, so no recheck runs.

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, header};
use tempfile::TempDir;
use tower::ServiceExt as _;
use twitch_1337_core::ai::memory::store::UserIdentity;
use twitch_1337_core::ai::memory::types::FileKind;
use twitch_1337_web::WebState;
use twitch_1337_web::build_router;

use super::helpers;
use helpers::{
    admin_helix, build_state_with_dirs, cookie_header, insert_session, insert_session_as,
    install_crypto,
};

/// `(state, signed_sid, signed_csrf, bare_csrf, _td_pings, _td_memory)`.
/// `signed_csrf` is what the browser would send as the `tw1337_csrf` cookie
/// after signed-add by the OAuth callback; `bare_csrf` is the user-visible
/// value that goes into the `_csrf` form field or `X-Csrf-Token` header.
async fn authed_setup() -> (WebState, String, String, String, TempDir, TempDir) {
    install_crypto();
    let user_id = "9001";
    let helix = admin_helix(user_id);
    let (state, td_pings, td_memory) = build_state_with_dirs(helix).await;
    let (sid, csrf, bare_csrf) = insert_session(&state, user_id, "admin");
    (state, sid, csrf, bare_csrf, td_pings, td_memory)
}

async fn body_string(res: axum::http::Response<Body>) -> String {
    let bytes = to_bytes(res.into_body(), 1024 * 1024).await.unwrap();
    String::from_utf8(bytes.to_vec()).unwrap()
}

fn post_form(uri: &str, sid: &str, csrf: &str, body: String) -> Request<Body> {
    Request::builder()
        .method("POST")
        .uri(uri)
        .header(header::COOKIE, cookie_header(sid, csrf))
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from(body))
        .unwrap()
}

fn read_audit_lines(td_memory: &TempDir) -> Vec<serde_json::Value> {
    let path = td_memory.path().join("memory_audit.log");
    let body = std::fs::read_to_string(&path).expect("memory_audit.log exists");
    body.lines()
        .map(|l| serde_json::from_str(l).expect("audit line is valid json"))
        .collect()
}

#[tokio::test]
async fn save_soul_written_when_mtime_matches_and_audited() {
    let (state, sid, csrf, bare_csrf, _tdp, td_memory) = authed_setup().await;
    let mtime = state
        .memory_store
        .current_mtime(&FileKind::Soul)
        .await
        .unwrap();
    let body = format!(
        "_csrf={csrf}&mtime={mtime}&body=fresh%0D%0Asoul%0Dbody",
        csrf = urlencoding::encode(&bare_csrf),
    );
    let app = build_router(state.clone());
    let res = app
        .oneshot(post_form("/memory/soul", &sid, &csrf, body))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::SEE_OTHER);
    let mf = state.memory_store.read_kind(&FileKind::Soul).await.unwrap();
    assert!(mf.body.contains("fresh\nsoul\nbody"));
    assert!(!mf.body.contains('\r'));

    let lines = read_audit_lines(&td_memory);
    assert_eq!(lines.len(), 1);
    let e = &lines[0];
    assert_eq!(e["op"], "write");
    assert_eq!(e["kind"], "soul");
    assert_eq!(e["result"], "ok");
    assert_eq!(e["actor_id"], "9001");
    assert_eq!(e["actor_login"], "admin");
    assert_eq!(e["body_bytes"], "fresh\nsoul\nbody".len());
    assert_eq!(
        e["mtime_before"], mtime,
        "mtime_before must echo the submitted token"
    );
    assert!(
        e["mtime_after"].is_number(),
        "mtime_after must be the post-write on-disk mtime"
    );
}

#[tokio::test]
async fn save_soul_409_on_stale_mtime() {
    let (state, sid, csrf, bare_csrf, _tdp, td_memory) = authed_setup().await;
    // Bump SOUL.md so the stored mtime is non-zero, then submit a form
    // pretending the user opened the page when SOUL.md didn't exist (mtime=0).
    state
        .memory_store
        .write(&FileKind::Soul, "current-on-disk", UserIdentity::default())
        .await
        .unwrap();
    let body = format!(
        "_csrf={csrf}&mtime=0&body=user-draft-body",
        csrf = urlencoding::encode(&bare_csrf),
    );
    let app = build_router(state.clone());
    let res = app
        .oneshot(post_form("/memory/soul", &sid, &csrf, body))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::CONFLICT);
    let html = body_string(res).await;
    assert!(
        html.contains("current-on-disk"),
        "conflict page must show current body; got {html}"
    );
    assert!(
        html.contains("user-draft-body"),
        "conflict page must preserve user draft; got {html}"
    );
    // Disk must NOT have been overwritten.
    let mf = state.memory_store.read_kind(&FileKind::Soul).await.unwrap();
    assert!(mf.body.contains("current-on-disk"));
    assert!(!mf.body.contains("user-draft-body"));

    let lines = read_audit_lines(&td_memory);
    assert_eq!(lines.len(), 1);
    assert_eq!(lines[0]["op"], "write");
    assert_eq!(lines[0]["result"], "conflict");
    assert!(
        lines[0].get("body_bytes").is_none(),
        "conflict persisted nothing, so body_bytes must be omitted"
    );
    assert_eq!(
        lines[0]["mtime_before"], 0,
        "mtime_before echoes the stale token the form submitted"
    );
}

#[tokio::test]
async fn create_state_reserved_slug_rejected() {
    let (state, sid, csrf, bare_csrf, _tdp, _tdm) = authed_setup().await;
    let body = format!(
        "_csrf={csrf}&slug=new&body=anything",
        csrf = urlencoding::encode(&bare_csrf),
    );
    let app = build_router(state.clone());
    let res = app
        .oneshot(post_form("/memory/scratch", &sid, &csrf, body))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    let listed = state.memory_store.list_scratch().await.unwrap();
    assert!(
        listed
            .iter()
            .all(|f| !matches!(&f.kind, FileKind::Scratch { slug } if slug == "new")),
        "reserved slug must not have produced a file"
    );
}

#[tokio::test]
async fn create_state_round_trip_and_audited() {
    let (state, sid, csrf, bare_csrf, _tdp, td_memory) = authed_setup().await;
    let body = format!(
        "_csrf={csrf}&slug=quiz&body=score%3A%201%0D%0Around%3A%202",
        csrf = urlencoding::encode(&bare_csrf),
    );
    let app = build_router(state.clone());
    let res = app
        .oneshot(post_form("/memory/scratch", &sid, &csrf, body))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::SEE_OTHER);
    let location = res
        .headers()
        .get(header::LOCATION)
        .unwrap()
        .to_str()
        .unwrap();
    assert_eq!(location, "/memory/scratch/quiz");
    let mf = state
        .memory_store
        .read_kind(&FileKind::Scratch {
            slug: "quiz".into(),
        })
        .await
        .unwrap();
    assert!(mf.body.contains("score: 1\nround: 2"));
    assert_eq!(mf.frontmatter.created_by.as_deref(), Some("9001"));

    let lines = read_audit_lines(&td_memory);
    assert_eq!(lines.len(), 1);
    assert_eq!(lines[0]["op"], "create");
    assert_eq!(lines[0]["kind"], "scratch");
    assert_eq!(lines[0]["id"], "quiz");
    assert_eq!(lines[0]["result"], "ok");
    assert!(lines[0]["body_bytes"].is_number());
}

#[tokio::test]
async fn creating_an_existing_scratch_keeps_the_old_note_and_the_form() {
    let (state, sid, csrf, bare_csrf, _tdp, _td_memory) = authed_setup().await;
    let kind = FileKind::Scratch {
        slug: "notes".into(),
    };
    state
        .memory_store
        .write_scratch(&kind, "valuable", Some("9001"))
        .await
        .unwrap();
    let body = format!(
        "_csrf={}&slug=notes&body=other",
        urlencoding::encode(&bare_csrf)
    );
    let res = build_router(state.clone())
        .oneshot(post_form("/memory/scratch", &sid, &csrf, body))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::CONFLICT);
    let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
        .await
        .unwrap();
    let html = String::from_utf8(bytes.to_vec()).unwrap();
    assert!(html.contains(r#"value="notes""#), "slug must survive");
    let kept = state.memory_store.read_kind(&kind).await.unwrap();
    assert_eq!(kept.body.trim(), "valuable");
}

#[tokio::test]
async fn delete_scratch_round_trip_and_audited() {
    let (state, sid, csrf, bare_csrf, _tdp, td_memory) = authed_setup().await;
    state
        .memory_store
        .write_scratch(
            &FileKind::Scratch {
                slug: "doomed".into(),
            },
            "x",
            Some("9001"),
        )
        .await
        .unwrap();
    let body = format!("_csrf={csrf}", csrf = urlencoding::encode(&bare_csrf));
    let app = build_router(state.clone());
    let res = app
        .oneshot(post_form(
            "/memory/scratch/doomed/delete",
            &sid,
            &csrf,
            body,
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::SEE_OTHER);
    let location = res
        .headers()
        .get(header::LOCATION)
        .unwrap()
        .to_str()
        .unwrap();
    assert_eq!(location, "/memory/scratch");
    let listed = state.memory_store.list_scratch().await.unwrap();
    assert!(
        listed
            .iter()
            .all(|f| !matches!(&f.kind, FileKind::Scratch { slug } if slug == "doomed")),
        "deleted slug must be absent from list"
    );

    let lines = read_audit_lines(&td_memory);
    assert_eq!(lines.len(), 1);
    assert_eq!(lines[0]["op"], "delete");
    assert_eq!(lines[0]["kind"], "scratch");
    assert_eq!(lines[0]["id"], "doomed");
    assert_eq!(lines[0]["result"], "ok");
}

/// The edit form pre-fills the stored identity, so a plain body save does not
/// wipe it.
#[tokio::test]
async fn edit_user_form_prefills_frontmatter() {
    let (state, sid, csrf, _bare, _tdp, _tdm) = authed_setup().await;
    let kind = FileKind::User {
        user_id: "12345".into(),
    };
    state
        .memory_store
        .write(&kind, "body", UserIdentity::of("oldlogin", "OldDisplay"))
        .await
        .unwrap();
    let app = build_router(state);
    let req = Request::builder()
        .uri("/memory/users/12345")
        .header(header::COOKIE, cookie_header(&sid, &csrf))
        .body(Body::empty())
        .unwrap();
    let res = app.oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let html = body_string(res).await;
    assert!(html.contains("oldlogin"), "current login pre-filled");
    assert!(
        html.contains("OldDisplay"),
        "current display name pre-filled"
    );
}

#[tokio::test]
async fn save_user_with_frontmatter_override_persists() {
    let (state, sid, csrf, bare_csrf, _tdp, _tdm) = authed_setup().await;
    let kind = FileKind::User {
        user_id: "12345".into(),
    };
    state
        .memory_store
        .write(
            &kind,
            "old body",
            UserIdentity::of("oldlogin", "OldDisplay"),
        )
        .await
        .unwrap();
    let mtime = state.memory_store.current_mtime(&kind).await.unwrap();
    let body = format!(
        "_csrf={csrf}&mtime={mtime}&body=new+body&fm_username=newlogin&fm_display_name=NewName",
        csrf = urlencoding::encode(&bare_csrf),
    );
    let app = build_router(state.clone());
    let res = app
        .oneshot(post_form("/memory/users/12345", &sid, &csrf, body))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::SEE_OTHER);
    let mf = state.memory_store.read_kind(&kind).await.unwrap();
    assert_eq!(mf.frontmatter.username.as_deref(), Some("newlogin"));
    assert_eq!(mf.frontmatter.display_name.as_deref(), Some("NewName"));
    assert!(mf.body.contains("new body"));
}

#[tokio::test]
async fn save_state_with_frontmatter_override_replaces_created_by() {
    let (state, sid, csrf, bare_csrf, _tdp, _tdm) = authed_setup().await;
    let kind = FileKind::Scratch {
        slug: "notes".into(),
    };
    state
        .memory_store
        .write_scratch(&kind, "x", Some("9001"))
        .await
        .unwrap();
    let mtime = state.memory_store.current_mtime(&kind).await.unwrap();
    let body = format!(
        "_csrf={csrf}&mtime={mtime}&body=fresh&fm_created_by=42",
        csrf = urlencoding::encode(&bare_csrf),
    );
    let app = build_router(state.clone());
    let res = app
        .oneshot(post_form("/memory/scratch/notes", &sid, &csrf, body))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::SEE_OTHER);
    let mf = state.memory_store.read_kind(&kind).await.unwrap();
    assert_eq!(mf.frontmatter.created_by.as_deref(), Some("42"));
}

/// Malformed ids and traversal slugs on write routes are refused before
/// reaching the store.
#[tokio::test]
async fn invalid_write_path_params_400() {
    let (state, sid, csrf, bare_csrf, _tdp, _tdm) = authed_setup().await;
    for (uri, body) in [
        ("/memory/users/abc", "&mtime=0&body=anything"),
        ("/memory/scratch/..%2Fevil/delete", ""),
    ] {
        let body = format!("_csrf={}{body}", urlencoding::encode(&bare_csrf));
        let res = build_router(state.clone())
            .oneshot(post_form(uri, &sid, &csrf, body))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::BAD_REQUEST, "{uri}");
    }
}

#[tokio::test]
async fn save_csrf_mismatch_rejected() {
    let (state, sid, csrf, _bare_csrf, _tdp, _tdm) = authed_setup().await;
    let mtime = state
        .memory_store
        .current_mtime(&FileKind::Soul)
        .await
        .unwrap();
    let bad = "00".repeat(32);
    let body = format!(
        "_csrf={bad}&mtime={mtime}&body=tampered",
        bad = urlencoding::encode(&bad),
    );
    let app = build_router(state.clone());
    let res = app
        .oneshot(post_form("/memory/soul", &sid, &csrf, body))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn create_and_delete_csrf_mismatch_rejected() {
    let (state, sid, csrf, _bare_csrf, _tdp, _tdm) = authed_setup().await;
    let kept = FileKind::Scratch {
        slug: "kept".into(),
    };
    state
        .memory_store
        .write_scratch(&kept, "x", Some("9001"))
        .await
        .unwrap();
    let bad = "00".repeat(32);
    for (uri, body) in [
        ("/memory/users/new", format!("_csrf={bad}&user_id=42")),
        ("/memory/scratch", format!("_csrf={bad}&slug=quiz&body=x")),
        ("/memory/scratch/kept/delete", format!("_csrf={bad}")),
    ] {
        let res = build_router(state.clone())
            .oneshot(post_form(uri, &sid, &csrf, body))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::FORBIDDEN, "{uri}");
    }
    let slugs: Vec<_> = state
        .memory_store
        .list_scratch()
        .await
        .unwrap()
        .into_iter()
        .map(|f| f.kind)
        .collect();
    assert_eq!(slugs, vec![kept], "bad CSRF must not create or delete");
}

#[tokio::test]
async fn save_state_oversized_renders_editor_with_draft() {
    let (state, sid, csrf, bare_csrf, _tdp, _tdm) = authed_setup().await;
    // Create the state note first so save (POST /memory/scratch/<slug>) is valid.
    let kind = FileKind::Scratch {
        slug: "notes".into(),
    };
    state
        .memory_store
        .write_scratch(&kind, "hello", Some("9001"))
        .await
        .unwrap();
    // Read the current mtime so the guard doesn't trip a 409 first.
    let mtime = state.memory_store.current_mtime(&kind).await.unwrap();
    // 4 KiB+ payload exceeds the 2 KiB state cap.
    let huge = "x".repeat(4096);
    let body = format!(
        "_csrf={csrf}&mtime={mtime}&body={body}",
        csrf = urlencoding::encode(&bare_csrf),
        body = urlencoding::encode(&huge),
    );
    let app = build_router(state);
    let res = app
        .oneshot(post_form("/memory/scratch/notes", &sid, &csrf, body))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    let html = body_string(res).await;
    // The user's draft must round-trip (rendered HTML-escaped, but still
    // recognizable).
    assert!(
        html.contains(&"x".repeat(64)),
        "draft must survive the re-render"
    );
}

#[tokio::test]
async fn failed_save_and_create_write_an_audit_line() {
    // Both bodies are over their cap (soul_bytes 4096 incl. frontmatter,
    // scratch_bytes 2048), so the store returns WriteError::Full.
    for (op, uri, kind, id, body_len) in [
        ("write", "/memory/soul", "soul", "", 5000),
        ("create", "/memory/scratch", "scratch", "toobig", 3000),
    ] {
        let (state, sid, csrf, bare_csrf, _tdp, td_memory) = authed_setup().await;
        let mtime = state
            .memory_store
            .current_mtime(&FileKind::Soul)
            .await
            .unwrap();
        let target = if op == "write" {
            format!("mtime={mtime}")
        } else {
            format!("slug={id}")
        };
        let body = format!(
            "_csrf={csrf}&{target}&body={huge}",
            csrf = urlencoding::encode(&bare_csrf),
            huge = "x".repeat(body_len),
        );
        let app = build_router(state.clone());
        let res = app
            .oneshot(post_form(uri, &sid, &csrf, body))
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::BAD_REQUEST, "{op}");

        let lines = read_audit_lines(&td_memory);
        assert_eq!(lines.len(), 1, "{op}: {lines:?}");
        assert_eq!(lines[0]["op"], op);
        assert_eq!(lines[0]["kind"], kind, "{op}");
        assert_eq!(lines[0]["id"], id, "{op}");
        assert!(
            lines[0]["result"].as_str().unwrap().starts_with("error:"),
            "{op}: {}",
            lines[0]
        );
        assert!(
            lines[0].get("body_bytes").is_none(),
            "{op}: nothing was persisted, so body_bytes must be omitted"
        );
    }
}

async fn seed_sheet(state: &WebState, user_id: &str, display: &str) {
    state
        .memory_store
        .write(
            &FileKind::User {
                user_id: user_id.into(),
            },
            "likes trains",
            UserIdentity::of("login", display),
        )
        .await
        .unwrap();
}

fn sheet_path(td_memory: &TempDir, user_id: &str) -> std::path::PathBuf {
    td_memory
        .path()
        .join("memories/users")
        .join(format!("{user_id}.md"))
}

#[tokio::test]
async fn forget_deletes_only_that_sheet() {
    let (state, sid, csrf, bare_csrf, _tdp, td_memory) = authed_setup().await;
    seed_sheet(&state, "12345", "Doomed").await;
    seed_sheet(&state, "67890", "Survivor").await;
    let body = format!("_csrf={csrf}", csrf = urlencoding::encode(&bare_csrf));
    let app = build_router(state.clone());
    let res = app
        .oneshot(post_form("/memory/users/12345/forget", &sid, &csrf, body))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::SEE_OTHER);
    assert_eq!(
        res.headers().get(header::LOCATION).unwrap(),
        "/memory/users"
    );

    assert!(!sheet_path(&td_memory, "12345").exists(), "sheet deleted");
    assert!(sheet_path(&td_memory, "67890").exists(), "other sheet kept");

    let lines = read_audit_lines(&td_memory);
    assert_eq!(lines.len(), 1);
    assert_eq!(lines[0]["op"], "forget");
    assert_eq!(lines[0]["kind"], "user");
    assert_eq!(lines[0]["id"], "12345");
    assert_eq!(lines[0]["actor_id"], "9001");
    assert_eq!(lines[0]["result"], "ok");
}

#[tokio::test]
async fn forget_as_viewer_is_403() {
    install_crypto();
    let (state, td_pings, td_memory) = build_state_with_dirs(admin_helix("9001")).await;
    let _keep = td_pings;
    seed_sheet(&state, "12345", "Kept").await;
    let (sid, csrf, bare_csrf) =
        insert_session_as(&state, "42", "alice", twitch_1337_web::auth::Role::Viewer);
    let body = format!("_csrf={csrf}", csrf = urlencoding::encode(&bare_csrf));
    let app = build_router(state);
    let res = app
        .oneshot(post_form("/memory/users/12345/forget", &sid, &csrf, body))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::FORBIDDEN);
    assert!(sheet_path(&td_memory, "12345").exists(), "sheet untouched");
}

#[tokio::test]
async fn forget_without_csrf_rejected() {
    let (state, sid, csrf, _bare, _tdp, td_memory) = authed_setup().await;
    seed_sheet(&state, "12345", "Kept").await;
    let app = build_router(state);
    let res = app
        .oneshot(post_form(
            "/memory/users/12345/forget",
            &sid,
            &csrf,
            "_csrf=nope".to_owned(),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::FORBIDDEN);
    assert!(sheet_path(&td_memory, "12345").exists(), "sheet untouched");
}

#[tokio::test]
async fn forget_unknown_id_is_404_and_audited() {
    let (state, sid, csrf, bare_csrf, _tdp, td_memory) = authed_setup().await;
    let body = format!("_csrf={csrf}", csrf = urlencoding::encode(&bare_csrf));
    let app = build_router(state);
    let res = app
        .oneshot(post_form("/memory/users/555/forget", &sid, &csrf, body))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::NOT_FOUND);
    let lines = read_audit_lines(&td_memory);
    assert_eq!(lines[0]["op"], "forget");
    assert_eq!(lines[0]["result"], "not_found");
}

#[tokio::test]
async fn conflict_resubmit_preserves_character_sheet_frontmatter() {
    let (state, sid, csrf, bare_csrf, _tdp, _tdm) = authed_setup().await;
    seed_sheet(&state, "12345", "OnDisk").await;
    // mtime=0 is stale against the seeded sheet, forcing the conflict page.
    let body = format!(
        "_csrf={csrf}&mtime=0&body=draft&fm_username=draftlogin&fm_display_name=DraftName&fm_links={links}",
        csrf = urlencoding::encode(&bare_csrf),
        links = urlencoding::encode("steam https://steamcommunity.com/id/draft"),
    );
    let app = build_router(state);
    let res = app
        .oneshot(post_form("/memory/users/12345", &sid, &csrf, body))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::CONFLICT);
    let html = body_string(res).await;
    for needle in [
        "name=\"fm_username\" value=\"draftlogin\"",
        "name=\"fm_display_name\" value=\"DraftName\"",
        "steam https://steamcommunity.com/id/draft</textarea>",
    ] {
        assert!(html.contains(needle), "missing {needle}; got {html}");
    }
}

/// Mods edit Aurora's Watchlist but cannot start one or take it over.
#[tokio::test]
async fn the_watchlist_stays_auroras_on_the_dashboard() {
    let (state, sid, csrf, bare_csrf, _tdp, _tdm) = authed_setup().await;
    let kind = FileKind::Scratch {
        slug: "aurora-watchlist".into(),
    };
    let store = &state.memory_store;
    let post = async |uri: &str, fields: String| {
        let body = format!("_csrf={}&{fields}", urlencoding::encode(&bare_csrf));
        let req = post_form(uri, &sid, &csrf, body);
        build_router(state.clone()).oneshot(req).await.unwrap()
    };
    let page = "/memory/scratch/aurora-watchlist";
    for (uri, fields) in [
        (
            "/memory/scratch",
            "slug=aurora-watchlist&body=mein".to_owned(),
        ),
        (page, "mtime=0&body=mein&fm_created_by=aurora".to_owned()),
    ] {
        let res = post(uri, fields).await;
        assert_eq!(res.status(), StatusCode::BAD_REQUEST, "{uri}");
        assert!(store.list_scratch().await.unwrap().is_empty(), "{uri}");
    }

    store.write_scratch(&kind, "Züge", None).await.unwrap();
    let mtime = async || store.current_mtime(&kind).await.unwrap();
    let save = async |body: &str| {
        let fields = format!("mtime={}&fm_created_by=9001&body={body}", mtime().await);
        post(page, fields).await.status()
    };
    assert_eq!(save("Schiffe").await, StatusCode::SEE_OTHER);
    let hers = store.watchlist().await.unwrap().unwrap();
    assert_eq!(hers.body, "Schiffe");
    let too_long = "x".repeat(1025);
    assert_eq!(save(&too_long).await, StatusCode::BAD_REQUEST);
    assert_eq!(save("").await, StatusCode::SEE_OTHER);
    assert!(store.watchlist().await.unwrap().is_none());
}
