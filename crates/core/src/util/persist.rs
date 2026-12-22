//! Reading and writing the state files under `$DATA_DIR` (ADR-0024).
//!
//! Saving serializes to RON, writes a unique sibling tmp file
//! (`.<name>.<pid>.<n>.tmp`), syncs it to disk, then renames it onto the
//! target. Readers and a host crash see either the old or the new file, never
//! a torn one. The directory is not synced, so a host crash can still lose the
//! latest save. Callers should pass a path ending in `.ron`.
//!
//! Loading goes through [`load_or_refuse`] for data people made and
//! [`load_or_set_aside`] for the rest, so a damaged file is never overwritten
//! by the next save.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use eyre::WrapErr as _;
use serde::{Serialize, de::DeserializeOwned};
use thiserror::Error;
use tracing::{Instrument as _, field::Empty, info_span};

/// Errors that can occur during atomic persistence operations.
#[derive(Debug, Error)]
pub enum AtomicPersistError {
    /// Failed to serialize value to RON format.
    #[error("Failed to serialize value to RON: {0}")]
    Serialization(#[from] ron::Error),

    /// Failed to write temporary file.
    #[error("Failed to write tmp file {path}: {source}")]
    WriteTmp {
        /// Path of the temporary file.
        path: PathBuf,
        /// The underlying IO error.
        source: std::io::Error,
    },

    /// Failed to rename temporary file to destination.
    #[error("Failed to rename {from} -> {to}: {source}")]
    Rename {
        /// Path of the source file.
        from: PathBuf,
        /// Path of the destination file.
        to: PathBuf,
        /// The underlying IO error.
        source: std::io::Error,
    },
}

impl AtomicPersistError {
    /// Variant name, recorded as `error.type`.
    fn variant_name(&self) -> &'static str {
        match self {
            Self::Serialization(_) => "Serialization",
            Self::WriteTmp { .. } => "WriteTmp",
            Self::Rename { .. } => "Rename",
        }
    }
}

pub type Result<T> = std::result::Result<T, AtomicPersistError>;

fn serialize<T: Serialize>(value: &T) -> Result<String> {
    ron::ser::to_string_pretty(value, ron::ser::PrettyConfig::default())
        .map_err(AtomicPersistError::Serialization)
}

/// Async byte-level atomic write — does not require `Serialize`.
/// Writes `bytes` to a `.tmp` sibling then renames onto `path`.
///
/// `file` is the `bot.persist.file` span label. Unlike the RON helpers, which
/// label with the file name, byte callers write files named after open-ended
/// input (memory files per user), so they pass a fixed kind instead.
pub async fn atomic_write_bytes_async(
    bytes: &[u8],
    path: &Path,
    file: &'static str,
) -> std::result::Result<(), AtomicPersistError> {
    traced(file, write_bytes(bytes, path, false)).await
}

/// Async variant — uses `tokio::fs` so it does not block the runtime.
/// Serializes with `ron::to_string` (compact) to match the existing tracker
/// behaviour; switch to pretty if a call-site needs human inspection.
pub async fn atomic_save_ron_async<T: Serialize>(value: &T, path: &Path) -> Result<()> {
    traced(file_label(path), save_ron(value, path, false)).await
}

/// [`atomic_save_ron_async`] for files holding credentials (OAuth tokens,
/// session refresh tokens): on unix the file ends up owner-only (`0600`)
/// regardless of the process umask.
///
/// The mode is set on the tmp file before any data is written, and the
/// rename carries it onto `path`, so a file left `0644` by an older build is
/// tightened on its next save.
pub async fn atomic_save_ron_private_async<T: Serialize>(value: &T, path: &Path) -> Result<()> {
    traced(file_label(path), save_ron(value, path, true)).await
}

/// Run one write inside a `persist.write` span labelled with `file`.
async fn traced(file: &str, write: impl Future<Output = Result<()>>) -> Result<()> {
    let span = info_span!(
        "persist.write",
        bot.persist.file = file,
        error.type = Empty,
        otel.status_code = Empty,
    );
    let result = write.instrument(span.clone()).await;
    if let Err(error) = &result {
        span.record("error.type", error.variant_name());
        span.record("otel.status_code", "ERROR");
    }
    result
}

