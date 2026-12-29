//! The run file: JSON lines, only appended to, so an aborted run keeps every
//! answer it paid for.
//!
//! It holds no chat text, SOUL, Watchlist or key. Sources are named by date,
//! line and hash. An answer belongs to the hash of the exact request, so it can
//! never be used for another one.

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::Write as _;
use std::path::{Path, PathBuf};

use eyre::{Result, WrapErr as _, bail, ensure};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use twitch_1337_core::ai::proactive::decision::PROMPT_VERSION;

use crate::inputs::{Inputs, Position, Source, sha256};
use crate::limits::LimitArgs;

#[derive(Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Record {
    /// Starts the file and every classification that continues it.
    Run(Run),
    Decision(Decision),
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Run {
    pub prompt_version: u32,
    pub soul_sha256: String,
    pub watchlist_sha256: Option<String>,
    pub sources: Vec<Source>,
    pub limits: LimitArgs,
    pub profiles: Vec<Profile>,
}

/// What of a Decision profile decides about its answers.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Profile {
    pub name: String,
    pub model: String,
    /// `None` for the provider's default.
    pub endpoint: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Decision {
    pub profile: String,
    pub request_sha256: String,
    pub at: Timestamp,
    pub candidates: Vec<Position>,
    pub latency_ms: u64,
    /// Missing means not reported, which is not zero.
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub cost_usd: Option<f64>,
    pub result: Outcome,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Answered {
        /// `Choice::key`.
        choice: String,
        probability: f64,
        selected: Option<Position>,
    },
    /// The model answered, but not with one of its choices. Counts as silence.
    Unusable,
    /// No answer. Asked again when the run is continued.
    Failed { reason: String },
}

impl Run {
    pub fn new(
        inputs: &Inputs,
        sources: Vec<Source>,
        limits: LimitArgs,
        profiles: Vec<Profile>,
    ) -> Self {
        Self {
            prompt_version: PROMPT_VERSION,
            soul_sha256: sha256(inputs.soul.as_bytes()),
            watchlist_sha256: inputs.watchlist.as_ref().map(|w| sha256(w.as_bytes())),
            sources,
            limits,
            profiles,
        }
    }

    /// What differs from `now` where both name the same thing.
    fn changes(&self, now: &Self) -> Vec<String> {
        let mut changes = Vec::new();
        if self.prompt_version != now.prompt_version {
            changes.push("the prompt version".to_owned());
        }
        if self.soul_sha256 != now.soul_sha256 {
            changes.push("SOUL".to_owned());
        }
        if self.watchlist_sha256 != now.watchlist_sha256 {
            changes.push("the Watchlist".to_owned());
        }
        for old in &self.sources {
            if now.sources.iter().any(|s| s.date == old.date && s != old) {
                changes.push(format!("the Transcript of {}", old.date));
            }
        }
        for old in &self.profiles {
            if now.profiles.iter().any(|p| p.name == old.name && p != old) {
                changes.push(format!("the profile {:?}", old.name));
            }
        }
        changes
    }
}

#[derive(Default)]
pub struct RunFile {
    runs: Vec<Run>,
    decisions: HashMap<(String, String), Decision>,
    /// Bytes up to the end of the last complete line.
    complete: u64,
}

impl RunFile {
    /// Refuses a file that is not a run file, so nothing else is ever changed.
    pub fn read(path: &Path) -> Result<Self> {
        let not_a_run = || format!("{} is not a run file", path.display());
        let meta = path.symlink_metadata().wrap_err_with(not_a_run)?;
        ensure!(meta.is_file(), not_a_run());
        let text = std::fs::read_to_string(path).wrap_err_with(not_a_run)?;
        // An aborted write leaves half a line.
        let complete = text.rfind('\n').map_or(0, |end| end + 1);
        let mut file = Self {
            complete: complete as u64,
            ..Self::default()
        };
        for (index, line) in text[..complete].lines().enumerate() {
            match serde_json::from_str(line)
                .wrap_err_with(|| format!("{}, line {}", not_a_run(), index + 1))?
            {
                Record::Run(run) => file.runs.push(run),
                Record::Decision(decision) => file.insert(decision),
            }
            ensure!(!file.runs.is_empty(), not_a_run());
        }
        ensure!(!file.runs.is_empty(), not_a_run());
        Ok(file)
    }

    fn insert(&mut self, decision: Decision) {
        let key = (decision.profile.clone(), decision.request_sha256.clone());
        self.decisions.insert(key, decision);
    }

    pub fn last_run(&self) -> Option<&Run> {
        self.runs.last()
    }

    pub fn decision(&self, profile: &str, request_sha256: &str) -> Option<&Decision> {
        self.decisions
            .get(&(profile.to_owned(), request_sha256.to_owned()))
    }

    pub fn decisions(&self) -> impl Iterator<Item = &Decision> {
        self.decisions.values()
    }

    /// Refuse stored answers when what they are about has changed.
    pub fn check(&self, now: &Run) -> Result<()> {
        let mut changes: Vec<_> = self.runs.iter().flat_map(|run| run.changes(now)).collect();
        changes.sort_unstable();
        changes.dedup();
        if !changes.is_empty() {
            bail!(
                "changed since this run was made: {}. Its answers cannot be used; start a new run file.",
                changes.join(", ")
            );
        }
        Ok(())
    }
}

/// Where a run file may be: never in the data dir, also not through a link.
pub fn allowed_path(path: &Path, data_dir: &Path) -> Result<PathBuf> {
    let name = path
        .file_name()
        .ok_or_else(|| eyre::eyre!("--out needs a file name"))?;
    let parent = path.parent().filter(|p| !p.as_os_str().is_empty());
    let parent = parent
        .unwrap_or(Path::new("."))
        .canonicalize()
        .wrap_err("folder of --out")?;
    let data_dir = data_dir.canonicalize().wrap_err("data dir")?;
    ensure!(
        !parent.starts_with(&data_dir),
        "--out must be outside the data dir"
    );
    Ok(parent.join(name))
}

pub struct Appender(File);

impl Appender {
    /// Create the file, or continue the one `existing` was read from.
    pub fn open(path: &Path, existing: Option<&RunFile>, run: Run) -> Result<Self> {
        let mut options = OpenOptions::new();
        options.append(true);
        let file = match existing {
            Some(existing) => {
                let file = options.open(path).wrap_err("open --out")?;
                file.set_len(existing.complete).wrap_err("shorten --out")?;
                file
            }
            None => options
                .create_new(true)
                .open(path)
                .wrap_err("create --out")?,
        };
        let mut appender = Self(file);
        appender.write(&Record::Run(run))?;
        Ok(appender)
    }

    pub fn decision(&mut self, decision: Decision) -> Result<()> {
        self.write(&Record::Decision(decision))
    }

    fn write(&mut self, record: &Record) -> Result<()> {
        let mut line = serde_json::to_vec(record)?;
        line.push(b'\n');
        self.0.write_all(&line).wrap_err("write --out")
    }
}
