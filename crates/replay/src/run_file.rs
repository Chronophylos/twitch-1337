//! The run file: JSON lines, only appended to. An aborted run keeps every answer
//! that arrived. Requests open at that moment are sent again. Reviews are added
//! to the same file.
//!
//! It holds no chat text, SOUL, Watchlist or key. Sources are named by date,
//! line and hash. An answer belongs to the hash of the exact request, so it can
//! never be used for another one.

use std::collections::{BTreeMap, HashMap};
use std::fs::{File, TryLockError};
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};

use eyre::{Result, WrapErr as _, bail, ensure};
use jiff::Timestamp;
use jiff::civil::Time;
use serde::{Deserialize, Serialize};
use twitch_1337_core::ai::proactive::decision::PROMPT_VERSION;
use twitch_1337_core::ai::proactive::{Choice, Verdict};

use crate::inputs::{Chat, Inputs, Position, Source, sha256};
use crate::limits::LimitArgs;
use crate::metrics::Stratum;

#[derive(Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Record {
    /// Starts the file and every classification that continues it.
    Run(Run),
    Decision(Decision),
    /// A review starts. How the batches were grouped then follows from the lines
    /// before it, and with that how many batches each verdict stands for.
    Review,
    Judgment(Judgment),
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Run {
    pub prompt_version: u32,
    pub soul_sha256: String,
    pub watchlist_sha256: Option<String>,
    /// Decides on which date a line falls.
    pub ritual_at: Time,
    pub sources: Vec<Source>,
    pub limits: LimitArgs,
    pub profiles: Vec<Profile>,
    /// Every batch to judge, so totals do not need the Transcripts. Missing in
    /// files of the first version.
    pub batches: Option<Vec<BatchRef>>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct BatchRef {
    /// Of everything but the model, so a judgment holds for every profile.
    pub sha256: String,
    /// One per profile, in the order of [`Run::profiles`].
    pub requests: Vec<String>,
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
        /// Every reported probability, by question and choice.
        probabilities: BTreeMap<String, BTreeMap<String, f64>>,
        selected: Option<Position>,
    },
    /// The model answered, but not with one of its choices. Counts as silence.
    Unusable,
    /// No answer. Asked again when the run is continued.
    Failed { reason: String },
}

/// What a person thinks of one batch.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Judgment {
    pub batch_sha256: String,
    pub rating: Rating,
    /// Messages Aurora could have reacted to.
    pub suitable: Vec<Position>,
}

