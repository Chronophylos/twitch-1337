//! Ping groups: named sets of chat members a viewer can mention at once with
//! `!<name>`, persisted to `$DATA_DIR/pings.ron`.
//!
//! Members are keyed by Twitch user id (ADR-0021): a rename keeps the
//! membership, and whoever takes a freed login inherits none. Each member
//! keeps a login snapshot for display; a fire resolves current logins through
//! Helix for its `@` mentions (falling back to the snapshot) and stores any
//! renamed login. The creator is stored the same way (`created_by_id` plus
//! the `created_by` login snapshot).
//!
//! [`PingHandle`] is the one shared entry point (chat commands, the scheduler,
//! the dashboard). It serializes every read and write through one async mutex
//! around the store, so a check-then-write such as a trigger's membership and
//! cooldown check and fire record is atomic; the Helix lookup for mentions
//! runs after that step, outside the lock. Cooldowns are in memory only
//! (ADR-0017).
//!
//! A `pings.ron` from before ADR-0021 (members as a set of logins) is
//! migrated on load: see [`crate::user_ids`].

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use eyre::{Result, WrapErr};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use tokio::sync::{Mutex, watch};
use tracing::{debug, info, warn};

use crate::twitch::helix_users::UserLookup;

const PINGS_FILENAME: &str = "pings.ron";

