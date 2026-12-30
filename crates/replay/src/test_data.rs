//! A made-up data dir. Also used by `tests/replay.rs`.

use std::path::Path;

pub const SOUL: &str = "Aurora mag geheime Zugverbindungen.";

#[expect(clippy::disallowed_methods, reason = "tests seed files directly")]
pub fn write(dir: &Path, name: &str, text: &str) {
    let path = dir.join(name);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

/// Accounts, SOUL, and the Decision profiles `judge` and `other`.
pub fn data_dir(dir: &Path, provider: &str) {
    write(
        dir,
        "config.toml",
        r#"
[twitch]
channel = "test_chan"
username = "utility_bot"
refresh_token = "r"
client_id = "c"
client_secret = "s"

[twitch.mouths.aurora]
username = "aurora_bot"
refresh_token = "r"

[ai.keys]
k = "sk-very-secret"
"#,
    );
    write(
        dir,
        "settings.ron",
        &format!(
            r#"(
    schema_version: 13,
    ai: (
        profiles: Some([
            (name: "default", key: Some("k"), model: "chat", provider: open_router, timeout: 30),
            (name: "judge", key: Some("k"), model: "decider", base_url: Some("{provider}/v1"), kind: decision, provider: open_router, timeout: 5),
            (name: "other", key: Some("k"), model: "decider-2", base_url: Some("{provider}/v1"), kind: decision, provider: open_router, timeout: 5),
        ]),
    ),
)"#
        ),
    );
    write(
        dir,
        "memories/SOUL.md",
        &format!("---\nupdated_at: 2026-12-01T00:00:00.000Z\n---\n{SOUL}\n"),
    );
}
