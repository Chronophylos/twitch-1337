//! Collects chat into the batches a Decision model judges.
//!
//! Every interval closes a window. A window with too many candidates is
//! dropped. The others wait in `pending` until nothing else runs. Dropped
//! lines are never judged later, but stay available as context.

use std::collections::VecDeque;
use std::sync::Arc;

use jiff::Timestamp;

use super::{Author, Block, Hidden, Limits, Line, is_recent};

/// Input of one Decision.
#[derive(Clone, Debug)]
pub struct Batch {
    /// Other lines around the candidates, oldest first. Not selectable.
    pub context: Vec<Arc<Line>>,
    /// Oldest first, never empty.
    pub candidates: Vec<Arc<Line>>,
    /// Candidates left out because there were too many or they were too old.
    pub dropped: usize,
}

/// The newest candidates.
#[derive(Debug, Default)]
struct Candidates {
    lines: VecDeque<Arc<Line>>,
    /// Left out to stay within the maximum.
    dropped: usize,
}

impl Candidates {
    fn add(&mut self, line: Arc<Line>, max: usize) {
        self.lines.push_back(line);
        while self.lines.len() > max {
            self.lines.pop_front();
            self.dropped += 1;
        }
    }
}

#[derive(Debug, Default)]
pub struct Batcher {
    window: Candidates,
    /// Candidates since the last interval, dropped and removed ones included.
    arrived: usize,
    pending: Candidates,
    /// Arrivals of candidates within the last interval.
    arrivals: VecDeque<Timestamp>,
    /// Newest lines of any kind: enough for a full context next to a full batch.
    recent: VecDeque<Arc<Line>>,
    last_aurora: Option<Arc<Line>>,
}

impl Batcher {
    /// Lines must come in order of arrival.
    pub fn push(&mut self, line: Arc<Line>, is_candidate: bool, limits: &Limits) {
        if is_candidate {
            let now = line.at;
            self.arrivals
                .retain(|at| now.duration_since(*at) < limits.interval);
            self.arrivals.push_back(now);
            self.arrived += 1;
            self.window.add(Arc::clone(&line), limits.max_candidates);
        }
        if line.author == Author::Aurora {
            self.last_aurora = Some(Arc::clone(&line));
        }
        self.recent.push_back(line);
        while self.recent.len() > limits.context_messages + limits.max_candidates {
            self.recent.pop_front();
        }
    }

    /// End the current window. Returns the batch to judge now, if any. With
    /// `busy` the window is only kept for the next one.
    pub fn close_window(
        &mut self,
        limits: &Limits,
        now: Timestamp,
        busy: bool,
    ) -> Result<Option<Batch>, Block> {
        let window = std::mem::take(&mut self.window);
        if is_too_fast(std::mem::take(&mut self.arrived), limits) {
            if !busy {
                self.pending = Candidates::default();
            }
            return Err(Block::FastChat);
        }
        self.pending.dropped += window.dropped;
        for line in window.lines {
            self.pending.add(line, limits.max_candidates);
        }
        if busy || self.pending.lines.is_empty() {
            return Ok(None);
        }

        let Candidates { lines, mut dropped } = std::mem::take(&mut self.pending);
        let mut candidates = Vec::from(lines);
        let kept = candidates.len();
        candidates.retain(|line| is_recent(line.at, now, limits.candidate_age));
        if candidates.is_empty() {
            return Err(Block::Stale);
        }
        dropped += kept - candidates.len();
        Ok(Some(Batch {
            context: self.context(&candidates, limits, now),
            candidates,
            dropped,
        }))
    }

    fn context(&self, candidates: &[Arc<Line>], limits: &Limits, now: Timestamp) -> Vec<Arc<Line>> {
        let mut context: Vec<Arc<Line>> = self
            .recent
            .iter()
            .rev()
            .filter(|line| !contains(candidates, line))
            .take(limits.context_messages)
            .cloned()
            .collect();
        // Not among the newest, so it is older than all of them.
        if let Some(aurora) = &self.last_aurora
            && !contains(&context, aurora)
        {
            context.push(Arc::clone(aurora));
        }
        context.retain(|line| is_recent(line.at, now, limits.context_age));
        context.reverse();
        context
    }

    /// Whether more candidates arrived in the interval before `now` than one
    /// window may have.
    pub fn is_fast(&self, limits: &Limits, now: Timestamp) -> bool {
        is_fast(self.arrivals.iter().copied(), limits, now)
    }

    /// Candidates that are still recent enough for the next batch.
    pub fn waiting(&self, limits: &Limits, now: Timestamp) -> usize {
        let lines = self.window.lines.iter().chain(&self.pending.lines);
        lines
            .filter(|line| is_recent(line.at, now, limits.candidate_age))
            .count()
    }

    /// Drop everything a mod removed. It still counts for how fast chat is.
    pub fn remove_hidden(&mut self, hidden: &Hidden) {
        for lines in [
            &mut self.window.lines,
            &mut self.pending.lines,
            &mut self.recent,
        ] {
            lines.retain(|line| !hidden.hides(line));
        }
        self.last_aurora.take_if(|line| hidden.hides(line));
    }

    /// Forget what has not been judged yet; it stays as context.
    pub fn discard_candidates(&mut self) {
        self.window = Candidates::default();
        self.arrived = 0;
        self.pending = Candidates::default();
    }
}

/// [`Batcher::is_fast`] for given arrivals of candidates.
pub fn is_fast(
    arrivals: impl IntoIterator<Item = Timestamp>,
    limits: &Limits,
    now: Timestamp,
) -> bool {
    let arrived = arrivals
        .into_iter()
        .filter(|at| now.duration_since(*at) < limits.interval)
        .count();
    is_too_fast(arrived, limits)
}

fn is_too_fast(arrived: usize, limits: &Limits) -> bool {
    limits.fast_chat_max > 0 && arrived > limits.fast_chat_max
}

fn contains(lines: &[Arc<Line>], line: &Arc<Line>) -> bool {
    lines.iter().any(|other| Arc::ptr_eq(other, line))
}
