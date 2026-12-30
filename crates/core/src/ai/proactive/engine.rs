//! The live state machine: chat, moderation and results go in, the next step
//! comes out. The caller does all I/O and runs at most one operation.
//!
//! An operation goes [`Engine::tick`] -> [`Engine::decided`] ->
//! [`Engine::reserve_message`] -> [`Engine::confirm_send`] ->
//! [`Engine::finish_send`]. [`Engine::end_operation`] ends it early.
//!
//! Methods that return `bool` say whether to stop the running operation. It
//! stays the current one until its result is reported, so nothing new starts
//! while it winds down, and what it was charged stays charged.

use std::sync::Arc;

use jiff::Timestamp;
use jiff::civil::Date;

use super::{
    Batch, Batcher, Block, Choice, DayCount, Hidden, Limits, Line, Mode, Moderation, Policy,
    Verdict, is_recent,
};

/// Result of one interval.
#[derive(Debug)]
pub enum Tick {
    Nothing,
    /// There were candidates, but they are not judged.
    Skipped(Block),
    /// Send this to the Decision model. The attempt is already counted.
    Decide(Batch),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Decided {
    /// The model did not say speak with enough confidence, or gave no usable
    /// answer.
    Silent,
    /// The model said speak, or the operation was stopped before.
    Suppressed(Block),
    /// Observe: a Turn would have started for this line.
    WouldSpeak(Arc<Line>),
    /// Run a Turn about this line. It is already counted.
    StartTurn(Arc<Line>),
}

#[derive(Debug)]
struct Operation {
    /// Every line the model was given.
    supplied: Vec<Arc<Line>>,
    selected: Option<Arc<Line>>,
    phase: Phase,
    stopped: Option<Block>,
}

#[derive(Clone, Copy, Debug)]
enum Phase {
    Working,
    /// The message is counted on this day, but not sent.
    Reserved(Date),
    /// On its way. Nothing can stop it.
    Sending(Date),
}

#[derive(Debug)]
pub struct Engine {
    limits: Limits,
    mode: Mode,
    suspended: bool,
    /// Explicit Aurora Turns running or waiting.
    explicit_turns: usize,
    batcher: Batcher,
    hidden: Hidden,
    real: Policy,
    /// Observe's participation limits. Decision requests are always real.
    simulated: Policy,
    operation: Option<Operation>,
}

impl Engine {
    /// `day` is the count saved before a restart.
    pub fn new(limits: Limits, day: Option<DayCount>, now: Timestamp) -> Self {
        Self {
            limits,
            mode: Mode::Disabled,
            suspended: false,
            explicit_turns: 0,
            batcher: Batcher::default(),
            hidden: Hidden::new(now),
            real: Policy::new(day),
            simulated: Policy::default(),
            operation: None,
        }
    }

    pub fn set_limits(&mut self, limits: Limits) {
        self.limits = limits;
    }

    #[must_use]
    pub fn set_mode(&mut self, mode: Mode) -> bool {
        if mode == self.mode {
            return false;
        }
        self.mode = mode;
        self.simulated = Policy::simulated_from(&self.real);
        self.batcher.discard_candidates();
        if !self.collects() {
            self.batcher = Batcher::default();
        }
        self.stop(Block::ModeChanged)
    }

    /// `!suspend ai`. Chat from a suspension is not looked at afterwards.
    #[must_use]
    pub fn set_suspended(&mut self, suspended: bool) -> bool {
        self.suspended = suspended;
        if !suspended {
            return false;
        }
        self.batcher = Batcher::default();
        self.stop(Block::Suspended)
    }

    /// An explicit Aurora Turn or Follow-up was accepted. Pair every call with
    /// [`Self::explicit_ended`].
    #[must_use]
    pub fn explicit_started(&mut self) -> bool {
        self.explicit_turns += 1;
        self.stop(Block::ExplicitTurn)
    }

    pub fn explicit_ended(&mut self) {
        self.explicit_turns = self.explicit_turns.saturating_sub(1);
    }

    /// Aurora's answer from an explicit Turn, once chat has it.
    pub fn explicit_sent(&mut self, line: Arc<Line>) {
        self.real.spoke(line.at);
        self.simulated.spoke(line.at);
        self.push(line, false);
    }

    /// Any other line, in order of arrival. A line that is reported only after its
    /// removal is not kept.
    /// See [`is_candidate`](super::eligibility::is_candidate).
    pub fn push(&mut self, line: Arc<Line>, is_candidate: bool) {
        if self.collects() && !self.hidden.hides(&line) {
            self.batcher.push(line, is_candidate, &self.limits);
        }
    }

