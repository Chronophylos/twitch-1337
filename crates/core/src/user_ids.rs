//! One-shot import of login-keyed stores to user ids (ADR-0021, ADR-0009).
//!
//! | Slug | Class | Tagged items | Exit criterion |
//! |---|---|---|---|
//! | `user-ids` | One-shot import | this module and each store's legacy-format load path | every production store has been loaded once in the id format |
//!
//! Each store detects its legacy (login-keyed) format on load, resolves the
//! logins through Helix with [`resolve_logins`], keeps the legacy file as
//! `<stem>.pre-user-ids.<ext>` ([`backup_legacy`]) and saves the id format.
//! A login Helix does not know is dropped with a warning; a Helix failure
//! fails startup, leaving the legacy file untouched for the next attempt.
//!
//! MIGRATION(user-ids): login → user id import — remove when every
//! production store has been loaded once in the id format.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use eyre::{Result, WrapErr as _};
use tracing::{info, warn};

use crate::twitch::helix_users::UserLookup;

/// `login → user id` for every login Helix knows. Unknown logins are logged
/// and left out, so the caller drops their records.
pub async fn resolve_logins(
    lookup: &dyn UserLookup,
    store: &'static str,
    logins: impl IntoIterator<Item = &str>,
) -> Result<HashMap<String, String>> {
    let mut ids = HashMap::new();
    for login in logins {
        let login = login.to_ascii_lowercase();
        if ids.contains_key(&login) {
            continue;
        }
        match lookup
            .user_id_by_login(&login)
            .await
            .wrap_err_with(|| format!("failed to resolve {store} logins to user ids"))?
        {
            Some(id) => {
                ids.insert(login, id);
            }
            None => warn!(store, %login, "Dropping record of unknown Twitch login"),
        }
    }
    info!(
        store,
        resolved = ids.len(),
        "Resolved legacy logins to user ids"
    );
    Ok(ids)
}

/// Copy the legacy file at `path` to `<stem>.pre-user-ids.<ext>` before the
/// id format overwrites it.
pub fn backup_legacy(path: &Path) -> Result<PathBuf> {
    let stem = path.file_stem().unwrap_or_default().to_string_lossy();
    let name = match path.extension() {
        Some(ext) => format!("{stem}.pre-user-ids.{}", ext.to_string_lossy()),
        None => format!("{stem}.pre-user-ids"),
    };
    let backup = path.with_file_name(name);
    if !backup.exists() {
        std::fs::copy(path, &backup)
            .wrap_err_with(|| format!("failed to back up {}", path.display()))?;
    }
    Ok(backup)
}