/// Why a ping mutation failed. `Display` is neutral English for logs; each
/// Surface (chat, dashboard) words the variants itself (ADR-0012).
#[derive(Debug, thiserror::Error)]
pub enum PingError {
    #[error("ping {name:?} not found")]
    NotFound { name: String },
    #[error("ping {name:?} already exists")]
    AlreadyExists { name: String },
    #[error("ping name {name:?} is a built-in command")]
    ReservedCommand { name: String },
    #[error("ping name is empty")]
    EmptyName,
    #[error("ping name contains characters other than [a-z0-9_-]")]
    InvalidName,
    #[error("ping template contains control characters")]
    ControlChars,
    /// Not a Twitch user id plus login: the login ends up in chat mentions
    /// and the id in dashboard URL paths, so only those charsets are stored.
    #[error("member {user:?} is not a valid Twitch user")]
    InvalidMember { user: String },
    #[error("{user} is already a member of ping {ping:?}")]
    AlreadyMember { ping: String, user: String },
    #[error("{user} is not a member of ping {ping:?}")]
    NotMember { ping: String, user: String },
    #[error("failed to persist pings")]
    Persist(#[source] eyre::Report),
}

/// Twitch login: lowercase ASCII alphanumeric + underscore, 1–25 chars
/// (Twitch enforces that charset and length on signup).
pub fn is_valid_twitch_login(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 25
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

/// Twitch user id: a non-empty run of ASCII digits.
fn is_user_id(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Ping {
    pub template: String,
    /// User id → login snapshot. Sorted, so a fire that spans several
    /// messages splits in a stable order.
    pub members: BTreeMap<String, String>,
    /// Per-ping cooldown in seconds, overriding `pings.cooldown`. Read from
    /// `pings.ron` only; neither chat nor the dashboard sets it.
    pub cooldown: Option<u64>,
    /// Creator's user id; empty for a legacy creator Helix no longer knows.
    #[serde(default)]
    pub created_by_id: String,
    /// Creator's login at creation; display only.
    pub created_by: String,
    #[serde(default)]
    pub last_fired_at: Option<Timestamp>,
    #[serde(default)]
    pub fire_count: u64,
}

#[derive(Debug, Clone)]
pub struct PingView {
    pub name: String,
    pub template: String,
    /// User id → login snapshot.
    pub members: BTreeMap<String, String>,
    pub cooldown: Option<u64>,
    pub created_by_id: String,
    pub created_by: String,
    pub last_fired_at: Option<Timestamp>,
    pub fire_count: u64,
}

impl PingView {
    fn new(name: &str, p: &Ping) -> Self {
        Self {
            name: name.to_owned(),
            template: p.template.clone(),
            members: p.members.clone(),
            cooldown: p.cooldown,
            created_by_id: p.created_by_id.clone(),
            created_by: p.created_by.clone(),
            last_fired_at: p.last_fired_at,
            fire_count: p.fire_count,
        }
    }
}

#[derive(Debug)]
pub enum TriggerDecision {
    Skip,
    OnCooldown(Duration),
    /// One or more chat lines, each within the outbound limit: a large group
    /// spreads its mentions over several messages.
    Fire(Vec<String>),
}

/// Shared access to the ping store. Cheap to clone.
#[derive(Clone)]
pub struct PingHandle {
    manager: Arc<Mutex<PingManager>>,
    /// Ping names, republished after every create and delete, so
    /// `PingTriggerCommand::matches` (synchronous) can test a chat word
    /// without locking the store.
    names: Arc<watch::Sender<HashSet<String>>>,
    /// Resolves members' current logins for `{mentions}`.
    users: Arc<dyn UserLookup>,
}

impl PingHandle {
    /// Load `$DATA_DIR/pings.ron`. A missing file starts empty; an unreadable
    /// or unparseable one is an error, because starting empty would overwrite
    /// every ping with the next save. A legacy login-keyed file is migrated
    /// through `users`; a Helix failure there is an error too.
    pub async fn load(data_dir: &Path, users: Arc<dyn UserLookup>) -> Result<Self> {
        let manager = PingManager::load(data_dir, users.as_ref()).await?;
        let (names, _) = watch::channel(manager.names());
        Ok(Self {
            manager: Arc::new(Mutex::new(manager)),
            names: Arc::new(names),
            users,
        })
    }

    /// Live set of ping names.
    pub fn names(&self) -> watch::Receiver<HashSet<String>> {
        self.names.subscribe()
    }

    pub async fn create_ping(
        &self,
        name: String,
        template: String,
        created_by_id: String,
        created_by: String,
    ) -> Result<(), PingError> {
        let mut manager = self.manager.lock().await;
        manager
            .create_ping(&name, template, created_by_id, created_by)
            .await?;
        self.names.send_replace(manager.names());
        Ok(())
    }

    pub async fn delete_ping(&self, name: String) -> Result<(), PingError> {
        let mut manager = self.manager.lock().await;
        manager.delete_ping(&name).await?;
        self.names.send_replace(manager.names());
        Ok(())
    }

    pub async fn edit_template(&self, name: String, template: String) -> Result<(), PingError> {
        self.manager
            .lock()
            .await
            .edit_template(&name, template)
            .await
    }

    /// Add the user `user_id`, shown as `login`.
    pub async fn add_member(
        &self,
        ping_name: String,
        user_id: String,
        login: String,
    ) -> Result<(), PingError> {
        self.manager
            .lock()
            .await
            .add_member(&ping_name, &user_id, &login)
            .await
    }

    /// Remove the member `user_id`, or without an id (a login Helix no
    /// longer knows) the member whose login snapshot is `login`. Returns the
    /// removed member's login snapshot.
    pub async fn remove_member(
        &self,
        ping_name: String,
        user_id: Option<String>,
        login: String,
    ) -> Result<String, PingError> {
        self.manager
            .lock()
            .await
            .remove_member(&ping_name, user_id.as_deref(), &login)
            .await
    }

    /// Fire `ping_name` for the chatter `sender_id` (`None` for the bot's
    /// scheduler, which is no member), shown as `sender_login`.
    pub async fn try_record_trigger(
        &self,
        ping_name: String,
        sender_id: Option<String>,
        sender_login: String,
        default_cooldown: Duration,
        public: bool,
    ) -> TriggerDecision {
        let ping_name = ping_key(&ping_name);
        let claim = self
            .manager
            .lock()
            .await
            .claim_trigger(&ping_name, sender_id.as_deref(), default_cooldown, public)
            .await;
        let (template, mut mentions) = match claim {
            Ok(claimed) => claimed,
            Err(decision) => return decision,
        };

        let ids: Vec<&str> = mentions.iter().map(|(id, _)| id.as_str()).collect();
        let current = match self.users.logins_by_ids(&ids).await {
            Ok(current) => current,
            Err(error) => {
                crate::log_handled!(warn, error, ping = %ping_name, "Failed to resolve member logins, mentioning snapshots");
                HashMap::new()
            }
        };
        let mut renamed = Vec::new();
        for (id, login) in &mut mentions {
            if let Some(now) = current.get(id.as_str())
                && now != login
            {
                login.clone_from(now);
                renamed.push((id.clone(), now.clone()));
            }
        }
        if !renamed.is_empty() {
            self.manager.lock().await.refresh_logins(&renamed).await;
        }

        let mentions: Vec<String> = mentions
            .iter()
            .map(|(_, login)| format!("@{login}"))
            .collect();
        TriggerDecision::Fire(render_lines(&template, &sender_login, &mentions))
    }

    pub async fn snapshot(&self) -> Vec<PingView> {
        let manager = self.manager.lock().await;
        manager
            .store
            .pings
            .iter()
            .map(|(name, ping)| PingView::new(name, ping))
            .collect()
    }

    pub async fn get_one(&self, name: String) -> Option<PingView> {
        let name = ping_key(&name);
        let manager = self.manager.lock().await;
        manager
            .store
            .pings
            .get(&name)
            .map(|ping| PingView::new(&name, ping))
    }

    pub async fn list_for_user(&self, user_id: String) -> Vec<String> {
        self.manager.lock().await.list_pings_for_user(&user_id)
    }

    pub async fn is_member(&self, ping_name: String, user_id: String) -> bool {
        self.manager
            .lock()
            .await
            .is_member(&ping_key(&ping_name), &user_id)
    }
}

/// The one normalization of a ping name: every lookup and create goes
/// through it, so `!Kaffee`, `!p join KAFFEE` and the dashboard all reach
/// `kaffee`.
fn ping_key(name: &str) -> String {
    name.trim().to_ascii_lowercase()
}

fn validate_template(template: &str) -> Result<(), PingError> {
    if template.chars().any(char::is_control) {
        return Err(PingError::ControlChars);
    }
    Ok(())
}

fn validate_name(name: &str) -> Result<(), PingError> {
    if name.is_empty() {
        return Err(PingError::EmptyName);
    }
    if !name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Err(PingError::InvalidName);
    }
    Ok(())
}

fn not_found(name: &str) -> PingError {
    PingError::NotFound {
        name: name.to_owned(),
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PingStore {
    pings: HashMap<String, Ping>,
}

// MIGRATION(user-ids): login-keyed pings.ron (members as a set of logins) — remove when every production store has been loaded once in the id format
#[derive(Deserialize)]
struct LegacyPingStore {
    pings: HashMap<String, LegacyPing>,
}

// MIGRATION(user-ids): login-keyed ping record — remove when every production store has been loaded once in the id format
#[derive(Deserialize)]
struct LegacyPing {
    template: String,
    members: BTreeSet<String>,
    cooldown: Option<u64>,
    created_by: String,
    #[serde(default)]
    last_fired_at: Option<Timestamp>,
    #[serde(default)]
    fire_count: u64,
}

// MIGRATION(user-ids): resolve legacy member logins to user ids — remove when every production store has been loaded once in the id format
async fn migrate_legacy(
    legacy: LegacyPingStore,
    users: &dyn UserLookup,
) -> Result<HashMap<String, Ping>> {
    let logins: BTreeSet<String> = legacy
        .pings
        .values()
        .flat_map(|ping| ping.members.iter().chain([&ping.created_by]))
        .map(|login| login.to_ascii_lowercase())
        .collect();
    let ids =
        crate::user_ids::resolve_logins(users, "pings", logins.iter().map(String::as_str)).await?;
    Ok(legacy
        .pings
        .into_iter()
        .map(|(name, ping)| {
            let members = ping
                .members
                .into_iter()
                .filter_map(|login| {
                    let login = login.to_ascii_lowercase();
                    Some((ids.get(&login)?.clone(), login))
                })
                .collect();
            let ping = Ping {
                template: ping.template,
                members,
                cooldown: ping.cooldown,
                created_by_id: ids
                    .get(&ping.created_by.to_ascii_lowercase())
                    .cloned()
                    .unwrap_or_default(),
                created_by: ping.created_by,
                last_fired_at: ping.last_fired_at,
                fire_count: ping.fire_count,
            };
            (name, ping)
        })
        .collect())
}

struct PingManager {
    store: PingStore,
    last_triggered: HashMap<String, Instant>,
    path: PathBuf,
}

impl PingManager {
    async fn load(data_dir: &Path, users: &dyn UserLookup) -> Result<Self> {
        let path = data_dir.join(PINGS_FILENAME);
        let (pings, migrated) = match std::fs::read_to_string(&path) {
            Ok(data) => match ron::from_str::<PingStore>(&data) {
                Ok(store) => (store.pings, false),
                // MIGRATION(user-ids): detect the login-keyed format — remove when every production store has been loaded once in the id format
                Err(error) => match ron::from_str::<LegacyPingStore>(&data) {
                    Ok(legacy) => (migrate_legacy(legacy, users).await?, true),
                    Err(_) => return Err(error).wrap_err("Failed to parse pings.ron"),
                },
            },
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                info!("No pings.ron found, starting with empty ping store");
                (HashMap::new(), false)
            }
            Err(error) => return Err(error).wrap_err("Failed to read pings.ron"),
        };
        let manager = Self {
            store: PingStore {
                pings: sanitize_loaded(pings),
            },
            last_triggered: HashMap::new(),
            path,
        };
        if migrated {
            let backup = crate::user_ids::backup_legacy(&manager.path)?;
            manager.save().await?;
            info!(backup = %backup.display(), "Migrated pings.ron to user ids");
        }
        info!(count = manager.store.pings.len(), "Loaded pings");
        Ok(manager)
    }

    fn names(&self) -> HashSet<String> {
        self.store.pings.keys().cloned().collect()
    }

    async fn save(&self) -> Result<()> {
        crate::util::persist::atomic_save_ron_async(&self.store, &self.path)
            .await
            .wrap_err("Failed to save pings.ron")?;
        debug!("Saved pings to disk");
        Ok(())
    }

    /// Save, or roll the in-memory store back to `before` so a failed write
    /// never leaves a ping that the command reported as failed live until
    /// restart.
    // ponytail: clones the whole store per edit; fine at chat-ping scale.
    async fn save_or_revert(&mut self, before: PingStore) -> Result<(), PingError> {
        let result = self.save().await;
        if result.is_err() {
            self.store = before;
        }
        result.map_err(PingError::Persist)
    }

    async fn create_ping(
        &mut self,
        name: &str,
        template: String,
        created_by_id: String,
        created_by: String,
    ) -> Result<(), PingError> {
        let before = self.store.clone();
        let name = ping_key(name);
        validate_name(&name)?;
        // A ping named after a built-in command never fires: the dispatcher
        // scans commands in order and the ping catch-all is last, so the
        // command always wins. Reject it here rather than letting it sit in
        // pings.ron looking registered but silently dead.
        if crate::commands::is_reserved_ping_name(&name) {
            return Err(PingError::ReservedCommand { name });
        }
        validate_template(&template)?;
        if self.store.pings.contains_key(&name) {
            return Err(PingError::AlreadyExists { name });
        }
        self.store.pings.insert(
            name,
            Ping {
                template,
                members: BTreeMap::new(),
                cooldown: None,
                created_by_id,
                created_by,
                last_fired_at: None,
                fire_count: 0,
            },
        );
        self.save_or_revert(before).await
    }

    async fn delete_ping(&mut self, name: &str) -> Result<(), PingError> {
        let before = self.store.clone();
        let name = ping_key(name);
        if self.store.pings.remove(&name).is_none() {
            return Err(not_found(&name));
        }
        self.last_triggered.remove(&name);
        self.save_or_revert(before).await
    }

    async fn edit_template(&mut self, name: &str, template: String) -> Result<(), PingError> {
        let before = self.store.clone();
        validate_template(&template)?;
        let name = ping_key(name);
        let ping = self
            .store
            .pings
            .get_mut(&name)
            .ok_or_else(|| not_found(&name))?;
        ping.template = template;
        self.save_or_revert(before).await
    }

    async fn add_member(
        &mut self,
        ping_name: &str,
        user_id: &str,
        login: &str,
    ) -> Result<(), PingError> {
        let before = self.store.clone();
        let ping_name = ping_key(ping_name);
        let ping = self
            .store
            .pings
            .get_mut(&ping_name)
            .ok_or_else(|| not_found(&ping_name))?;
        let login = login.to_ascii_lowercase();
        if !is_user_id(user_id) || !is_valid_twitch_login(&login) {
            return Err(PingError::InvalidMember { user: login });
        }
        if ping.members.contains_key(user_id) {
            return Err(PingError::AlreadyMember {
                ping: ping_name,
                user: login,
            });
        }
        ping.members.insert(user_id.to_owned(), login);
        self.save_or_revert(before).await
    }

    async fn remove_member(
        &mut self,
        ping_name: &str,
        user_id: Option<&str>,
        login: &str,
    ) -> Result<String, PingError> {
        let before = self.store.clone();
        let ping_name = ping_key(ping_name);
        let ping = self
            .store
            .pings
            .get_mut(&ping_name)
            .ok_or_else(|| not_found(&ping_name))?;
        let user_id = match user_id {
            Some(id) => Some(id.to_owned()),
            None => ping
                .members
                .iter()
                .find(|(_, snapshot)| snapshot.eq_ignore_ascii_case(login))
                .map(|(id, _)| id.clone()),
        };
        let Some(removed) = user_id.and_then(|id| ping.members.remove(&id)) else {
            return Err(PingError::NotMember {
                ping: ping_name,
                user: login.to_owned(),
            });
        };
        self.save_or_revert(before).await?;
        Ok(removed)
    }

    fn is_member(&self, ping_name: &str, user_id: &str) -> bool {
        self.store
            .pings
            .get(ping_name)
            .is_some_and(|p| p.members.contains_key(user_id))
    }

    fn list_pings_for_user(&self, user_id: &str) -> Vec<String> {
        let mut names: Vec<String> = self
            .store
            .pings
            .iter()
            .filter(|(_, p)| p.members.contains_key(user_id))
            .map(|(name, _)| name.clone())
            .collect();
        names.sort_unstable();
        names
    }

    fn remaining_cooldown(&self, ping_name: &str, default_cooldown: Duration) -> Option<Duration> {
        let ping = self.store.pings.get(ping_name)?;
        let cooldown = ping.cooldown.map_or(default_cooldown, Duration::from_secs);
        let elapsed = self.last_triggered.get(ping_name)?.elapsed();
        (elapsed < cooldown).then(|| cooldown - elapsed)
    }

    async fn record_trigger(&mut self, ping_name: &str) -> Result<()> {
        let Some(ping) = self.store.pings.get_mut(ping_name) else {
            return Ok(());
        };
        self.last_triggered
            .insert(ping_name.to_owned(), Instant::now());
        ping.last_fired_at = Some(Timestamp::now());
        ping.fire_count = ping.fire_count.saturating_add(1);
        self.save().await
    }

    /// Membership check (unless `public`), cooldown and record as one step,
    /// so two concurrent triggers can never both fire. Returns the template
    /// and the members to mention as `(user id, login snapshot)`; the sender
    /// is left out when the template names them through `{sender}`.
    async fn claim_trigger(
        &mut self,
        ping_name: &str,
        sender_id: Option<&str>,
        default_cooldown: Duration,
        public: bool,
    ) -> Result<(String, Vec<(String, String)>), TriggerDecision> {
        if !public && !sender_id.is_some_and(|id| self.is_member(ping_name, id)) {
            return Err(TriggerDecision::Skip);
        }
        if let Some(remaining) = self.remaining_cooldown(ping_name, default_cooldown) {
            return Err(TriggerDecision::OnCooldown(remaining));
        }
        let Some(ping) = self.store.pings.get(ping_name) else {
            return Err(TriggerDecision::Skip);
        };
        let excluded = sender_id.filter(|_| ping.template.contains("{sender}"));
        let mentions: Vec<(String, String)> = ping
            .members
            .iter()
            .filter(|(id, _)| Some(id.as_str()) != excluded)
            .map(|(id, login)| (id.clone(), login.clone()))
            .collect();
        if mentions.is_empty() {
            return Err(TriggerDecision::Skip);
        }
        let template = ping.template.clone();
        if let Err(e) = self.record_trigger(ping_name).await {
            crate::log_handled!(warn, e, ping = %ping_name, "Failed to persist fire stats");
        }
        Ok((template, mentions))
    }

    /// Store the current logins a fire saw, in every ping the renamed
    /// members belong to.
    async fn refresh_logins(&mut self, renamed: &[(String, String)]) {
        for ping in self.store.pings.values_mut() {
            for (id, login) in renamed {
                if let Some(snapshot) = ping.members.get_mut(id) {
                    snapshot.clone_from(login);
                }
            }
        }
        if let Err(e) = self.save().await {
            crate::log_handled!(warn, e, "Failed to persist renamed ping members");
        }
    }
}

/// Chat lines for one fire: the template with as many mentions as fit one
/// message, then the remaining mentions on as many further lines as needed.
/// One line would be cut at the outbound limit, silently dropping every
/// member past it.
fn render_lines(template: &str, sender: &str, mentions: &[String]) -> Vec<String> {
    let sender = format!("@{sender}");
    let fill = |chunk: &str| {
        template
            .replace("{mentions}", chunk)
            .replace("{sender}", &sender)
    };
    let (first, mut rest) = take_fitting(mentions, |chunk| {
        crate::twitch::chat_sender::fits_outbound(&fill(chunk))
    });
    let mut lines = vec![fill(&first)];
    while !rest.is_empty() {
        let (chunk, tail) = take_fitting(rest, crate::twitch::chat_sender::fits_outbound);
        lines.push(chunk);
        rest = tail;
    }
    lines
}

/// The longest prefix of `mentions`, joined by spaces, that `fits`, and the
/// rest. Takes at least one mention, so a caller looping on the rest always
/// makes progress even when a single mention does not fit.
fn take_fitting(mentions: &[String], fits: impl Fn(&str) -> bool) -> (String, &[String]) {
    let Some((head, tail)) = mentions.split_first() else {
        return (String::new(), mentions);
    };
    let mut chunk = head.clone();
    let mut taken = 1;
    for mention in tail {
        let candidate = format!("{chunk} {mention}");
        if !fits(&candidate) {
            break;
        }
        chunk = candidate;
        taken += 1;
    }
    (chunk, mentions.get(taken..).unwrap_or_default())
}

/// Apply the create/add rules to a file that may predate them: names are
/// lowercased (the trigger lowercases before lookup, so an uppercase key
/// never fired), and pings with an invalid name or template and members
/// whose id is not a Twitch user id or whose snapshot is not a Twitch login
/// (they end up in dashboard URL paths and mentions) are dropped with a
/// warning. On a lowercase collision the key that was already lowercase wins.
fn sanitize_loaded(pings: HashMap<String, Ping>) -> HashMap<String, Ping> {
    let mut entries: Vec<(String, Ping)> = pings.into_iter().collect();
    entries.sort_by_key(|(name, _)| *name != name.to_ascii_lowercase());
    let mut out = HashMap::with_capacity(entries.len());
    for (raw_name, mut ping) in entries {
        let name = raw_name.to_ascii_lowercase();
        if let Err(error) = validate_name(&name).and_then(|()| validate_template(&ping.template)) {
            crate::log_handled!(warn, error, ping = %raw_name, "Dropping invalid ping on load");
            continue;
        }
        if out.contains_key(&name) {
            warn!(ping = %raw_name, "Dropping ping whose lowercased name is taken on load");
            continue;
        }
        ping.members.retain(|id, login| {
            login.make_ascii_lowercase();
            let valid = is_user_id(id) && is_valid_twitch_login(login);
            if !valid {
                warn!(ping = %name, user_id = %id, member = %login, "Dropping invalid member on load");
            }
            valid
        });
        out.insert(name, ping);
    }
    out
}

#[cfg(test)]
#[expect(
    clippy::disallowed_methods,
    reason = "test fixtures seed files directly"
)]
pub(crate) mod tests {
    use async_trait::async_trait;