/// `bot.persist.file` for a RON state file: its file name. Every RON file
/// has a fixed name, so this stays a bounded set; never the full path.
fn file_label(path: &Path) -> &str {
    path.file_name()
        .and_then(std::ffi::OsStr::to_str)
        .unwrap_or_default()
}

/// Sibling tmp path unique per call, so concurrent saves to one `path` never
/// share (and tear) a tmp file.
fn unique_tmp(path: &Path) -> PathBuf {
    static TMP_SEQ: AtomicU64 = AtomicU64::new(0);
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let n = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    path.with_file_name(format!(".{name}.{}.{n}.tmp", std::process::id()))
}

/// Best-effort removal of a tmp file left by a failed write or rename.
async fn cleanup_tmp(tmp: &Path) {
    if let Err(e) = tokio::fs::remove_file(tmp).await
        && e.kind() != std::io::ErrorKind::NotFound
    {
        tracing::debug!(error = %e, path = %tmp.display(), "failed to remove tmp file");
    }
}

/// `None` when the file is missing, an error when it cannot be read or parsed.
fn load<T: DeserializeOwned>(path: &Path) -> eyre::Result<Option<T>> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(Some(ron::de::from_bytes(&bytes)?)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

/// Load a state file whose data people would have to recreate. `None` means
/// the file is missing. A damaged file is an error that must stop startup; it
/// stays where it is, so a rollback finds it intact.
pub fn load_or_refuse<T: DeserializeOwned>(path: &Path) -> eyre::Result<Option<T>> {
    load(path).wrap_err_with(|| {
        format!(
            "refusing to start: {} is damaged or was written by a newer release",
            path.display()
        )
    })
}

/// Load a state file whose loss is cheap. `None` means start empty: the file
/// is missing, or it was damaged and has been set aside.
///
/// Fails only when a damaged file cannot be renamed. Callers must then stop,
/// because the next save would overwrite it.
pub fn load_or_set_aside<T: DeserializeOwned>(path: &Path) -> eyre::Result<Option<T>> {
    match load(path) {
        Ok(loaded) => Ok(loaded),
        Err(error) => {
            set_aside(path, error)?;
            Ok(None)
        }
    }
}

/// Rename the damaged file at `path` to `<name>.quarantine-<unix_ts>` and log
/// `error`, the reason it did not load. Keeps the file's permissions.
pub(crate) fn set_aside(path: &Path, error: eyre::Report) -> eyre::Result<()> {
    let target = rename_aside(path).wrap_err_with(|| {
        format!(
            "{} is damaged ({error:#}) and could not be set aside",
            path.display()
        )
    })?;
    crate::log_handled!(
        error,
        error,
        path = %path.display(),
        target = %target.display(),
        "State file is damaged; set it aside and starting without it"
    );
    Ok(())
}

/// Rename a file that failed to load to `<name>.quarantine-<unix_ts>`, so
/// the next save cannot overwrite it. A missing file is fine.
pub(crate) fn quarantine(path: &Path) -> std::io::Result<()> {
    if !path.exists() {
        return Ok(());
    }
    let target = rename_aside(path)?;
    tracing::warn!(path = %path.display(), target = %target.display(), "file quarantined");
    Ok(())
}

/// Never replaces an earlier set-aside file: a second one within the same
/// second gets a `-<n>` suffix.
fn rename_aside(path: &Path) -> std::io::Result<PathBuf> {
    let ts = jiff::Timestamp::now().as_second();
    let mut target = path.with_extension(format!("ron.quarantine-{ts}"));
    let mut n = 1;
    while target.try_exists()? {
        target = path.with_extension(format!("ron.quarantine-{ts}-{n}"));
        n += 1;
    }
    std::fs::rename(path, &target)?;
    Ok(target)
}

/// Remove orphaned tmp files from `dir` (non-recursive, best-effort).
///
/// Call once at startup, before any writer runs. Removes new-scheme tmp files
/// (`.<name>.<pid>.<n>.tmp`) of other processes, which a crash or cancelled
/// save leaves behind, and legacy `*.ron.tmp` files from before unique tmp
/// names. A tmp of the current process is never touched.
pub fn sweep_stale_tmp(dir: &Path) {
    sweep(dir, false);
}

/// [`sweep_stale_tmp`] for a directory written only by
/// [`atomic_write_bytes_async`] (the memory store's `memories/`, `users/`,
/// `scratch/`): additionally removes legacy `<stem>.tmp` files. Never use it
/// on a directory that holds other `*.tmp` files.
pub fn sweep_stale_tmp_bytes_dir(dir: &Path) {
    sweep(dir, true);
}

fn sweep(dir: &Path, legacy_bare: bool) {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) => {
            if e.kind() != std::io::ErrorKind::NotFound {
                tracing::debug!(error = %e, dir = %dir.display(), "cannot scan for stale tmp files");
            }
            return;
        }
    };
    let me = std::process::id();
    let mut removed = 0usize;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if !is_stale_tmp(name, me, legacy_bare) {
            continue;
        }
        match std::fs::remove_file(entry.path()) {
            Ok(()) => removed += 1,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                tracing::debug!(error = %e, path = %entry.path().display(), "failed to remove stale tmp file");
            }
        }
    }
    if removed > 0 {
        tracing::info!(removed, dir = %dir.display(), "removed stale tmp files");
    }
}

