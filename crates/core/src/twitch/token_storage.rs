use async_trait::async_trait;
use color_eyre::eyre::{self, Result, WrapErr as _};
use jiff::Timestamp;
use secrecy::{ExposeSecret, SecretString};
use serde::{Deserialize, Serialize};
use tokio::fs;
use tracing::{debug, instrument, warn};
use twitch_irc::login::{TokenStorage, UserAccessToken};

use crate::util::get_data_dir;

/// Token storage implementation that persists tokens to disk.
///
/// Falls back to initial refresh token from config on first load if no token file exists.
#[derive(Debug, Clone)]
pub struct FileBasedTokenStorage {
    path: std::path::PathBuf,
    initial_refresh_token: SecretString,
}

/// The token file: [`UserAccessToken`] plus the config token it descends from.
#[derive(Serialize, Deserialize)]
struct StoredToken {
    access_token: String,
    refresh_token: String,
    created_at: Timestamp,
    expires_at: Option<Timestamp>,
    /// `twitch.refresh_token` when this was saved. Twitch may rotate the
    /// refresh token, so this, not `refresh_token`, tells whether the operator
    /// has put a new one into `config.toml`. Absent in older files.
    #[serde(default)]
    config_refresh_token: Option<String>,
}

impl FileBasedTokenStorage {
    pub fn new(initial_refresh_token: SecretString) -> Self {
        Self::with_path(get_data_dir().join("token.ron"), initial_refresh_token)
    }

    pub fn with_path(path: std::path::PathBuf, initial_refresh_token: SecretString) -> Self {
        Self {
            path,
            initial_refresh_token,
        }
    }

    fn fresh_token_from_config(&self) -> UserAccessToken {
        let now = Timestamp::now();
        UserAccessToken {
            access_token: String::new(),
            refresh_token: self.initial_refresh_token.expose_secret().to_string(),
            created_at: now,
            expires_at: Some(now),
        }
    }
}

#[async_trait]
impl TokenStorage for FileBasedTokenStorage {
    type LoadError = eyre::Report;
    type UpdateError = eyre::Report;

    #[instrument(skip_all)]
    async fn load_token(&mut self) -> Result<UserAccessToken, Self::LoadError> {
        // Runs on every credential use, so a failed read stays an error: the
        // next use retries it. Only a file that does not parse is set aside.
        match fs::read(&self.path).await {
            Ok(contents) => {
                debug!(
                    path = %self.path.display(),
                    "Loading user access token from file"
                );
                // A torn or empty file (crash mid-save) must not block login.
                let token: StoredToken = match ron::de::from_bytes(&contents) {
                    Ok(token) => token,
                    Err(error) => {
                        crate::util::persist::set_aside(&self.path, error.into())?;
                        warn!("Using refresh token from configuration");
                        return Ok(self.fresh_token_from_config());
                    }
                };
                let config_token = self.initial_refresh_token.expose_secret();
                let origin = token
                    .config_refresh_token
                    .as_ref()
                    .unwrap_or(&token.refresh_token);
                if origin != config_token {
                    warn!("Refresh token in config was replaced; using config token");
                    return Ok(self.fresh_token_from_config());
                }
                Ok(UserAccessToken {
                    access_token: token.access_token,
                    refresh_token: token.refresh_token,
                    created_at: token.created_at,
                    expires_at: token.expires_at,
                })
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                warn!("Token file not found, using refresh token from configuration");
                Ok(self.fresh_token_from_config())
            }
            Err(e) => Err(eyre::Report::from(e).wrap_err("Failed to read token file")),
        }
    }

    #[instrument(skip_all)]
    async fn update_token(&mut self, token: &UserAccessToken) -> Result<(), Self::UpdateError> {
        debug!(path = %self.path.display(), "Updating token in file");
        let stored = StoredToken {
            access_token: token.access_token.clone(),
            refresh_token: token.refresh_token.clone(),
            created_at: token.created_at,
            expires_at: token.expires_at,
            config_refresh_token: Some(self.initial_refresh_token.expose_secret().to_owned()),
        };
        crate::util::persist::atomic_save_ron_private_async(&stored, &self.path)
            .await
            .wrap_err("Failed to save token")
    }
}

