//! `estimate` and `classify`. Both count first; only `classify` with its flag
//! sends anything.

use std::collections::BTreeMap;
use std::io::Write;
use std::sync::Arc;

use eyre::{Result, WrapErr as _, bail, ensure};
use futures_util::{StreamExt as _, stream};
use llm::LlmError;
use llm::decision::{Answer, DecisionRequest, DecisionResponse, Question, decisions_endpoint};
use twitch_1337_core::ai::proactive::{Batch, Block, Limits, Line, decision};
use twitch_1337_core::llm_factory::{DecisionCall, LlmRegistry};
use twitch_1337_core::settings::{ProfileKind, Settings, SettingsHandle};

use crate::batches::{Interval, reconstruct};
use crate::inputs::{Chat, Entry, Inputs, Position, dates, sha256};
use crate::limits::LimitArgs;
use crate::run_file::{Appender, BatchRef, Decision, Outcome, Profile, Run, RunFile, allowed_path};
use crate::{InputArgs, LIMITS_OF_REPLAY, Selection, Target};

/// `ai.agent` of the requests.
const AGENT: &str = "aurora_replay";
const PARALLEL: usize = 4;
/// A wrong key or a provider that is down fails every time.
const MAX_FAILURES_IN_A_ROW: usize = 5;

/// A batch that `profile` has no answer for.
struct Open<'a> {
    profile: &'a Profile,
    interval: &'a Interval,
    batch: &'a Batch,
    request_sha256: String,
}

pub async fn run(
    input: &InputArgs,
    selection: &Selection,
    target: Option<&Target>,
    terminal: &mut impl Write,
) -> Result<()> {
    let inputs = Inputs::load(input)?;
    let limits = selection.limits.apply(Limits::default());
    let profiles = profiles(&inputs.settings, &selection.profiles)?;
    let chat = inputs.chat(dates(selection.from, selection.to)?)?;
    let intervals = reconstruct(&chat.entries, &limits);
    let mut run = Run::new(
        &inputs,
        chat.sources.clone(),
        LimitArgs::from(&limits),
        profiles.clone(),
    );
    let out = target
        .map(|target| allowed_path(&target.out, inputs.data_dir()))
        .transpose()?;
    let send = target.is_some_and(|target| target.send_to_provider);
    let (locked, stored) = match &out {
        Some(path) if path.symlink_metadata().is_ok() => {
            if send {
                let (file, stored) = RunFile::read_locked(path)?;
                (Some(file), Some(stored))
            } else {
                (None, Some(RunFile::read(path)?))
            }
        }
        _ => (None, None),
    };
    if let Some(stored) = &stored {
        stored.check(&run)?;
    }

    describe(&chat, &intervals, terminal)?;
    let mut open = Vec::new();
    for profile in &profiles {
        open.extend(estimate(
            &inputs,
            profile,
            &intervals,
            stored.as_ref(),
            terminal,
        )?);
    }
    write!(terminal, "\n{LIMITS_OF_REPLAY}")?;
    let (Some(target), Some(out)) = (target, out) else {
        return Ok(());
    };
    if !send {
        writeln!(
            terminal,
            "\nNothing was sent. Add --send-to-provider to send old chat, SOUL and Watchlist."
        )?;
        return Ok(());
    }
    ensure!(
        open.len() <= target.max_requests,
        "{} requests are needed, but --max-requests is {}. Nothing was sent. Choose fewer days or profiles, or raise it.",
        open.len(),
        target.max_requests
    );
    terminal.flush()?;

    let settings = SettingsHandle::from_settings(inputs.settings.clone());
    let registry = LlmRegistry::new(inputs.config.ai.as_ref(), settings);
    let calls: BTreeMap<&str, DecisionCall> = profiles
        .iter()
        .map(|profile| {
            let call = registry
                .decision_call(&inputs.settings, &profile.name)
                .wrap_err_with(|| format!("profile {:?}", profile.name))?;
            Ok((profile.name.as_str(), call))
        })
        .collect::<Result<_>>()?;
    run.batches = Some(batch_refs(&inputs, &profiles, &intervals)?);
    twitch_1337_core::install_crypto_provider();
    let http = twitch_1337_outbound::client().build()?;
    let mut file = match (locked, &stored) {
        (Some(file), Some(stored)) => Appender::resume(file, stored, run)?,
        _ => Appender::create(&out, run)?,
    };

    let total = open.len();
    let mut answers = stream::iter(&open)
        .map(|open| ask(&inputs, &calls, &http, &chat.entries, open))
        .buffer_unordered(PARALLEL);
    let (mut done, mut failed, mut in_a_row) = (0, 0, 0);
    while let Some(decision) = answers.next().await {
        let decision = decision?;
        done += 1;
        let failure = match &decision.result {
            Outcome::Failed { reason } => Some(reason.clone()),
            Outcome::Answered { .. } | Outcome::Unusable => None,
        };
        file.decision(decision)?;
        match failure {
            None => in_a_row = 0,
            Some(reason) => {
                failed += 1;
                in_a_row += 1;
                if in_a_row == MAX_FAILURES_IN_A_ROW {
                    bail!(
                        "stopped after {in_a_row} failed requests in a row ({reason}). \
                         {done} of {total} are done; run the same command to continue."
                    );
                }
            }
        }
        if done % 100 == 0 {
            writeln!(terminal, "{done} of {total}")?;
        }
    }
    writeln!(terminal, "\n{done} requests sent, {failed} failed.")?;
    Ok(())
}

