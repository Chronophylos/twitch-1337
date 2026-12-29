//! Turns recorded chat into the batches Aurora would have judged.

use jiff::Timestamp;
use twitch_1337_core::ai::proactive::{Batch, Batcher, Block, Limits};

use crate::inputs::Entry;

/// One interval with candidates.
pub struct Interval {
    /// When it ended.
    pub at: Timestamp,
    pub outcome: Result<Batch, Block>,
}

/// Intervals end at full multiples of their length, so they do not depend on
/// where the range starts. Each request counts as answered at once.
pub fn reconstruct(entries: &[Entry], limits: &Limits) -> Vec<Interval> {
    let mut batcher = Batcher::default();
    let mut intervals = Vec::new();
    let mut close = |batcher: &mut Batcher, at| {
        if let Some(outcome) = batcher.close_window(limits, at, false).transpose() {
            intervals.push(Interval { at, outcome });
        }
    };
    let mut end = None;
    for entry in entries {
        let at = entry.line.at;
        // The intervals between two lines are empty and change nothing.
        if let Some(due) = end.filter(|due| *due <= at) {
            close(&mut batcher, due);
            end = None;
        }
        if end.is_none() {
            end = next_end(at, limits);
        }
        batcher.push(entry.line.clone(), entry.is_candidate, limits);
    }
    if let Some(due) = end {
        close(&mut batcher, due);
    }
    intervals
}

/// The first end after `at`. A line that arrives at an end is in the next one.
fn next_end(at: Timestamp, limits: &Limits) -> Option<Timestamp> {
    let step = limits.interval.as_secs();
    Timestamp::from_second((at.as_second().div_euclid(step) + 1) * step).ok()
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use jiff::SignedDuration;
    use twitch_1337_core::ai::memory::TranscriptWriter;
    use twitch_1337_core::ai::proactive::{Author, Engine, Line, Mode, Tick};

    use super::*;
    use crate::InputArgs;
    use crate::inputs::Inputs;

    /// Milliseconds since the start, login, text.
    fn script() -> Vec<(i64, &'static str, String)> {
        let mut script = vec![
            (400, "alice", "moin: alle".to_owned()),
            (900, "aurora_bot", "na du".to_owned()),
            (3_000, "supibot", "ich bin ein bot".to_owned()),
            (9_999, "bob", "kurz vor dem ende".to_owned()),
            (10_000, "bob", "genau am ende".to_owned()),
            (10_500, "carol", "@aurora_bot wieso".to_owned()),
            (11_000, "carol", "!ai hallo".to_owned()),
            (12_000, "carol", "@bob !1337".to_owned()),
            (1_200_000, "alice", "20 minuten später".to_owned()),
            // Over midnight, 11 hours after the start.
            (39_595_000, "bob", "gute nacht".to_owned()),
            (39_605_000, "alice", "neuer tag".to_owned()),
        ];
        // Exactly the maximum, one more, and an old line as context.
        for i in 0..5 {
            script.push((39_612_000 + i, "bob", format!("fünf {i}")));
        }
        for i in 0..6 {
            script.push((39_621_000 + i, "bob", format!("sechs {i}")));
        }
        script.push((39_632_000, "alice", "danach".to_owned()));
        script
    }

    fn key(line: &Arc<Line>) -> String {
        format!("{} {:?} {}", line.login, line.author, line.text)
    }

    type Judged = (Timestamp, Result<(Vec<String>, Vec<String>, usize), Block>);

    fn judged(at: Timestamp, batch: &Batch) -> Judged {
        let keys = |lines: &[Arc<Line>]| lines.iter().map(key).collect();
        (
            at,
            Ok((keys(&batch.candidates), keys(&batch.context), batch.dropped)),
        )
    }

    /// The live state machine ticks through the script, and replay reads what
    /// the live Transcript writer made of it.
    #[tokio::test]
    async fn live_and_replay_judge_the_same_batches() {
        // 2026-12-29 13:00 in Berlin.
        let start = Timestamp::from_second(1_798_545_600).unwrap();
        let dir = tempfile::tempdir().unwrap();
        crate::test_data::data_dir(dir.path(), "http://127.0.0.1:9");
        let memories = dir.path().join("memories");
        let writer = TranscriptWriter::open(&memories).await.unwrap();
        let limits = Limits {
            max_candidates: 4,
            context_messages: 3,
            decisions_per_hour: 1000,
            ..Limits::default()
        };
        let mut engine = Engine::new(limits.clone(), None, start - SignedDuration::from_secs(1));
        assert!(!engine.set_mode(Mode::Observe));

        let mut live: Vec<Judged> = Vec::new();
        let mut tick = start + limits.interval;
        let mut run_until = |engine: &mut Engine, at: Timestamp| {
            while tick <= at {
                match engine.tick(tick) {
                    Tick::Nothing => {}
                    Tick::Skipped(block) => live.push((tick, Err(block))),
                    Tick::Decide(batch) => {
                        live.push(judged(tick, &batch));
                        engine.decided(None, tick);
                    }
                }
                tick += limits.interval;
            }
        };
        // Which lines are candidates, judged by hand.
        let ordinary = |login: &str, text: &str| {
            !["aurora_bot", "supibot"].contains(&login)
                && !["@aurora_bot wieso", "!ai hallo", "@bob !1337"].contains(&text)
        };
        for (ms, login, text) in script() {
            let at = start + SignedDuration::from_millis(ms);
            run_until(&mut engine, at);
            let aurora = login == "aurora_bot";
            let id = (!aurora).then(|| login.len().to_string());
            writer
                .append_line(at, login, id.as_deref(), &text)
                .await
                .unwrap();
            let line = Line {
                at,
                message_id: None,
                author: if aurora {
                    Author::Aurora
                } else {
                    Author::Chatter { user_id: id }
                },
                login: login.to_owned(),
                display_name: login.to_owned(),
                text: text.clone(),
            };
            engine.push(Arc::new(line), ordinary(login, &text));
        }
        run_until(&mut engine, start + SignedDuration::from_hours(12));
        let date = "2026-12-29".parse().unwrap();
        writer.rotate_to(date).await.unwrap();

        let inputs = Inputs::load(&InputArgs {
            data_dir: dir.path().to_owned(),
            config: None,
        })
        .unwrap();
        let chat = inputs.chat([date]).unwrap();
        assert!(chat.notes.is_empty(), "{:?}", chat.notes);
        let replayed: Vec<Judged> = reconstruct(&chat.entries, &limits)
            .into_iter()
            .map(|interval| match interval.outcome {
                Ok(batch) => judged(interval.at, &batch),
                Err(block) => (interval.at, Err(block)),
            })
            .collect();
        assert_eq!(replayed, live);
        // The script really has both kinds, and batches that were cut.
        assert_eq!(live.len(), 8);
        assert_eq!(live.iter().filter(|(_, judged)| judged.is_err()).count(), 1);
        assert!(live.iter().flat_map(|(_, j)| j).any(|j| j.2 == 1));
    }
}