    /// Report these in every mode, or a line removed while Disabled could be
    /// used later. `at` is Twitch's time of the event.
    ///
    /// A Turn also reads Recent Chat and can search, so any removal stops it, not
    /// only that of a line the Decision model was given.
    #[must_use]
    pub fn moderate(&mut self, event: Moderation, at: Timestamp, now: Timestamp) -> bool {
        // Lines can carry Twitch's time or ours.
        self.hidden.record(event, at.max(now));
        self.batcher.remove_hidden(&self.hidden);
        let affected = self.operation.as_ref().is_some_and(|op| {
            op.selected.is_some() || op.supplied.iter().any(|line| self.hidden.hides(line))
        });
        affected && self.stop(Block::Moderated)
    }

    /// Stop a Turn about a line that is too old to be answered now. Call it with
    /// every tick.
    #[must_use]
    pub fn stop_if_stale(&mut self, now: Timestamp) -> bool {
        let stale = self.operation.as_ref().is_some_and(|op| {
            op.selected
                .as_ref()
                .is_some_and(|line| !is_recent(line.at, now, self.limits.candidate_age))
        });
        stale && self.stop(Block::Stale)
    }

    /// Call this or [`Self::tick_limited`] once per [`Limits::interval`].
    pub fn tick(&mut self, now: Timestamp) -> Tick {
        let busy = self.operation.is_some() || self.explicit_turns > 0;
        let batch = match self.batcher.close_window(&self.limits, now, busy) {
            Ok(Some(batch)) => batch,
            Ok(None) => return Tick::Nothing,
            Err(block) => return Tick::Skipped(block),
        };
        // Without a Turn to start, a Decision would be paid for nothing.
        if self.mode == Mode::Active
            && let Err(block) = self.real.may_start_turn(&self.limits, now)
        {
            return Tick::Skipped(block);
        }
        if let Err(block) = self.real.start_decision(&self.limits, now) {
            return Tick::Skipped(block);
        }
        self.operation = Some(Operation {
            supplied: [batch.context.as_slice(), batch.candidates.as_slice()].concat(),
            selected: None,
            phase: Phase::Working,
            stopped: None,
        });
        Tick::Decide(batch)
    }

    /// Instead of [`Self::tick`] while the provider wants no requests. Chat waits
    /// for the next batch as it does during an operation.
    pub fn tick_limited(&mut self, now: Timestamp) -> Tick {
        match self.batcher.close_window(&self.limits, now, true) {
            Ok(_) => Tick::Nothing,
            Err(block) => Tick::Skipped(block),
        }
    }

    /// The Decision is over. `None` for a failed request or an unusable answer.
    pub fn decided(&mut self, verdict: Option<&Verdict>, now: Timestamp) -> Decided {
        let Some(mut operation) = self.operation.take() else {
            return Decided::Silent;
        };
        if let Some(block) = operation.stopped {
            return Decided::Suppressed(block);
        }
        let Some(line) = verdict
            .filter(|v| v.choice == Choice::Speak && v.reaches(self.limits.min_speak))
            .and_then(|v| v.selected.clone())
        else {
            return Decided::Silent;
        };
        if !is_recent(line.at, now, self.limits.candidate_age) {
            return Decided::Suppressed(Block::Stale);
        }
        if self.mode == Mode::Active {
            if let Err(block) = self.real.start_turn(&self.limits, now) {
                return Decided::Suppressed(block);
            }
            operation.selected = Some(Arc::clone(&line));
            self.operation = Some(operation);
            return Decided::StartTurn(line);
        }
        // The simulated message would go out now, so its last check is now too.
        if self.batcher.is_fast(&self.limits, now) {
            return Decided::Suppressed(Block::FastChat);
        }
        match self.simulated.simulate(&self.limits, now) {
            Ok(()) => Decided::WouldSpeak(line),
            Err(block) => Decided::Suppressed(block),
        }
    }

    /// The Turn wrote a message. Counts it and returns the count to save before
    /// sending, so a restart cannot repeat it. An error ends the operation.
    pub fn reserve_message(&mut self, now: Timestamp) -> Result<DayCount, Block> {
        if let Err(block) = self.may_send(now) {
            self.end_operation();
            return Err(block);
        }
        let day = self.real.count_message(now);
        self.set_phase(Phase::Reserved(day.date));
        Ok(day)
    }