fn is_stale_tmp(name: &str, me: u32, legacy_bare: bool) -> bool {
    let Some(stem) = name.strip_suffix(".tmp") else {
        return false;
    };
    if let Some(rest) = stem.strip_prefix('.')
        && let Some((rest, n)) = rest.rsplit_once('.')
        && let Some((_, pid)) = rest.rsplit_once('.')
        && !n.is_empty()
        && n.bytes().all(|b| b.is_ascii_digit())
        && let Ok(pid) = pid.parse::<u32>()
    {
        return pid != me;
    }
    stem.ends_with(".ron") || (legacy_bare && !stem.starts_with('.'))
}

async fn save_ron<T: Serialize>(value: &T, path: &Path, private: bool) -> Result<()> {
    write_bytes(serialize(value)?.as_bytes(), path, private).await
}

async fn write_bytes(bytes: &[u8], path: &Path, private: bool) -> Result<()> {
    let tmp = unique_tmp(path);
    if let Err(source) = write_tmp(&tmp, bytes, private).await {
        cleanup_tmp(&tmp).await;
        return Err(AtomicPersistError::WriteTmp { path: tmp, source });
    }
    rename(&tmp, path).await
}

/// Write `bytes` to `tmp` and sync them to disk: a rename that reaches the
/// disk before the data would leave a truncated file after a host crash.
/// `private` makes the file owner read/write only on unix.
async fn write_tmp(tmp: &Path, bytes: &[u8], private: bool) -> std::io::Result<()> {
    use tokio::io::AsyncWriteExt as _;

    let mut options = tokio::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    if private {
        options.mode(0o600);
    }
    let mut file = options.open(tmp).await?;
    // `mode` only applies when the file is created; set it explicitly as well.
    #[cfg(unix)]
    if private {
        use std::os::unix::fs::PermissionsExt as _;
        file.set_permissions(std::fs::Permissions::from_mode(0o600))
            .await?;
    }
    file.write_all(bytes).await?;
    // Reports a failed write, which `sync_all` would hide.
    file.flush().await?;
    file.sync_all().await
}

