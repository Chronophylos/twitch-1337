//! What stored answers and verdicts say about a model. Needs only the run file.

use eyre::Result;

use crate::run_file::{BatchRef, Judgment, Rating, RunFile, Speak};

/// Fewer verdicts than this prove nothing.
pub const ENOUGH: usize = 30;

/// Batches are drawn for review from two groups, because models ignore most of
/// chat. To estimate anything about all batches, a verdict counts for as many
/// as its group has per verdict.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Stratum {
    /// At least one model said speak, however sure it was.
    Picked,
    Ignored,
}

impl Stratum {
    /// `None` if no model has answered.
    pub fn of(file: &RunFile, batch: &BatchRef) -> Result<Option<Self>> {
        let profiles = &file.last_run()?.profiles;
        let mut stratum = None;
        for (profile, request) in profiles.iter().zip(&batch.requests) {
            match file.decision(&profile.name, request) {
                Some(decision) if decision.speak().is_some() => return Ok(Some(Self::Picked)),
                Some(decision) if decision.is_answer() => stratum = Some(Self::Ignored),
                _ => {}
            }
        }
        Ok(stratum)
    }
}

/// Batches and verdicts of one group. Skipped ones are not verdicts.
#[derive(Clone, Copy, Debug, Default)]
pub struct Group {
    pub batches: usize,
    pub verdicts: usize,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Sample {
    pub picked: Group,
    pub ignored: Group,
    pub skipped: usize,
}

impl Sample {
    pub fn of(file: &RunFile) -> Result<Self> {
        let mut sample = Self::default();
        for batch in file.batches()? {
            let Some(stratum) = Stratum::of(file, batch)? else {
                continue;
            };
            let group = match stratum {
                Stratum::Picked => &mut sample.picked,
                Stratum::Ignored => &mut sample.ignored,
            };
            group.batches += 1;
            match file.judgment(&batch.sha256).map(|j| j.rating) {
                Some(Rating::Skip) => sample.skipped += 1,
                Some(_) => group.verdicts += 1,
                None => {}
            }
        }
        Ok(sample)
    }

    /// Batches one verdict of the group stands for.
    fn weight(&self, stratum: Stratum) -> f64 {
        let group = match stratum {
            Stratum::Picked => self.picked,
            Stratum::Ignored => self.ignored,
        };
        group.batches as f64 / group.verdicts.max(1) as f64
    }

    /// Without verdicts from both groups, nobody knows what was missed.
    fn covers_both(&self) -> bool {
        [self.picked, self.ignored]
            .iter()
            .all(|group| group.batches == 0 || group.verdicts > 0)
    }
}

/// One batch that a profile answered.
pub struct Case<'a> {
    pub stratum: Stratum,
    pub speak: Option<Speak>,
    /// Without skipped ones.
    pub judgment: Option<&'a Judgment>,
}

impl Case<'_> {
    pub fn speaks(&self, min_speak: u8) -> Option<Speak> {
        self.speak.filter(|speak| speak.reaches(min_speak))
    }

    /// `None` without a verdict.
    fn is_positive(&self) -> Option<bool> {
        self.judgment.map(|judgment| judgment.rating != Rating::Bad)
    }
}

/// How one profile does at one threshold.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Score {
    /// Reviewed or not.
    pub speaks: usize,
    pub right: usize,
    pub wrong: usize,
    /// Positive verdicts where it stayed silent.
    pub missed: usize,
    /// Estimated for all batches. `None` if nobody can know.
    pub recall: Option<f64>,
    /// Right ones where the reviewer marked a message, and those where it is
    /// the model's.
    pub marked: usize,
    pub selected_right: usize,
}