fn profiles(settings: &Settings, names: &[String]) -> Result<Vec<Profile>> {
    let mut profiles: Vec<Profile> = Vec::new();
    for name in names {
        let Some(profile) = settings
            .ai
            .by_name(name)
            .filter(|p| p.kind == ProfileKind::Decision && !p.model.trim().is_empty())
        else {
            bail!("no Decision profile {name:?} with a model in settings.ron");
        };
        ensure!(
            !profiles.iter().any(|p| p.name == *name),
            "profile {name:?} is given twice"
        );
        profiles.push(Profile {
            name: profile.name.clone(),
            model: profile.model.clone(),
            // Only the origin, a base URL can hold credentials. The error
            // quotes all of it.
            endpoint: profile
                .base_url
                .as_deref()
                .map(decisions_endpoint)
                .transpose()
                .map_err(|_quoting| eyre::eyre!("the base URL of profile {name:?} is not valid"))?,
        });
    }
    Ok(profiles)
}

pub fn build_request(inputs: &Inputs, model: &str, batch: &Batch) -> DecisionRequest {
    decision::request(model, &inputs.soul, inputs.watchlist.as_deref(), batch)
}

/// Names a batch whatever model judges it.
pub fn batch_sha256(inputs: &Inputs, batch: &Batch) -> Result<String> {
    Ok(fingerprint(&build_request(inputs, "", batch))?.0)
}

fn batch_refs(
    inputs: &Inputs,
    profiles: &[Profile],
    intervals: &[Interval],
) -> Result<Vec<BatchRef>> {
    let batches = intervals.iter().filter_map(|i| i.outcome.as_ref().ok());
    batches
        .map(|batch| {
            let request = |p: &Profile| {
                let request = build_request(inputs, &p.model, batch);
                Ok(fingerprint(&request)?.0)
            };
            Ok(BatchRef {
                sha256: batch_sha256(inputs, batch)?,
                requests: profiles.iter().map(request).collect::<Result<_>>()?,
            })
        })
        .collect()
}

/// Returns the hash that ties an answer to `request`, and its size.
pub fn fingerprint(request: &DecisionRequest) -> Result<(String, usize)> {
    let body = serde_json::to_vec(request)?;
    Ok((sha256(&body), body.len()))
}

fn describe(chat: &Chat, intervals: &[Interval], terminal: &mut impl Write) -> Result<()> {
    let candidates = chat.entries.iter().filter(|e| e.is_candidate).count();
    writeln!(
        terminal,
        "{} Transcripts, {} lines, {candidates} of them ordinary chat.",
        chat.sources.len(),
        chat.entries.len(),
    )?;
    for note in &chat.notes {
        writeln!(terminal, "{note}")?;
    }
    let skipped = |wanted| {
        let is_wanted = |i: &&Interval| i.outcome.as_ref().is_err_and(|block| *block == wanted);
        intervals.iter().filter(is_wanted).count()
    };
    writeln!(
        terminal,
        "{} batches to judge. {} left out because chat was too fast, {} because they were too old.",
        intervals.iter().filter(|i| i.outcome.is_ok()).count(),
        skipped(Block::FastChat),
        skipped(Block::Stale),
    )?;
    Ok(())
}