    use super::*;
    use crate::twitch::helix_users::UserLookupError;

    /// Helix over a fixed `user id → login` table; `down` fails every call.
    #[derive(Default)]
    pub(crate) struct FakeUsers {
        logins: HashMap<String, String>,
        down: bool,
    }

    impl FakeUsers {
        fn with(users: &[(&str, &str)]) -> Arc<Self> {
            Arc::new(Self {
                logins: users
                    .iter()
                    .map(|(id, login)| ((*id).to_owned(), (*login).to_owned()))
                    .collect(),
                down: false,
            })
        }
    }

    #[async_trait]
    impl UserLookup for FakeUsers {
        async fn user_id_by_login(&self, login: &str) -> Result<Option<String>, UserLookupError> {
            if self.down {
                return Err(UserLookupError::MissingToken);
            }
            Ok(self
                .logins
                .iter()
                .find(|(_, l)| *l == login)
                .map(|(id, _)| id.clone()))
        }

        async fn logins_by_ids(
            &self,
            ids: &[&str],
        ) -> Result<HashMap<String, String>, UserLookupError> {
            if self.down {
                return Err(UserLookupError::MissingToken);
            }
            Ok(ids
                .iter()
                .filter_map(|id| Some(((*id).to_owned(), self.logins.get(*id)?.clone())))
                .collect())
        }
    }