    /// Last check, after the count is saved and all waiting events are in.
    /// `Ok` means send now, but save the count first if midnight has changed it.
    /// An error ends the operation; save [`Self::day_count`] again.
    pub fn confirm_send(&mut self, now: Timestamp) -> Result<DayCount, Block> {
        // Its own reservation must not count against it.
        self.release_message();
        if let Err(block) = self.may_send(now) {
            self.end_operation();
            return Err(block);
        }
        let day = self.real.count_message(now);
        self.set_phase(Phase::Sending(day.date));
        Ok(day)
    }

    /// Twitch clearly refused the message, so it does not count. The cooldown
    /// starts anyway: an account in a timeout would otherwise pay for a Turn with
    /// every batch. Save [`Self::day_count`].
    pub fn refused(&mut self, now: Timestamp) {
        self.end_operation();
        self.real.spoke(now);
    }

    /// The message chat has now, or `None` when it was not sent. A send that timed
    /// out may have arrived, so pass the message then too. Save
    /// [`Self::day_count`] if it differs from the saved one.
    pub fn finish_send(&mut self, sent: Option<Arc<Line>>) {
        if let Some(line) = sent {
            self.operation = None;
            self.real.spoke(line.at);
            self.push(line, false);
        } else {
            self.end_operation();
        }
    }

    /// The operation ended without a message: a silent, failed or stopped Turn,
    /// or a count that could not be saved. Returns why it was stopped, if it was.
    pub fn end_operation(&mut self) -> Option<Block> {
        self.release_message();
        self.operation.take()?.stopped
    }

    pub fn day_count(&self, now: Timestamp) -> DayCount {
        self.real.day(now)
    }

    pub fn limits(&self) -> &Limits {
        &self.limits
    }

    pub fn real(&self) -> &Policy {
        &self.real
    }

    pub fn simulated(&self) -> &Policy {
        &self.simulated
    }

    pub fn hidden(&self) -> &Hidden {
        &self.hidden
    }

    /// Candidates that are still recent enough for the next batch.
    pub fn waiting(&self, now: Timestamp) -> usize {
        self.batcher.waiting(&self.limits, now)
    }

    pub fn is_paused(&self) -> bool {
        self.explicit_turns > 0
    }

    fn collects(&self) -> bool {
        self.mode != Mode::Disabled && !self.suspended
    }

    fn stop(&mut self, block: Block) -> bool {
        match &mut self.operation {
            Some(op) if op.stopped.is_none() && !matches!(op.phase, Phase::Sending(_)) => {
                op.stopped = Some(block);
                true
            }
            _ => false,
        }
    }

    fn may_send(&self, now: Timestamp) -> Result<(), Block> {
        // No Turn is running, so there is nothing to send.
        let Some(operation) = &self.operation else {
            return Err(Block::Stale);
        };
        if let Some(block) = operation.stopped {
            return Err(block);
        }
        if !operation
            .selected
            .as_ref()
            .is_some_and(|line| is_recent(line.at, now, self.limits.candidate_age))
        {
            return Err(Block::Stale);
        }
        if self.batcher.is_fast(&self.limits, now) {
            return Err(Block::FastChat);
        }
        self.real.may_send(&self.limits, now)
    }

    fn set_phase(&mut self, phase: Phase) {
        if let Some(operation) = &mut self.operation {
            operation.phase = phase;
        }
    }

    fn release_message(&mut self) {
        if let Some(operation) = &mut self.operation
            && let Phase::Reserved(date) | Phase::Sending(date) = operation.phase
        {
            self.real.uncount_message(date);
            operation.phase = Phase::Working;
        }
    }
}

#[cfg(test)]
mod tests {
    use jiff::ToSpan as _;

    use super::super::test_lines::{START, line};
    use super::*;

    fn at(secs: i64) -> Timestamp {
        START + secs.seconds()
    }

    fn engine_with(mode: Mode, limits: Limits) -> Engine {
        let mut engine = Engine::new(limits, None, START);
        assert!(!engine.set_mode(mode));
        engine
    }

    fn engine(mode: Mode) -> Engine {
        engine_with(mode, Limits::default())
    }

    /// Active, with three messages sent today.
    fn engine_after_three_messages() -> Engine {
        let day = DayCount {
            date: Date::constant(2026, 12, 29),
            sent: 3,
        };
        let mut engine = Engine::new(Limits::default(), Some(day), START);
        assert!(!engine.set_mode(Mode::Active));
        engine
    }

    fn lower_daily_limit(engine: &mut Engine) {
        engine.set_limits(Limits {
            daily_messages: 3,
            ..Limits::default()
        });
    }