impl Score {
    pub fn of(cases: &[Case<'_>], sample: &Sample, min_speak: u8) -> Self {
        let mut score = Self::default();
        let (mut found, mut lost) = (0.0, 0.0);
        for case in cases {
            let speak = case.speaks(min_speak);
            score.speaks += usize::from(speak.is_some());
            let weight = sample.weight(case.stratum);
            match (speak, case.is_positive()) {
                (Some(speak), Some(true)) => {
                    score.right += 1;
                    found += weight;
                    let suitable = case.judgment.map_or(&[][..], |j| &j.suitable);
                    if !suitable.is_empty() {
                        score.marked += 1;
                        let hit = speak.selected.is_some_and(|line| suitable.contains(&line));
                        score.selected_right += usize::from(hit);
                    }
                }
                (Some(_), Some(false)) => score.wrong += 1,
                (None, Some(true)) => {
                    score.missed += 1;
                    lost += weight;
                }
                (None, Some(false)) | (_, None) => {}
            }
        }
        score.recall = (sample.covers_both() && found + lost > 0.0).then(|| found / (found + lost));
        score
    }

    /// Reviewed speaks.
    pub fn reviewed(&self) -> usize {
        self.right + self.wrong
    }

    fn reaches(&self, target: u8) -> bool {
        self.reviewed() > 0 && self.right * 100 >= usize::from(target) * self.reviewed()
    }

    pub fn precision(&self) -> f64 {
        self.right as f64 / self.reviewed().max(1) as f64
    }
}

#[derive(Debug, PartialEq)]
pub enum Advice {
    Threshold(u8, Score),
    /// The threshold with the most verdicts has too few.
    TooFewVerdicts(usize),
    /// Every threshold with enough verdicts misses the target. The best one.
    TooImprecise(u8, Score),
}

/// The threshold with the highest recall among those that meet `target` with
/// enough verdicts.
pub fn advise(sweep: &[(u8, Score)], target: u8) -> Advice {
    let enough: Vec<_> = sweep
        .iter()
        .filter(|(_, score)| score.reviewed() >= ENOUGH)
        .collect();
    // Recall can be unknown, but a lower threshold never finds less.
    let fits = enough.iter().filter(|(_, score)| score.reaches(target));
    let best_recall = fits.max_by(|(a_at, a), (b_at, b)| {
        a.recall
            .unwrap_or_default()
            .total_cmp(&b.recall.unwrap_or_default())
            .then(a.right.cmp(&b.right))
            .then(a.precision().total_cmp(&b.precision()))
            .then(b_at.cmp(a_at))
    });
    if let Some((at, score)) = best_recall {
        return Advice::Threshold(*at, *score);
    }
    let most_precise = enough.iter().max_by(|(a_at, a), (b_at, b)| {
        let precision = a.precision().total_cmp(&b.precision());
        precision.then(b_at.cmp(a_at))
    });
    match most_precise {
        Some((at, score)) => Advice::TooImprecise(*at, *score),
        None => {
            let most = sweep.iter().map(|(_, score)| score.reviewed()).max();
            Advice::TooFewVerdicts(most.unwrap_or_default())
        }
    }
}

/// Reviewed speaks by the model's probability, in steps of ten percent.
pub fn calibration(cases: &[Case<'_>]) -> Vec<Bin> {
    let mut bins: Vec<Bin> = (0..10).map(|tenth| Bin::new(tenth * 10)).collect();
    for case in cases {
        let (Some(speak), Some(is_positive)) = (case.speak, case.is_positive()) else {
            continue;
        };
        // From the top, so 100% falls into the last one. As exact as the
        // threshold itself.
        let bin = bins.iter_mut().rev().find(|bin| speak.reaches(bin.from));
        if let Some(bin) = bin {
            bin.verdicts += 1;
            bin.right += usize::from(is_positive);
            bin.probabilities += speak.probability;
        }
    }
    bins.retain(|bin| bin.verdicts > 0);
    bins
}

#[derive(Debug, PartialEq)]
pub struct Bin {
    /// Percent.
    pub from: u8,
    pub verdicts: usize,
    pub right: usize,
    probabilities: f64,
}

impl Bin {
    fn new(from: u8) -> Self {
        Self {
            from,
            verdicts: 0,
            right: 0,
            probabilities: 0.0,
        }
    }

    /// Percent.
    pub fn claimed(&self) -> f64 {
        100.0 * self.probabilities / self.verdicts as f64
    }
}

/// Mean and 95th percentile (nearest rank).
pub fn latency(mut ms: Vec<u64>) -> Option<(u64, u64)> {
    ms.sort_unstable();
    let p95 = *ms.get((ms.len() * 95).div_ceil(100).checked_sub(1)?)?;
    Some((ms.iter().sum::<u64>() / ms.len() as u64, p95))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::inputs::Position;

    fn line(line: usize) -> Position {
        Position {
            date: "2026-12-29".parse().unwrap(),
            line,
        }
    }

    fn judgment(rating: Rating, suitable: &[usize]) -> Judgment {
        Judgment {
            batch_sha256: String::new(),
            rating,
            suitable: suitable.iter().map(|n| line(*n)).collect(),
        }
    }

    fn case(speak: Option<f64>, judgment: Option<&Judgment>) -> Case<'_> {
        Case {
            stratum: if speak.is_some() {
                Stratum::Picked
            } else {
                Stratum::Ignored
            },
            speak: speak.map(|probability| Speak {
                probability,
                selected: Some(line(1)),
            }),
            judgment,
        }
    }

    /// Calculated by hand: 10 picked batches with 5 verdicts, 100 ignored ones
    /// with 4.
    #[test]
    fn a_small_data_set() {
        let good = judgment(Rating::Good, &[1, 2]);
        let other_line = judgment(Rating::Acceptable, &[2]);
        let no_line = judgment(Rating::Good, &[]);
        let bad = judgment(Rating::Bad, &[1]);
        let mut cases = vec![
            case(Some(0.95), Some(&good)),
            case(Some(0.9), Some(&other_line)),
            case(Some(0.8), Some(&no_line)),
            case(Some(0.7), Some(&bad)),
            case(Some(0.6), Some(&good)),
        ];
        cases.extend((0..5).map(|_| case(Some(0.9), None)));
        cases.push(case(None, Some(&good)));
        cases.extend((0..3).map(|_| case(None, Some(&bad))));
        cases.extend((0..96).map(|_| case(None, None)));
        let sample = Sample {
            picked: Group {
                batches: 10,
                verdicts: 5,
            },
            ignored: Group {
                batches: 100,
                verdicts: 4,
            },
            skipped: 0,
        };
        let expected = Score {
            speaks: 8,
            right: 3,
            wrong: 0,
            missed: 2,
            // Found 3 x 2, missed 1 x 2 and 1 x 25.
            recall: Some(6.0 / 33.0),
            marked: 2,
            selected_right: 1,
        };
        assert_eq!(Score::of(&cases, &sample, 80), expected);
        let low = Score::of(&cases, &sample, 50);
        assert_eq!((low.right, low.wrong, low.missed), (4, 1, 1));
        assert_eq!(low.recall, Some(8.0 / 33.0));

        // Nobody looked at what was ignored, so nobody knows what is missing.
        let blind = Sample {
            ignored: Group {
                batches: 100,
                verdicts: 0,
            },
            ..sample
        };
        assert_eq!(Score::of(&cases, &blind, 80).recall, None);

        let bins = calibration(&cases);
        let counts: Vec<_> = bins.iter().map(|b| (b.from, b.right, b.verdicts)).collect();
        assert_eq!(counts, [(60, 1, 1), (70, 0, 1), (80, 1, 1), (90, 2, 2)]);
        assert!((bins[3].claimed() - 92.5).abs() < 1e-9);
    }

    #[test]
    fn advice_needs_thirty_verdicts_and_the_target() {
        let score = |right, wrong, recall| Score {
            speaks: 100,
            right,
            wrong,
            recall: Some(recall),
            ..Score::default()
        };
        // Exactly 75% and 30 verdicts, more recall below but too imprecise.
        let sweep = [
            (50, score(25, 15, 0.9)),
            (60, score(24, 8, 0.7)),
            (70, score(23, 7, 0.6)),
            (80, score(29, 0, 0.5)),
        ];
        assert_eq!(advise(&sweep, 75), Advice::Threshold(60, sweep[1].1));
        assert_eq!(advise(&sweep, 76), Advice::Threshold(70, sweep[2].1));
        assert_eq!(advise(&sweep, 95), Advice::TooImprecise(70, sweep[2].1));
        // 29 right ones are not enough, however good that looks.
        assert_eq!(advise(&sweep[3..], 75), Advice::TooFewVerdicts(29));
        assert_eq!(advise(&[], 75), Advice::TooFewVerdicts(0));
        // No difference between them, so the lower one.
        let same = [(50, score(30, 0, 0.5)), (55, score(30, 0, 0.5))];
        assert_eq!(advise(&same, 75), Advice::Threshold(50, same[0].1));
    }

    #[test]
    fn latency_uses_the_nearest_rank() {
        assert_eq!(latency(Vec::new()), None);
        assert_eq!(latency(vec![7]), Some((7, 7)));
        assert_eq!(latency((1..=20).rev().collect()), Some((10, 19)));
        assert_eq!(latency((1..=21).collect()), Some((11, 20)));
    }
}