    async fn load(dir: &Path) -> Result<PingManager> {
        PingManager::load(dir, &FakeUsers::default()).await
    }

    fn empty_manager(dir: &Path) -> PingManager {
        PingManager {
            store: PingStore {
                pings: HashMap::new(),
            },
            last_triggered: HashMap::new(),
            path: dir.join(PINGS_FILENAME),
        }
    }

    async fn test_manager(dir: &Path) -> PingManager {
        let mut mgr = empty_manager(dir);
        mgr.create_ping("test", "Hey {mentions}!".into(), "1".into(), "admin".into())
            .await
            .unwrap();
        mgr
    }

    /// A handle over `dir` with ping `grp` (`template`) whose members are
    /// `(user id, login)`.
    async fn handle_with(
        dir: &Path,
        users: Arc<FakeUsers>,
        template: &str,
        members: &[(&str, &str)],
    ) -> PingHandle {
        let handle = PingHandle::load(dir, users).await.unwrap();
        handle
            .create_ping("grp".into(), template.into(), "1".into(), "admin".into())
            .await
            .unwrap();
        for (id, login) in members {
            handle
                .add_member("grp".into(), (*id).into(), (*login).into())
                .await
                .unwrap();
        }
        handle
    }

    async fn fire(handle: &PingHandle, sender: (&str, &str)) -> TriggerDecision {
        handle
            .try_record_trigger(
                "grp".into(),
                Some(sender.0.into()),
                sender.1.into(),
                Duration::ZERO,
                false,
            )
            .await
    }