    /// `n` candidates in the second `secs`.
    fn chat(engine: &mut Engine, secs: i64, n: usize) {
        for i in 0..n {
            engine.push(Arc::new(line(secs, "alice", &format!("{secs}-{i}"))), true);
        }
    }

    fn texts(lines: &[Arc<Line>]) -> Vec<&str> {
        lines.iter().map(|line| line.text.as_str()).collect()
    }

    #[track_caller]
    fn batch(engine: &mut Engine, secs: i64) -> Batch {
        match engine.tick(at(secs)) {
            Tick::Decide(batch) => batch,
            other => panic!("no batch at {secs}: {other:?}"),
        }
    }

    #[track_caller]
    fn skipped(engine: &mut Engine, secs: i64) -> Block {
        match engine.tick(at(secs)) {
            Tick::Skipped(block) => block,
            other => panic!("not skipped at {secs}: {other:?}"),
        }
    }

    fn speak(batch: &Batch) -> Verdict {
        Verdict {
            choice: Choice::Speak,
            probability: 0.9,
            selected: batch.candidates.last().cloned(),
        }
    }

    /// One line, judged at `secs` and approved one second later.
    #[track_caller]
    fn approve(engine: &mut Engine, secs: i64) -> Decided {
        chat(engine, secs - 1, 1);
        let batch = batch(engine, secs);
        engine.decided(Some(&speak(&batch)), at(secs + 1))
    }

    #[track_caller]
    fn start_turn(engine: &mut Engine, secs: i64) {
        let decided = approve(engine, secs);
        assert!(matches!(decided, Decided::StartTurn(_)), "{decided:?}");
    }

    fn aurora(secs: i64) -> Arc<Line> {
        Arc::new(Line {
            author: super::super::Author::Aurora,
            ..line(secs, "aurora", "hm")
        })
    }

    #[test]
    fn a_window_above_the_maximum_is_dropped_whole() {
        // (fast_chat_max, max_candidates, arrivals, judged candidates)
        for (max, kept, arrivals, expected) in [
            (5, 20, 5, Some(5)),
            (5, 20, 6, None),
            (0, 20, 300, Some(20)),
            // Counted before the batch is cut to its newest lines.
            (5, 2, 5, Some(2)),
            (5, 2, 6, None),
        ] {
            let limits = Limits {
                fast_chat_max: max,
                max_candidates: kept,
                ..Limits::default()
            };
            let mut engine = engine_with(Mode::Observe, limits);
            chat(&mut engine, 1, arrivals);
            let case = format!("{arrivals} of {max}, {kept} kept");
            match (engine.tick(at(10)), expected) {
                (Tick::Decide(batch), Some(n)) => {
                    assert_eq!(batch.candidates.len(), n, "{case}");
                    assert_eq!(batch.dropped, arrivals - n, "{case}");
                    let newest = format!("1-{}", arrivals - 1);
                    assert_eq!(batch.candidates.last().unwrap().text, newest);
                }
                (Tick::Skipped(Block::FastChat), None) => {}
                (other, _) => panic!("{case}: {other:?}"),
            }
            // Dropped lines do not come back.
            engine.decided(None, at(11));
            assert!(matches!(engine.tick(at(20)), Tick::Nothing), "{case}");
        }
    }

    /// While a request runs, slow windows add up to the next batch and fast
    /// ones are left out.
    #[test]
    fn chat_during_an_operation_becomes_one_bounded_batch() {
        let limits = Limits {
            max_candidates: 6,
            ..Limits::default()
        };
        let mut engine = engine_with(Mode::Observe, limits);
        chat(&mut engine, 1, 1);
        batch(&mut engine, 10);
        chat(&mut engine, 11, 4);
        assert!(matches!(engine.tick(at(20)), Tick::Nothing));
        chat(&mut engine, 21, 6);
        assert_eq!(skipped(&mut engine, 30), Block::FastChat);
        chat(&mut engine, 31, 4);
        assert!(matches!(engine.tick(at(40)), Tick::Nothing));
        engine.decided(None, at(41));

        let next = batch(&mut engine, 50);
        assert_eq!(
            texts(&next.candidates),
            ["11-2", "11-3", "31-0", "31-1", "31-2", "31-3"]
        );
        assert_eq!(next.dropped, 2);

        // Fast chat also drops what waited from before.
        chat(&mut engine, 51, 1);
        assert!(matches!(engine.tick(at(60)), Tick::Nothing));
        engine.decided(None, at(61));
        chat(&mut engine, 62, 6);
        assert_eq!(skipped(&mut engine, 70), Block::FastChat);
        chat(&mut engine, 71, 1);
        assert_eq!(texts(&batch(&mut engine, 80).candidates), ["71-0"]);
    }