/// Print what `profile` still needs and return it.
fn estimate<'a>(
    inputs: &Inputs,
    profile: &'a Profile,
    intervals: &'a [Interval],
    stored: Option<&RunFile>,
    terminal: &mut impl Write,
) -> Result<Vec<Open<'a>>> {
    let mut open = Vec::new();
    let (mut bytes, mut answered) = (0, 0);
    for interval in intervals {
        let Ok(batch) = &interval.outcome else {
            continue;
        };
        let request = build_request(inputs, &profile.model, batch);
        let (request_sha256, size) = fingerprint(&request)?;
        let has_answer = stored
            .and_then(|stored| stored.decision(&profile.name, &request_sha256))
            .is_some_and(|decision| !matches!(decision.result, Outcome::Failed { .. }));
        if has_answer {
            answered += 1;
        } else {
            bytes += size;
            open.push(Open {
                profile,
                interval,
                batch,
                request_sha256,
            });
        }
    }
    writeln!(
        terminal,
        "\n{} ({}): {} requests, {answered} already answered.\n  About {} KB of text, very roughly {} tokens.",
        profile.name,
        profile.model,
        open.len(),
        bytes.div_ceil(1000),
        bytes / 4,
    )?;
    let costs: Vec<f64> = stored
        .into_iter()
        .flat_map(RunFile::decisions)
        .filter(|decision| decision.profile == profile.name)
        .filter_map(|decision| decision.cost_usd)
        .collect();
    if costs.is_empty() {
        writeln!(
            terminal,
            "  Cost unknown: no answer has reported a price yet."
        )?;
    } else {
        let average = costs.iter().sum::<f64>() / costs.len() as f64;
        writeln!(
            terminal,
            "  About ${:.4} at the average price of the {} answers so far.",
            average * open.len() as f64,
            costs.len(),
        )?;
    }
    Ok(open)
}

async fn ask(
    inputs: &Inputs,
    calls: &BTreeMap<&str, DecisionCall>,
    http: &reqwest::Client,
    entries: &[Entry],
    open: &Open<'_>,
) -> Result<Decision> {
    let Some(call) = calls.get(open.profile.name.as_str()) else {
        bail!("profile {:?} is gone", open.profile.name);
    };
    let candidates = open
        .batch
        .candidates
        .iter()
        .map(|line| position(entries, line))
        .collect::<Result<Vec<_>>>()?;
    let request = build_request(inputs, &open.profile.model, open.batch);
    let started = tokio::time::Instant::now();
    let response = call.send(http, AGENT, &request).await;
    let latency = started.elapsed();
    let usage = response.as_ref().ok().and_then(|r| r.usage.as_ref());
    Ok(Decision {
        profile: open.profile.name.clone(),
        request_sha256: open.request_sha256.clone(),
        at: open.interval.at,
        latency_ms: latency.as_millis().try_into().unwrap_or(u64::MAX),
        input_tokens: usage.map(|usage| usage.input_tokens),
        output_tokens: usage.map(|usage| usage.output_tokens),
        cost_usd: usage.and_then(|usage| usage.cost),
        result: outcome(&response, &request, open.batch, &candidates),
        candidates,
    })
}

pub fn position(entries: &[Entry], line: &Arc<Line>) -> Result<Position> {
    entries
        .iter()
        .find(|entry| Arc::ptr_eq(&entry.line, line))
        .map(|entry| entry.position)
        .ok_or_else(|| eyre::eyre!("a candidate has no source"))
}

/// Of an error only what is safe: a provider can quote the chat it was sent.
fn outcome(
    response: &llm::Result<DecisionResponse>,
    request: &DecisionRequest,
    batch: &Batch,
    candidates: &[Position],
) -> Outcome {
    let failed = |reason: &str| Outcome::Failed {
        reason: reason.to_owned(),
    };
    let response = match response {
        Ok(response) => response,
        Err(LlmError::Provider { status, reason }) => {
            return failed(&format!("HTTP {status}: {reason}"));
        }
        Err(LlmError::Timeout) => return failed("timeout"),
        Err(LlmError::Http(_)) => return failed("connection"),
        Err(_) => return failed("unreadable answer"),
    };
    let Ok(verdict) = decision::verdict(&response.answers, batch) else {
        return Outcome::Unusable;
    };
    let selected = verdict.selected.and_then(|line| {
        let index = batch
            .candidates
            .iter()
            .position(|candidate| Arc::ptr_eq(candidate, &line))?;
        candidates.get(index).copied()
    });
    Outcome::Answered {
        choice: verdict.choice.key().to_owned(),
        probability: verdict.probability,
        probabilities: probabilities(request, response),
        selected,
    }
}

/// Only for choices we asked about: any other key could quote chat.
fn probabilities(
    request: &DecisionRequest,
    response: &DecisionResponse,
) -> BTreeMap<String, BTreeMap<String, f64>> {
    let mut found = BTreeMap::new();
    for (name, Question::Choice { criteria, .. }) in &request.questions {
        if let Some(Answer::Choice { probabilities, .. }) = response.answers.get(name) {
            let known = criteria
                .keys()
                .filter_map(|key| Some((key.clone(), *probabilities.get(key)?)))
                .collect();
            found.insert(name.clone(), known);
        }
    }
    found
}