    #[tokio::test]
    async fn create_ping_rejects_a_built_in_command_name() {
        let dir = tempfile::tempdir().unwrap();
        let mut mgr = empty_manager(dir.path());

        // `!lb` is a registered command, so the dispatcher would always win
        // this word and the ping would never fire.
        let err = mgr
            .create_ping("lb", "Hey {mentions}!".into(), "1".into(), "admin".into())
            .await
            .expect_err("a built-in command name must be rejected");
        assert!(
            matches!(err, PingError::ReservedCommand { ref name } if name == "lb"),
            "{err}"
        );

        // The name is lowercased before the check, so casing is no escape.
        assert!(
            mgr.create_ping("LB", "Hey {mentions}!".into(), "1".into(), "admin".into())
                .await
                .is_err()
        );

        // A name that is not a command is still fine.
        mgr.create_ping("uwu", "Hey {mentions}!".into(), "1".into(), "admin".into())
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn handle_normalizes_names_and_publishes_them() {
        let dir = tempfile::tempdir().unwrap();
        let handle = PingHandle::load(dir.path(), Arc::new(FakeUsers::default()))
            .await
            .unwrap();
        let names = handle.names();
        handle
            .create_ping(
                " Kaffee ".into(),
                "{mentions}".into(),
                "1".into(),
                "admin".into(),
            )
            .await
            .unwrap();
        assert_eq!(*names.borrow(), HashSet::from(["kaffee".to_owned()]));
        handle
            .add_member("KAFFEE".into(), "1".into(), "Alice".into())
            .await
            .unwrap();
        assert!(matches!(
            handle
                .try_record_trigger(
                    "Kaffee".into(),
                    Some("1".into()),
                    "alice".into(),
                    Duration::ZERO,
                    false
                )
                .await,
            TriggerDecision::Fire(_)
        ));
        handle.delete_ping("kaffee".into()).await.unwrap();
        assert!(names.borrow().is_empty());
    }

    #[tokio::test]
    async fn edit_template_preserves_members() {
        let dir = tempfile::tempdir().unwrap();
        let mut mgr = test_manager(dir.path()).await;
        mgr.add_member("test", "1", "alice").await.unwrap();
        mgr.add_member("test", "2", "bob").await.unwrap();
        mgr.edit_template("test", "Updated {mentions}".into())
            .await
            .unwrap();
        let ping = mgr.store.pings.get("test").unwrap();
        assert!(ping.members.contains_key("1"));
        assert!(ping.members.contains_key("2"));
        assert_eq!(ping.members.len(), 2);
    }

    /// Logins are rendered into mentions and ids into dashboard URL paths
    /// (`/pings/<p>/members/<id>/delete`); a path-shaped member once let a
    /// Mod's ✕ click POST somewhere else.
    #[tokio::test]
    async fn add_member_rejects_non_login_names_and_non_numeric_ids() {
        let dir = tempfile::tempdir().unwrap();
        let mut mgr = test_manager(dir.path()).await;
        for bad in ["../../victim/delete?", "a b", "@alice", "", &"a".repeat(26)] {
            assert!(
                matches!(
                    mgr.add_member("test", "1", bad).await,
                    Err(PingError::InvalidMember { .. })
                ),
                "{bad:?}"
            );
        }
        for bad_id in ["", "../1", "12a"] {
            assert!(
                matches!(
                    mgr.add_member("test", bad_id, "alice").await,
                    Err(PingError::InvalidMember { .. })
                ),
                "{bad_id:?}"
            );
        }
        mgr.add_member("test", "99", "Alice_99").await.unwrap();
        let ping = mgr.store.pings.get("test").unwrap();
        assert_eq!(
            ping.members,
            BTreeMap::from([("99".to_owned(), "alice_99".to_owned())])
        );
    }

    #[tokio::test]
    async fn remove_member_falls_back_to_the_login_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let mut mgr = test_manager(dir.path()).await;
        mgr.add_member("test", "1", "alice").await.unwrap();
        mgr.add_member("test", "2", "bob").await.unwrap();
        // A typed login that now resolves to someone else's id removes nobody.
        assert!(matches!(
            mgr.remove_member("test", Some("3"), "alice").await,
            Err(PingError::NotMember { .. })
        ));
        assert_eq!(
            mgr.remove_member("test", None, "Alice").await.unwrap(),
            "alice"
        );
        assert_eq!(
            mgr.remove_member("test", Some("2"), "bob").await.unwrap(),
            "bob"
        );
        assert!(mgr.store.pings["test"].members.is_empty());
    }