    #[test]
    fn candidates_expire_after_their_age() {
        for (secs, expected) in [(61, true), (62, false)] {
            let mut engine = engine(Mode::Observe);
            chat(&mut engine, 1, 1);
            let tick = engine.tick(at(secs));
            assert_eq!(matches!(tick, Tick::Decide(_)), expected, "{tick:?}");
            assert_eq!(matches!(tick, Tick::Skipped(Block::Stale)), !expected);
        }
        // Only the old ones of a batch are left out.
        let mut mixed = engine(Mode::Observe);
        chat(&mut mixed, 1, 1);
        batch(&mut mixed, 10);
        chat(&mut mixed, 11, 2);
        assert!(matches!(mixed.tick(at(20)), Tick::Nothing));
        mixed.decided(None, at(21));
        chat(&mut mixed, 65, 1);
        let fresh = batch(&mut mixed, 72);
        assert_eq!(texts(&fresh.candidates), ["65-0"]);
        assert_eq!(fresh.dropped, 2);

        // The answer can also come too late.
        let mut engine = engine(Mode::Active);
        chat(&mut engine, 1, 1);
        let batch = batch(&mut engine, 10);
        assert_eq!(
            engine.decided(Some(&speak(&batch)), at(62)),
            Decided::Suppressed(Block::Stale)
        );
    }

    #[test]
    fn context_is_recent_without_candidates_and_has_auroras_last_line_once() {
        let limits = Limits {
            context_messages: 2,
            ..Limits::default()
        };
        // (Aurora's line, chat lines, context at 1,000 s)
        for (aurora_at, others, expected) in [
            (500, vec![600, 700, 800], vec!["hm", "700", "800"]),
            (750, vec![600, 700, 800], vec!["hm", "800"]),
            // 900 s is the oldest that still counts.
            (99, vec![100, 800], vec!["100", "800"]),
            (100, vec![99, 100], vec!["100", "hm"]),
        ] {
            let mut engine = engine_with(Mode::Observe, limits.clone());
            let mut lines: Vec<Line> = others
                .iter()
                .map(|secs| line(*secs, "bot", &secs.to_string()))
                .collect();
            lines.push((*aurora(aurora_at)).clone());
            lines.sort_by_key(|line| line.at);
            for line in lines {
                engine.push(Arc::new(line), false);
            }
            chat(&mut engine, 995, 2);
            let batch = batch(&mut engine, 1000);
            assert_eq!(texts(&batch.context), expected);
            assert_eq!(texts(&batch.candidates), ["995-0", "995-1"]);
        }
    }

    #[test]
    fn only_a_confident_speak_starts_a_turn() {
        for (choice, probability, expected) in [
            (Choice::Speak, 0.80, true),
            (Choice::Speak, 0.796, false),
            (Choice::Ignore, 0.99, false),
            (Choice::Uncertain, 0.99, false),
        ] {
            let mut engine = engine(Mode::Active);
            chat(&mut engine, 1, 1);
            let verdict = Verdict {
                choice,
                probability,
                ..speak(&batch(&mut engine, 10))
            };
            let decided = engine.decided(Some(&verdict), at(11));
            let started = matches!(decided, Decided::StartTurn(_));
            assert_eq!(started, expected, "{choice:?} {probability}: {decided:?}");
        }
    }

    /// Requests and Turns count from their start, whatever becomes of them.
    #[test]
    fn attempts_are_never_refunded() {
        let limits = Limits {
            decisions_per_hour: 3,
            turns_per_hour: 2,
            ..Limits::default()
        };
        let mut engine = engine_with(Mode::Active, limits.clone());
        // A failed request.
        chat(&mut engine, 1, 1);
        batch(&mut engine, 10);
        assert_eq!(engine.decided(None, at(11)), Decided::Silent);
        // A silent Turn, then a stopped one.
        start_turn(&mut engine, 20);
        engine.end_operation();
        start_turn(&mut engine, 30);
        assert!(engine.explicit_started());
        engine.end_operation();
        engine.explicit_ended();

        let left = engine.real().remaining(&limits, at(40));
        assert_eq!((left.decisions, left.turns), (0, 0));
        assert_eq!(left.messages, Some(10));
        // Skipping costs nothing, and an empty interval is not even a skip.
        chat(&mut engine, 41, 1);
        assert_eq!(skipped(&mut engine, 50), Block::TurnBudget);
        assert!(matches!(engine.tick(at(60)), Tick::Nothing));
    }

