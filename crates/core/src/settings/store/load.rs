//! Reading `settings.ron` from disk. A damaged file refuses startup
//! (ADR-0024); one from a newer build is left alone.

use std::path::Path;

use crate::settings::SettingsOverrides;
use crate::settings::{SCHEMA_VERSION, SettingsError};
use crate::util::persist::load_or_refuse;

pub(super) fn load_overrides(path: &Path) -> eyre::Result<SettingsOverrides> {
    match load_or_refuse(path) {
        Err(error) if is_future_version(path) => {
            // A newer build wrote this file. Refusing would block a rollback.
            crate::log_handled!(
                warn,
                error,
                "settings.ron from a newer build does not parse; using defaults, leaving the file alone"
            );
            Ok(SettingsOverrides::default())
        }
        loaded => Ok(loaded?.unwrap_or_default()),
    }
}

pub(super) async fn load_overrides_async(
    path: &Path,
) -> Result<Option<SettingsOverrides>, SettingsError> {
    if !tokio::fs::try_exists(path).await? {
        return Ok(None);
    }
    let body = tokio::fs::read_to_string(path).await?;
    let parsed: SettingsOverrides = ron::from_str(&body)?;
    Ok(Some(parsed))
}

/// True when `settings.ron` carries a `schema_version` newer than this build.
/// Peeks only that field, so it works even when the rest of the file uses
/// shapes this build can't parse.
pub(super) fn is_future_version(path: &Path) -> bool {
    #[derive(serde::Deserialize)]
    struct Peek {
        #[serde(default)]
        schema_version: u32,
    }
    std::fs::read_to_string(path)
        .ok()
        .and_then(|body| ron::from_str::<Peek>(&body).ok())
        .is_some_and(|p| p.schema_version > SCHEMA_VERSION)
}