    #[tokio::test]
    async fn edit_template_nonexistent_ping_errors() {
        let dir = tempfile::tempdir().unwrap();
        let mut mgr = test_manager(dir.path()).await;
        let result = mgr.edit_template("nope", "whatever".into()).await;
        assert!(matches!(result, Err(PingError::NotFound { .. })));
    }

    #[tokio::test]
    async fn create_ping_rejects_newline_in_template() {
        let dir = tempfile::tempdir().unwrap();
        let mut mgr = empty_manager(dir.path());
        let result = mgr
            .create_ping(
                "bad",
                "Hey {mentions}\r\nPRIVMSG #other :pwned".into(),
                "1".into(),
                "admin".into(),
            )
            .await;
        assert!(matches!(result, Err(PingError::ControlChars)));
        assert!(!mgr.store.pings.contains_key("bad"));
    }

    #[tokio::test]
    async fn edit_template_rejects_control_chars() {
        let dir = tempfile::tempdir().unwrap();
        let mut mgr = test_manager(dir.path()).await;
        let result = mgr.edit_template("test", "Hey\x00injection".into()).await;
        assert!(matches!(result, Err(PingError::ControlChars)));
        assert_eq!(
            mgr.store.pings.get("test").unwrap().template,
            "Hey {mentions}!"
        );
    }

    #[tokio::test]
    async fn failed_save_reverts_in_memory_change() {
        let dir = tempfile::tempdir().unwrap();
        let mut mgr = test_manager(dir.path()).await;
        // Unwritable target: the parent directory does not exist.
        mgr.path = dir.path().join("gone").join(PINGS_FILENAME);

        assert!(matches!(
            mgr.create_ping("new", "Hi {mentions}".into(), "1".into(), "admin".into())
                .await,
            Err(PingError::Persist(_))
        ));
        assert!(!mgr.store.pings.contains_key("new"));

        assert!(matches!(
            mgr.add_member("test", "1", "alice").await,
            Err(PingError::Persist(_))
        ));
        assert!(!mgr.is_member("test", "1"));

        assert!(matches!(
            mgr.delete_ping("test").await,
            Err(PingError::Persist(_))
        ));
        assert!(mgr.store.pings.contains_key("test"));
    }

    #[tokio::test]
    async fn load_drops_pings_with_invalid_template_on_disk() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(PINGS_FILENAME);
        let raw = "(pings: {\n  \"good\": (template: \"Hey {mentions}!\", members: {}, cooldown: None, created_by: \"admin\"),\n  \"bad\": (template: \"Hey {mentions}\\r\\nPRIVMSG #other :pwned\", members: {}, cooldown: None, created_by: \"admin\"),\n})\n";
        std::fs::write(&path, raw).unwrap();
        let mgr = load(dir.path()).await.unwrap();
        assert!(mgr.store.pings.contains_key("good"));
        assert!(
            !mgr.store.pings.contains_key("bad"),
            "ping with control chars must be dropped on load"
        );
    }