    #[test]
    fn active_does_not_ask_during_a_cooldown_but_observe_does() {
        for (mode, asks) in [(Mode::Active, false), (Mode::Observe, true)] {
            let mut engine = engine(mode);
            engine.explicit_sent(aurora(1));
            chat(&mut engine, 5, 1);
            let tick = engine.tick(at(10));
            assert_eq!(matches!(tick, Tick::Decide(_)), asks, "{mode:?} {tick:?}");
            assert_eq!(matches!(tick, Tick::Skipped(Block::Cooldown)), !asks);
        }
    }

    #[test]
    fn a_sent_message_counts_once_and_starts_the_cooldown() {
        let mut engine = engine(Mode::Active);
        start_turn(&mut engine, 10);
        assert_eq!(engine.reserve_message(at(20)).unwrap().sent, 1);
        engine.confirm_send(at(21)).unwrap();
        // Too late to stop it.
        assert!(!engine.explicit_started());
        engine.explicit_ended();
        engine.finish_send(Some(aurora(22)));
        assert_eq!(engine.day_count(at(23)).sent, 1);
        chat(&mut engine, 25, 1);
        assert_eq!(skipped(&mut engine, 30), Block::Cooldown);

        // A refused send costs neither.
        start_turn(&mut engine, 330);
        engine.reserve_message(at(332)).unwrap();
        engine.confirm_send(at(333)).unwrap();
        engine.finish_send(None);
        assert_eq!(engine.day_count(at(334)).sent, 1);
        start_turn(&mut engine, 340);
    }

    /// The last allowed message of a day must not be stopped by its own count.
    #[test]
    fn the_daily_limit_allows_exactly_its_number() {
        let limits = Limits {
            daily_messages: 1,
            cooldown: jiff::SignedDuration::ZERO,
            ..Limits::default()
        };
        let mut engine = engine_with(Mode::Active, limits);
        start_turn(&mut engine, 10);
        engine.reserve_message(at(20)).unwrap();
        engine.confirm_send(at(21)).unwrap();
        engine.finish_send(Some(aurora(22)));
        chat(&mut engine, 25, 1);
        assert_eq!(skipped(&mut engine, 30), Block::DailyLimit);
    }

    /// Everything that can happen while the Turn runs or its count is saved
    /// keeps the message from chat and gives its place in the day back.
    #[test]
    fn a_draft_is_checked_again_before_it_is_sent() {
        type Event = fn(&mut Engine);
        let cases: [(&str, Event, i64, Block); 8] = [
            (
                "cooldown",
                |e| e.explicit_sent(aurora(19)),
                20,
                Block::Cooldown,
            ),
            ("daily", lower_daily_limit, 20, Block::DailyLimit),
            ("old", |_| {}, 70, Block::Stale),
            ("fast", |e| chat(e, 19, 6), 20, Block::FastChat),
            (
                "explicit",
                |e| assert!(e.explicit_started()),
                20,
                Block::ExplicitTurn,
            ),
            (
                "mode",
                |e| assert!(e.set_mode(Mode::Observe)),
                20,
                Block::ModeChanged,
            ),
            (
                "suspended",
                |e| assert!(e.set_suspended(true)),
                20,
                Block::Suspended,
            ),
            (
                "cleared",
                |e| assert!(e.moderate(Moderation::ChatCleared, at(19), at(19))),
                20,
                Block::Moderated,
            ),
        ];
        for (name, event, secs, block) in cases {
            for reserved in [false, true] {
                let mut engine = engine_after_three_messages();
                start_turn(&mut engine, 10);
                if reserved {
                    engine.reserve_message(at(12)).unwrap();
                }
                event(&mut engine);
                let result = if reserved {
                    engine.confirm_send(at(secs)).map(drop)
                } else {
                    engine.reserve_message(at(secs)).map(drop)
                };
                assert_eq!(result, Err(block), "{name}, reserved: {reserved}");
                assert_eq!(engine.day_count(at(secs)).sent, 3, "{name}");
            }
        }
    }

    /// A stopped operation still blocks the next one until it has ended.
    #[test]
    fn an_explicit_turn_stops_and_pauses() {
        let mut engine = engine(Mode::Observe);
        chat(&mut engine, 1, 1);
        let first = batch(&mut engine, 10);
        assert!(engine.explicit_started());
        assert!(!engine.explicit_started(), "already stopped");
        engine.explicit_ended();
        assert_eq!(
            engine.decided(Some(&speak(&first)), at(12)),
            Decided::Suppressed(Block::ExplicitTurn)
        );
        chat(&mut engine, 15, 1);
        assert!(matches!(engine.tick(at(20)), Tick::Nothing));
        engine.explicit_ended();
        assert_eq!(texts(&batch(&mut engine, 30).candidates), ["15-0"]);
    }