#[cfg(test)]
mod tests {
    use twitch_irc::login::UserAccessToken;

    /// A rotated refresh token must survive a restart; Twitch may have revoked
    /// the one in `config.toml`. A new config token still wins.
    #[tokio::test]
    async fn rotated_refresh_token_survives_a_restart() {
        use twitch_irc::login::TokenStorage as _;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("token.ron");
        let open = |config: &str| {
            super::FileBasedTokenStorage::with_path(path.clone(), config.to_owned().into())
        };
        let rotated = UserAccessToken {
            access_token: "acc".to_owned(),
            refresh_token: "rotated".to_owned(),
            created_at: jiff::Timestamp::UNIX_EPOCH,
            expires_at: None,
        };
        open("config").update_token(&rotated).await.unwrap();

        let loaded = open("config").load_token().await.unwrap();
        assert_eq!(loaded.refresh_token, "rotated");
        assert_eq!(loaded.access_token, "acc");
        let replaced = open("replaced").load_token().await.unwrap();
        assert_eq!(replaced.refresh_token, "replaced");
        assert!(replaced.access_token.is_empty());
    }

    /// The token file holds a live access + refresh token, so it must be
    /// owner-only, also when an older build left it world-readable.
    #[cfg(unix)]
    #[tokio::test]
    async fn update_token_writes_an_owner_only_file() {
        use std::os::unix::fs::PermissionsExt as _;

        use jiff::Timestamp;
        use twitch_irc::login::TokenStorage as _;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("token-aurora.ron");
        #[expect(clippy::disallowed_methods, reason = "test seeds a 0644 token file")]
        std::fs::write(&path, "old").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();

        let mut storage = super::FileBasedTokenStorage::with_path(path.clone(), "ref".into());
        let token = UserAccessToken {
            access_token: "acc".to_owned(),
            refresh_token: "ref".to_owned(),
            created_at: Timestamp::UNIX_EPOCH,
            expires_at: None,
        };
        storage.update_token(&token).await.unwrap();

        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "got {mode:o}");
        assert_eq!(storage.load_token().await.unwrap().access_token, "acc");
    }

    #[tokio::test]
    async fn unparsable_token_file_falls_back_to_the_config_token() {
        use twitch_irc::login::TokenStorage as _;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("token.ron");
        #[expect(clippy::disallowed_methods, reason = "test seeds a torn token file")]
        std::fs::write(&path, "").unwrap();

        let mut storage = super::FileBasedTokenStorage::with_path(path.clone(), "ref".into());
        let token = storage.load_token().await.unwrap();
        assert_eq!(token.refresh_token, "ref");
        assert!(token.access_token.is_empty());
        assert!(!path.exists(), "the damaged file is set aside");
    }

    /// Read on every credential use: one failed read must not cost the token.
    #[tokio::test]
    async fn unreadable_token_file_is_an_error_and_stays_in_place() {
        use twitch_irc::login::TokenStorage as _;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("token.ron");
        // Reading a directory fails with something other than `NotFound`.
        std::fs::create_dir(&path).unwrap();

        let mut storage = super::FileBasedTokenStorage::with_path(path.clone(), "ref".into());
        assert!(storage.load_token().await.is_err());
        assert!(path.exists());
    }

    /// `token.ron` written by the chrono-era build must keep loading, or the
    /// bot falls back to the config refresh token on every start.
    #[test]
    fn chrono_era_token_file_loads() {
        let t: super::StoredToken = ron::from_str(
            r#"(access_token: "acc", refresh_token: "ref",
                created_at: "2026-07-19T12:00:00.123456789Z",
                expires_at: Some("2026-07-19T16:00:00Z"))"#,
        )
        .expect("old token file must load");
        assert_eq!(t.expires_at, Some("2026-07-19T16:00:00Z".parse().unwrap()));
    }
}