async fn rename(tmp: &Path, path: &Path) -> Result<()> {
    if let Err(source) = tokio::fs::rename(tmp, path).await {
        cleanup_tmp(tmp).await;
        return Err(AtomicPersistError::Rename {
            from: tmp.to_path_buf(),
            to: path.to_path_buf(),
            source,
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sweep_removes_stale_tmp_and_keeps_live_and_unrelated() {
        let dir = tempfile::tempdir().unwrap();
        let me = std::process::id();
        let foreign_pid = me.wrapping_add(1);
        let foreign = format!(".token.ron.{foreign_pid}.3.tmp");
        let current = format!(".token.ron.{me}.4.tmp");
        for name in [foreign.as_str(), current.as_str(), "x.ron.tmp", "notes.tmp"] {
            #[expect(clippy::disallowed_methods, reason = "test seeds files")]
            std::fs::write(dir.path().join(name), "secret").unwrap();
        }

        sweep_stale_tmp(dir.path());

        assert!(!dir.path().join(&foreign).exists());
        assert!(!dir.path().join("x.ron.tmp").exists());
        assert!(dir.path().join(&current).exists());
        assert!(dir.path().join("notes.tmp").exists());

        // Byte-file dirs additionally drop legacy `<stem>.tmp`.
        sweep_stale_tmp_bytes_dir(dir.path());
        assert!(!dir.path().join("notes.tmp").exists());
        assert!(dir.path().join(&current).exists());
    }

    #[derive(serde::Serialize, serde::Deserialize, Debug, PartialEq)]
    struct Sample {
        a: u32,
        b: String,
    }

    fn files(dir: &Path) -> Vec<PathBuf> {
        std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect()
    }

    #[test]
    fn damaged_files_are_all_set_aside_unchanged() {
        // Broken RON, a file truncated by a host crash, and invalid UTF-8,
        // within one second: a later one must not replace an earlier one.
        let damaged = [&b"(a: 1, b: "[..], b"", b"\xff\xfe"];
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store.ron");
        for bytes in damaged {
            #[expect(clippy::disallowed_methods, reason = "test seeds a damaged file")]
            std::fs::write(&path, bytes).unwrap();
            assert_eq!(load_or_set_aside::<Sample>(&path).unwrap(), None);
            assert!(!path.exists(), "the next save would overwrite it");
        }

        let kept: Vec<Vec<u8>> = files(dir.path())
            .iter()
            .map(|file| std::fs::read(file).unwrap())
            .collect();
        assert_eq!(kept.len(), damaged.len());
        for bytes in damaged {
            assert!(kept.iter().any(|k| k == bytes), "lost {bytes:?}");
        }
    }

    #[test]
    fn refused_file_is_an_error_and_stays_in_place() {
        for damaged in [&b"(a: 1, b: "[..], b"", b"\xff\xfe"] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("store.ron");
            #[expect(clippy::disallowed_methods, reason = "test seeds a damaged file")]
            std::fs::write(&path, damaged).unwrap();

            let error = load_or_refuse::<Sample>(&path).unwrap_err();

            assert!(error.to_string().contains("store.ron"), "{error}");
            assert_eq!(files(dir.path()), std::slice::from_ref(&path));
            assert_eq!(std::fs::read(&path).unwrap(), damaged);
        }
    }

    #[test]
    fn missing_file_loads_as_none() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store.ron");
        assert_eq!(load_or_set_aside::<Sample>(&path).unwrap(), None);
        assert_eq!(load_or_refuse::<Sample>(&path).unwrap(), None);
        assert!(files(dir.path()).is_empty());
    }

    /// Starting empty here would let the next save destroy the file.
    #[cfg(unix)]
    #[test]
    fn damaged_file_that_cannot_be_renamed_is_an_error() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store.ron");
        #[expect(clippy::disallowed_methods, reason = "test seeds a damaged file")]
        std::fs::write(&path, "not ron").unwrap();
        let mode =
            |mode| std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(mode));
        mode(0o500).unwrap();
        let result = load_or_set_aside::<Sample>(&path);
        mode(0o700).unwrap();

        assert!(result.is_err());
        assert_eq!(files(dir.path()), [path]);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn private_save_is_owner_only_over_world_readable_target() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("token.ron");
        // A target written by an older build.
        #[expect(clippy::disallowed_methods, reason = "test seeds a 0644 file")]
        std::fs::write(&path, "old").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        let value = Sample {
            a: 2,
            b: "secret".into(),
        };
        atomic_save_ron_private_async(&value, &path).await.unwrap();

        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "got {mode:o}");
        let loaded: Sample = ron::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(loaded, value);
        assert_eq!(tmp_files(dir.path()), Vec::<String>::new());
    }

    fn tmp_files(dir: &Path) -> Vec<String> {
        std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|n| n.ends_with(".tmp"))
            .collect()
    }

    #[tokio::test]
    async fn concurrent_saves_to_same_path_do_not_tear() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("shared.ron");
        let mut handles = Vec::new();
        for i in 0..16u32 {
            let path = path.clone();
            handles.push(tokio::spawn(async move {
                let value = vec![i; 1000];
                atomic_save_ron_async(&value, &path).await.unwrap();
            }));
        }
        for h in handles {
            h.await.unwrap();
        }
        let loaded: Vec<u32> = ron::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(loaded.len(), 1000);
        assert!(loaded.iter().all(|v| *v == loaded[0]) && loaded[0] < 16);
        assert_eq!(tmp_files(dir.path()), Vec::<String>::new());
    }
}