    #[test]
    fn a_mode_change_or_suspension_drops_waiting_chat() {
        let mut engine = engine(Mode::Observe);
        chat(&mut engine, 1, 1);
        assert!(!engine.set_mode(Mode::Active));
        assert!(matches!(engine.tick(at(10)), Tick::Nothing));

        chat(&mut engine, 11, 1);
        assert!(!engine.set_suspended(true));
        chat(&mut engine, 12, 1);
        assert!(!engine.set_suspended(false));
        assert!(matches!(engine.tick(at(20)), Tick::Nothing));
        chat(&mut engine, 21, 1);
        let next = batch(&mut engine, 30);
        assert_eq!(texts(&next.candidates), ["21-0"]);
        assert!(next.context.is_empty(), "chat from before the suspension");
    }

    /// Observe's limits are its own: they neither come from Active nor go back.
    #[test]
    fn simulated_counters_never_reach_the_real_policy() {
        let limits = Limits {
            daily_messages: 2,
            ..Limits::default()
        };
        let mut engine = engine_with(Mode::Observe, limits.clone());
        assert!(matches!(approve(&mut engine, 10), Decided::WouldSpeak(_)));
        // Suppressed approvals do not restart the cooldown.
        for secs in [20, 200] {
            assert_eq!(
                approve(&mut engine, secs),
                Decided::Suppressed(Block::Cooldown)
            );
        }
        assert!(matches!(approve(&mut engine, 311), Decided::WouldSpeak(_)));
        assert_eq!(
            approve(&mut engine, 700),
            Decided::Suppressed(Block::DailyLimit)
        );

        let simulated = engine.simulated().remaining(&limits, at(701));
        assert_eq!((simulated.turns, simulated.messages), (13, Some(0)));
        let real = engine.real().remaining(&limits, at(701));
        assert_eq!((real.turns, real.messages), (15, Some(2)));
        assert_eq!(real.decisions, 55, "Decisions are real in Observe");

        assert!(!engine.set_mode(Mode::Active));
        start_turn(&mut engine, 710);
        assert!(engine.set_mode(Mode::Observe));
        engine.end_operation();
        let fresh = engine.simulated().remaining(&limits, at(712));
        assert_eq!((fresh.turns, fresh.messages), (15, Some(2)));
        assert_eq!(engine.real().remaining(&limits, at(712)).turns, 14);
    }

    /// Any line the model was given counts, also one that is only context.
    #[test]
    fn moderation_removes_lines_and_stops_work_that_used_them() {
        let removed = |login: &str| Moderation::UserRemoved {
            user_id: format!("{login}-id"),
            login: login.into(),
        };
        for (event, stops, left) in [
            (removed("bob"), true, &["hm", "alice"][..]),
            (removed("alice"), true, &["hm", "bob"]),
            (removed("aurora"), true, &["bob", "alice"]),
            (removed("carol"), false, &["hm", "bob", "alice"]),
            (Moderation::ChatCleared, true, &[]),
            (Moderation::Missed, true, &[]),
        ] {
            let mut engine = engine(Mode::Observe);
            engine.push(aurora(1), false);
            engine.push(Arc::new(line(1, "bob", "bob")), false);
            engine.push(Arc::new(line(2, "alice", "alice")), true);
            let supplied = batch(&mut engine, 10);
            assert_eq!(texts(&supplied.context), ["hm", "bob"]);
            assert_eq!(engine.moderate(event.clone(), at(11), at(11)), stops);
            let decided = engine.decided(Some(&speak(&supplied)), at(12));
            if stops {
                assert_eq!(decided, Decided::Suppressed(Block::Moderated), "{event:?}");
            }
            assert_eq!(
                engine.real().remaining(engine.limits(), at(12)).decisions,
                59
            );

            chat(&mut engine, 13, 1);
            assert_eq!(texts(&batch(&mut engine, 20).context), left, "{event:?}");
        }
    }