impl Judgment {
    /// Not for skipped ones.
    pub fn is_positive(&self) -> bool {
        matches!(self.rating, Rating::Good | Rating::Acceptable)
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Rating {
    Good,
    Acceptable,
    Bad,
    Skip,
}

/// The model said speak.
#[derive(Clone, Copy, Debug)]
pub struct Speak {
    pub probability: f64,
    pub selected: Option<Position>,
}

impl Speak {
    pub fn reaches(&self, percent: u8) -> bool {
        let verdict = Verdict {
            choice: Choice::Speak,
            probability: self.probability,
            selected: None,
        };
        verdict.reaches(percent)
    }
}

impl Decision {
    /// The model answered, also if nobody can use what it said.
    pub fn is_answer(&self) -> bool {
        !matches!(self.result, Outcome::Failed { .. })
    }

    pub fn speak(&self) -> Option<Speak> {
        match &self.result {
            Outcome::Answered {
                choice,
                probability,
                selected,
                ..
            } if choice == Choice::Speak.key() => Some(Speak {
                probability: *probability,
                selected: *selected,
            }),
            _ => None,
        }
    }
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
            ritual_at: inputs.ritual_at,
            sources,
            limits,
            profiles,
            batches: None,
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
        if self.ritual_at != now.ritual_at {
            changes.push("the time of the Ritual".to_owned());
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
    /// By batch. The last one counts.
    judgments: HashMap<String, Judgment>,
    /// The group of every batch in each review that changed the grouping.
    groupings: Vec<HashMap<String, Stratum>>,
    /// A verdict from before reviews were marked, so nobody knows its weight.
    has_unplaced_verdict: bool,
    /// Bytes up to the end of the last complete line.
    complete: u64,
}

impl RunFile {
    /// Refuses a file that is not a run file, so nothing else is ever changed.
    pub fn read(path: &Path) -> Result<Self> {
        Self::parse(&mut open(path, File::options().read(true))?, path)
    }

    /// Read the file to continue it. The lock comes first, so no other run can
    /// add answers in between.
    pub fn read_locked(path: &Path) -> Result<(File, Self)> {
        let mut file = open(path, File::options().read(true).append(true))?;
        lock(&file)?;
        let stored = Self::parse(&mut file, path)?;
        Ok((file, stored))
    }

    fn parse(file: &mut File, path: &Path) -> Result<Self> {
        let not_a_run = || format!("{} is not a run file", path.display());
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes).wrap_err("read the run file")?;
        // An aborted write leaves half a line, maybe cut inside a letter.
        let complete = bytes.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1);
        let text = std::str::from_utf8(&bytes[..complete]).wrap_err_with(not_a_run)?;
        let mut file = Self {
            complete: complete as u64,
            ..Self::default()
        };
        let mut review_starts = false;
        for (index, line) in text.lines().enumerate() {
            match serde_json::from_str(line)
                .wrap_err_with(|| format!("{}, line {}", not_a_run(), index + 1))?
            {
                Record::Run(run) => file.runs.push(run),
                Record::Decision(decision) => file.insert(decision),
                Record::Review => review_starts = true,
                Record::Judgment(judgment) => {
                    // Not at the start: a review without a verdict drew nothing.
                    if std::mem::take(&mut review_starts) {
                        file.remember_groups()?;
                    }
                    file.has_unplaced_verdict |= file.groupings.is_empty();
                    file.judgments
                        .insert(judgment.batch_sha256.clone(), judgment);
                }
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

    fn remember_groups(&mut self) -> Result<()> {
        let mut groups = HashMap::new();
        for batch in self.batches()? {
            if let Some(stratum) = Stratum::of(self, batch)? {
                groups.insert(batch.sha256.clone(), stratum);
            }
        }
        if self.groupings.last() != Some(&groups) {
            self.groupings.push(groups);
        }
        Ok(())
    }

    /// The groups a batch was drawn from, review by review. Batches with the same
    /// history always had the same chance to be reviewed.
    pub fn history(&self, batch_sha256: &str) -> Vec<Option<Stratum>> {
        let group = |groups: &HashMap<String, Stratum>| groups.get(batch_sha256).copied();
        self.groupings.iter().map(group).collect()
    }

    pub fn has_unplaced_verdict(&self) -> bool {
        self.has_unplaced_verdict
    }

    pub fn last_run(&self) -> Result<&Run> {
        self.runs
            .last()
            .ok_or_else(|| eyre::eyre!("empty run file"))
    }

    /// Of the last run.
    pub fn batches(&self) -> Result<&[BatchRef]> {
        self.last_run()?.batches.as_deref().ok_or_else(|| {
            eyre::eyre!(
                "this file is from an older version of the tool. Run its `classify` command again; stored answers are kept and not paid again."
            )
        })
    }

    pub fn judgment(&self, batch_sha256: &str) -> Option<&Judgment> {
        self.judgments.get(batch_sha256)
    }

    /// The chat of the last run. Refused if any of its sources has changed.
    pub fn chat(&self, inputs: &Inputs) -> Result<Chat> {
        let stored = self.last_run()?;
        let dates: Vec<_> = stored.sources.iter().map(|source| source.date).collect();
        let chat = inputs.chat(dates.iter().copied())?;
        for date in &dates {
            ensure!(
                chat.sources.iter().any(|source| source.date == *date),
                "the Transcript of {date} is gone, so its answers cannot be used"
            );
        }
        // Profiles can have changed since, the answers belong to the stored ones.
        self.check(&Run::new(
            inputs,
            chat.sources.clone(),
            stored.limits.clone(),
            stored.profiles.clone(),
        ))?;
        Ok(chat)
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

/// Refuses links and folders.
fn open(path: &Path, options: &std::fs::OpenOptions) -> Result<File> {
    let not_a_run = || format!("{} is not a run file", path.display());
    let meta = path.symlink_metadata().wrap_err_with(not_a_run)?;
    ensure!(meta.is_file(), not_a_run());
    options.open(path).wrap_err_with(not_a_run)
}

/// Held until the file is closed, also by a crash.
fn lock(file: &File) -> Result<()> {
    match file.try_lock() {
        Ok(()) => Ok(()),
        Err(TryLockError::WouldBlock) => bail!("another run is using this file"),
        Err(TryLockError::Error(error)) => Err(error).wrap_err("lock --out"),
    }
}

/// The data dir and its folders, any of which can be a link to another place.
const DATA_FOLDERS: [&str; 5] = [
    "",
    "memories",
    "memories/scratch",
    "memories/transcripts",
    "memories/users",
];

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
    for folder in DATA_FOLDERS {
        let folder = data_dir.join(folder);
        if folder.exists() {
            ensure!(
                !parent.starts_with(folder.canonicalize().wrap_err("data dir")?),
                "--out must be outside the data dir"
            );
        }
    }
    Ok(parent.join(name))
}

pub struct Appender(File);

impl Appender {
    pub fn create(path: &Path, run: Run) -> Result<Self> {
        let file = File::options()
            .append(true)
            .create_new(true)
            .open(path)
            .wrap_err("create --out")?;
        lock(&file)?;
        Self::start(file, run)
    }

    /// Continue the file of [`RunFile::read_locked`] with another run.
    pub fn resume(file: File, stored: &RunFile, run: Run) -> Result<Self> {
        let Self(file) = Self::review(file, stored)?;
        Self::start(file, run)
    }

    /// Add judgments to the file of [`RunFile::read_locked`].
    pub fn review(file: File, stored: &RunFile) -> Result<Self> {
        file.set_len(stored.complete)
            .wrap_err("shorten the run file")?;
        Ok(Self(file))
    }

    fn start(file: File, run: Run) -> Result<Self> {
        let mut appender = Self(file);
        appender.write(&Record::Run(run))?;
        Ok(appender)
    }

    pub fn decision(&mut self, decision: Decision) -> Result<()> {
        self.write(&Record::Decision(decision))
    }

    /// Goes before the first judgment of every review.
    pub fn review_starts(&mut self) -> Result<()> {
        self.write(&Record::Review)
    }

    pub fn judgment(&mut self, judgment: Judgment) -> Result<()> {
        self.write(&Record::Judgment(judgment))
    }

    fn write(&mut self, record: &Record) -> Result<()> {
        let mut line = serde_json::to_vec(record)?;
        line.push(b'\n');
        self.0.write_all(&line).wrap_err("write --out")
    }
}