    #[tokio::test]
    async fn load_lowercases_names_and_drops_invalid_members() {
        let dir = tempfile::tempdir().unwrap();
        let raw = r#"(pings: {
            "Kaffee": (template: "{mentions}", members: {"1": "Alice", "2": "../../victim/delete?"}, cooldown: None, created_by: "admin"),
            "kaffee": (template: "{mentions}", members: {"3": "bob"}, cooldown: None, created_by: "admin"),
            "bad name": (template: "{mentions}", members: {"4": "carol"}, cooldown: None, created_by: "admin"),
            "Tee": (template: "{mentions}", members: {"5": "Dora", "../x": "eve"}, cooldown: None, created_by: "admin"),
        })"#;
        std::fs::write(dir.path().join(PINGS_FILENAME), raw).unwrap();
        let mgr = load(dir.path()).await.unwrap();
        let mut names: Vec<&str> = mgr.store.pings.keys().map(String::as_str).collect();
        names.sort_unstable();
        assert_eq!(names, ["kaffee", "tee"]);
        assert!(
            mgr.is_member("kaffee", "3"),
            "the key that was already lowercase wins a collision"
        );
        assert_eq!(
            mgr.store.pings["tee"].members,
            BTreeMap::from([("5".to_owned(), "dora".to_owned())])
        );
    }

    #[tokio::test]
    async fn unparseable_file_is_an_error_not_an_empty_store() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(PINGS_FILENAME), "not ron").unwrap();
        assert!(
            load(dir.path()).await.is_err(),
            "starting empty would overwrite every ping on the next save"
        );
    }

    const LEGACY: &str = r#"(pings: {
        "kaffee": (template: "{mentions}", members: ["Alice", "ghost"], cooldown: Some(60), created_by: "admin", fire_count: 3),
        "tee": (template: "{mentions}", members: [], cooldown: None, created_by: "admin"),
    })"#;

    #[tokio::test]
    async fn legacy_login_file_migrates_to_user_ids() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(PINGS_FILENAME);
        std::fs::write(&path, LEGACY).unwrap();

        let mgr = PingManager::load(
            dir.path(),
            &*FakeUsers::with(&[("100", "alice"), ("999", "admin")]),
        )
        .await
        .unwrap();

        let kaffee = &mgr.store.pings["kaffee"];
        assert_eq!(
            kaffee.members,
            BTreeMap::from([("100".to_owned(), "alice".to_owned())]),
            "known login keyed by id, unknown login dropped"
        );
        assert_eq!(kaffee.created_by_id, "999");
        assert_eq!((kaffee.cooldown, kaffee.fire_count), (Some(60), 3));
        assert!(mgr.store.pings["tee"].members.is_empty());
        assert_eq!(mgr.store.pings["tee"].created_by_id, "999");
        assert_eq!(
            std::fs::read_to_string(dir.path().join("pings.pre-user-ids.ron")).unwrap(),
            LEGACY
        );
        let reloaded = load(dir.path()).await.unwrap();
        assert!(
            reloaded.is_member("kaffee", "100"),
            "saved in the id format"
        );
    }

    #[tokio::test]
    async fn legacy_migration_with_helix_down_fails_and_keeps_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(PINGS_FILENAME);
        std::fs::write(&path, LEGACY).unwrap();
        let down = FakeUsers {
            down: true,
            ..FakeUsers::default()
        };
        assert!(PingManager::load(dir.path(), &down).await.is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), LEGACY);
        assert!(!dir.path().join("pings.pre-user-ids.ron").exists());
    }

    #[tokio::test]
    async fn edit_template_persists_to_disk() {
        let dir = tempfile::tempdir().unwrap();
        let mut mgr = test_manager(dir.path()).await;
        mgr.edit_template("test", "Persisted {mentions}".into())
            .await
            .unwrap();
        let mgr2 = load(dir.path()).await.unwrap();
        assert_eq!(
            mgr2.store.pings.get("test").unwrap().template,
            "Persisted {mentions}"
        );
    }

    #[tokio::test]
    async fn try_record_trigger_claims_atomically_outside_the_helix_call() {
        struct BlockingUsers {
            entered: tokio::sync::Notify,
            release: tokio::sync::Notify,
        }

        #[async_trait]
        impl UserLookup for BlockingUsers {
            async fn user_id_by_login(&self, _: &str) -> Result<Option<String>, UserLookupError> {
                Ok(None)
            }
            async fn logins_by_ids(
                &self,
                _: &[&str],
            ) -> Result<HashMap<String, String>, UserLookupError> {
                self.entered.notify_one();
                self.release.notified().await;
                Ok(HashMap::from([("1".into(), "alice_now".into())]))
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let users = Arc::new(BlockingUsers {
            entered: tokio::sync::Notify::new(),
            release: tokio::sync::Notify::new(),
        });
        let handle = PingHandle::load(dir.path(), users.clone()).await.unwrap();
        handle
            .create_ping(
                "grp".into(),
                "Hey {mentions}!".into(),
                "1".into(),
                "admin".into(),
            )
            .await
            .unwrap();
        for (id, login) in [("1", "alice"), ("2", "bob")] {
            handle
                .add_member("grp".into(), id.into(), login.into())
                .await
                .unwrap();
        }

        let cooldown = Duration::from_secs(300);
        let first_handle = handle.clone();
        let first = tokio::spawn(async move {
            first_handle
                .try_record_trigger(
                    "grp".into(),
                    Some("2".into()),
                    "bob".into(),
                    cooldown,
                    false,
                )
                .await
        });

        // Wait until the first trigger has claimed the fire and is blocked on Helix.
        users.entered.notified().await;

        // A second trigger must not block on Helix and must see the cooldown.
        let second = handle
            .try_record_trigger(
                "grp".into(),
                Some("2".into()),
                "bob".into(),
                cooldown,
                false,
            )
            .await;
        assert!(matches!(second, TriggerDecision::OnCooldown(r) if r.as_secs() <= 300));

        users.release.notify_one();
        match first.await.unwrap() {
            TriggerDecision::Fire(lines) => assert_eq!(lines, ["Hey @alice_now @bob!"]),
            other => panic!("expected Fire on first call, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn try_record_trigger_respects_membership() {
        let dir = tempfile::tempdir().unwrap();
        let handle = handle_with(dir.path(), Arc::default(), "{mentions}", &[("1", "alice")]).await;
        assert!(matches!(
            fire(&handle, ("2", "stranger")).await,
            TriggerDecision::Skip
        ));
        let decision = fire(&handle, ("1", "alice")).await;
        assert!(
            matches!(decision, TriggerDecision::Fire(_)),
            "sole member with no {{sender}} in template should fire, got {decision:?}"
        );
    }

    #[tokio::test]
    async fn try_record_trigger_public_allows_non_members() {
        let dir = tempfile::tempdir().unwrap();
        let handle = handle_with(dir.path(), Arc::default(), "{mentions}", &[("1", "alice")]).await;
        let decision = handle
            .try_record_trigger("grp".into(), None, "bot".into(), Duration::ZERO, true)
            .await;
        assert!(
            matches!(decision, TriggerDecision::Fire(_)),
            "public=true should allow non-members to fire, got {decision:?}"
        );
    }

    #[tokio::test]
    async fn sender_is_mentioned_without_sender_placeholder() {
        let dir = tempfile::tempdir().unwrap();
        let members = [("1", "alice"), ("2", "bob")];
        let handle = handle_with(dir.path(), Arc::default(), "{mentions}", &members).await;
        let TriggerDecision::Fire(lines) = fire(&handle, ("1", "alice")).await else {
            panic!("must fire");
        };
        assert_eq!(lines, ["@alice @bob"]);
    }

    #[tokio::test]
    async fn sender_is_excluded_by_id_with_sender_placeholder() {
        let dir = tempfile::tempdir().unwrap();
        let members = [("1", "alice"), ("2", "bob")];
        let template = "{sender} pinged {mentions}";
        let handle = handle_with(dir.path(), Arc::default(), template, &members).await;
        let TriggerDecision::Fire(lines) = fire(&handle, ("1", "alice")).await else {
            panic!("must fire");
        };
        assert_eq!(lines, ["@alice pinged @bob"]);
    }

    #[tokio::test]
    async fn sole_member_with_sender_placeholder_skips() {
        let dir = tempfile::tempdir().unwrap();
        let template = "{sender} pinged {mentions}";
        let handle = handle_with(dir.path(), Arc::default(), template, &[("1", "alice")]).await;
        assert!(matches!(
            fire(&handle, ("1", "alice")).await,
            TriggerDecision::Skip
        ));
    }

    /// ADR-0021: a renamed member keeps the membership and is mentioned under
    /// the new login; a different user who took the old login is no member.
    #[tokio::test]
    async fn renamed_member_stays_and_is_mentioned_by_new_login() {
        let dir = tempfile::tempdir().unwrap();
        let users = FakeUsers::with(&[("1", "alice_new"), ("2", "bob")]);
        let members = [("1", "alice"), ("2", "bob")];
        let handle = handle_with(dir.path(), users, "{mentions}", &members).await;

        assert!(
            matches!(fire(&handle, ("3", "alice")).await, TriggerDecision::Skip),
            "the old login's new owner is no member"
        );
        let TriggerDecision::Fire(lines) = fire(&handle, ("1", "alice_new")).await else {
            panic!("the renamed member still fires");
        };
        assert_eq!(lines, ["@alice_new @bob"]);
        let view = handle.get_one("grp".into()).await.unwrap();
        assert_eq!(view.members["1"], "alice_new", "snapshot refreshed");
        let reloaded = load(dir.path()).await.unwrap();
        assert_eq!(reloaded.store.pings["grp"].members["1"], "alice_new");
    }

    #[tokio::test]
    async fn helix_failure_mentions_snapshots() {
        let dir = tempfile::tempdir().unwrap();
        let down = Arc::new(FakeUsers {
            down: true,
            ..FakeUsers::default()
        });
        let handle = handle_with(dir.path(), down, "{mentions}", &[("1", "alice")]).await;
        let TriggerDecision::Fire(lines) = fire(&handle, ("1", "alice")).await else {
            panic!("must fire");
        };
        assert_eq!(lines, ["@alice"]);
    }

    #[test]
    fn large_group_spreads_over_messages_without_losing_anyone() {
        // 25-char logins: about 18 fit one 480-byte line.
        let mentions: Vec<String> = (0..60)
            .map(|i| format!("@viewer_{i:02}_{}", "x".repeat(15)))
            .collect();
        let lines = render_lines("Raid {mentions}!", "someone", &mentions);
        assert!(lines.len() > 1, "{lines:?}");
        assert!(lines[0].starts_with("Raid @viewer_00") && lines[0].ends_with('!'));
        assert!(
            lines
                .iter()
                .all(|l| crate::twitch::chat_sender::fits_outbound(l)),
            "every line passes the outbound clamp untouched"
        );
        let mentioned: Vec<&str> = lines
            .iter()
            .flat_map(|l| l.split(' '))
            .filter(|w| w.starts_with('@'))
            .map(|w| w.trim_end_matches('!'))
            .collect();
        assert_eq!(mentioned, mentions, "every member once, in order");
    }
}