    /// Deleting spam must not turn a fast window into a slow one.
    #[test]
    fn a_deleted_candidate_is_gone_but_still_counts_as_an_arrival() {
        for (arrivals, judged) in [(5, true), (6, false)] {
            let mut engine = engine(Mode::Observe);
            chat(&mut engine, 1, arrivals - 1);
            let spam = line(2, "bob", "spam");
            engine.push(Arc::new(spam.clone()), true);
            let event = Moderation::Deleted {
                message_id: spam.message_id.unwrap(),
                login: spam.login,
                text: spam.text,
            };
            assert!(!engine.moderate(event, at(3), at(3)));
            match engine.tick(at(10)) {
                Tick::Decide(batch) if judged => {
                    assert_eq!(batch.candidates.len(), arrivals - 1);
                    assert_eq!(batch.dropped, 0);
                }
                Tick::Skipped(Block::FastChat) if !judged => {}
                other => panic!("{arrivals}: {other:?}"),
            }
        }
    }

    /// A line removed while the feature was off stays hidden.
    #[test]
    fn moderation_is_remembered_while_disabled() {
        // Twitch's clock and ours differ; the later one counts.
        for (twitch, ours) in [(5, 5), (2, 5), (5, 2)] {
            let mut engine = engine(Mode::Disabled);
            assert!(!engine.moderate(Moderation::ChatCleared, at(twitch), at(ours)));
            assert!(!engine.set_mode(Mode::Active));
            assert!(engine.hidden().hides(&line(4, "alice", "weg")));
            assert!(!engine.hidden().hides(&line(6, "alice", "da")));
        }
    }

    /// Limits can be used up or lowered while the model is asked.
    #[test]
    fn a_turn_is_checked_again_before_it_starts() {
        type Event = fn(&mut Engine);
        let cases: [(Event, Block); 3] = [
            (|e| e.explicit_sent(aurora(11)), Block::Cooldown),
            (lower_daily_limit, Block::DailyLimit),
            (
                |e| {
                    e.set_limits(Limits {
                        turns_per_hour: 0,
                        ..Limits::default()
                    });
                },
                Block::TurnBudget,
            ),
        ];
        for (event, block) in cases {
            let mut engine = engine_after_three_messages();
            chat(&mut engine, 1, 1);
            let batch = batch(&mut engine, 10);
            event(&mut engine);
            let decided = engine.decided(Some(&speak(&batch)), at(12));
            assert_eq!(decided, Decided::Suppressed(block));
        }
    }

    /// Observe checks what Active would check before it sends.
    #[test]
    fn observe_stays_silent_in_fast_chat_and_after_an_explicit_answer() {
        let mut fast = engine(Mode::Observe);
        chat(&mut fast, 1, 1);
        let supplied = batch(&mut fast, 10);
        chat(&mut fast, 11, 6);
        assert_eq!(
            fast.decided(Some(&speak(&supplied)), at(12)),
            Decided::Suppressed(Block::FastChat)
        );

        // Also when the answer came before the switch to Observe.
        for before in [Mode::Observe, Mode::Active, Mode::Disabled] {
            let mut engine = engine(before);
            engine.explicit_sent(aurora(1));
            assert!(!engine.set_mode(Mode::Observe));
            assert_eq!(
                approve(&mut engine, 10),
                Decided::Suppressed(Block::Cooldown),
                "{before:?}"
            );
        }
    }

    /// Her own message can be reported after a mod has removed it.
    #[test]
    fn a_line_reported_after_its_removal_is_not_used() {
        let limits = Limits {
            cooldown: jiff::SignedDuration::ZERO,
            ..Limits::default()
        };
        let mut explicit = engine_with(Mode::Active, limits.clone());
        assert!(!explicit.moderate(Moderation::ChatCleared, at(23), at(23)));
        explicit.explicit_sent(aurora(22));

        let mut proactive = engine_with(Mode::Active, limits);
        start_turn(&mut proactive, 10);
        proactive.reserve_message(at(20)).unwrap();
        proactive.confirm_send(at(21)).unwrap();
        assert!(!proactive.moderate(Moderation::ChatCleared, at(23), at(23)));
        proactive.finish_send(Some(aurora(22)));

        for mut engine in [explicit, proactive] {
            chat(&mut engine, 25, 1);
            assert!(batch(&mut engine, 30).context.is_empty());
        }
    }

    /// The count of the new day has to be saved before the send.
    #[test]
    fn a_message_confirmed_after_midnight_counts_on_the_new_day() {
        let midnight = 11 * 3600; // START is 13:00 in Berlin.
        let mut engine = engine(Mode::Active);
        start_turn(&mut engine, midnight - 10);
        let reserved = engine.reserve_message(at(midnight - 1)).unwrap();
        let confirmed = engine.confirm_send(at(midnight + 1)).unwrap();
        assert_eq!(confirmed.date, reserved.date.tomorrow().unwrap());
        assert_eq!(confirmed.sent, 1);
        assert_eq!(engine.day_count(at(midnight + 1)), confirmed);
    }
}
