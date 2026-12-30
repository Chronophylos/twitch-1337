//! What stored answers and verdicts say about a model. Needs only the run file.

use std::collections::HashMap;

use eyre::Result;

use crate::run_file::{BatchRef, Judgment, Rating, RunFile, Speak};

/// Fewer verdicts than this prove nothing.
pub const ENOUGH: usize = 30;

/// Batches are drawn for review from two groups, because models ignore most of
/// chat. [`Sample::weight`] makes up for that.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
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

#[derive(Debug, Default)]
pub struct Sample {
    pub picked: Group,
    pub ignored: Group,
    pub skipped: usize,
    /// Batches of a kind without any verdict, so nothing is known about them.
    pub unknown: usize,
    /// Batches of a kind where every one was skipped. No review can change that.
    pub left_out: usize,
    /// Verdicts from an older version, so none of them has a weight.
    pub is_old: bool,
    /// By [`RunFile::history`]. Verdicts can be older than the current groups,
    /// after another model was added.
    kinds: HashMap<Vec<Option<Stratum>>, Kind>,
}

#[derive(Clone, Copy, Debug, Default)]
struct Kind {
    batches: usize,
    verdicts: usize,
    skipped: usize,
}

/// Why a verdict has no weight.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Unknown {
    /// Nobody has reviewed a batch of this kind.
    Unreviewed,
    OldVersion,
}

impl Sample {
    pub fn of(file: &RunFile) -> Result<Self> {
        let mut sample = Self {
            is_old: file.has_unplaced_verdict(),
            ..Self::default()
        };
        for batch in file.batches()? {
            let Some(stratum) = Stratum::of(file, batch)? else {
                continue;
            };
            let group = match stratum {
                Stratum::Picked => &mut sample.picked,
                Stratum::Ignored => &mut sample.ignored,
            };
            let kind = sample.kinds.entry(file.history(&batch.sha256)).or_default();
            group.batches += 1;
            kind.batches += 1;
            match file.judgment(&batch.sha256).map(|j| j.rating) {
                Some(Rating::Skip) => {
                    sample.skipped += 1;
                    kind.skipped += 1;
                }
                Some(_) => {
                    group.verdicts += 1;
                    kind.verdicts += 1;
                }
                None => {}
            }
        }
        for kind in sample.kinds.values().filter(|kind| kind.verdicts == 0) {
            if kind.skipped == kind.batches {
                sample.left_out += kind.batches;
            } else {
                sample.unknown += kind.batches;
            }
        }
        Ok(sample)
    }

    /// How many batches a verdict on this one stands for.
    pub fn weight(&self, file: &RunFile, batch_sha256: &str) -> Result<f64, Unknown> {
        if self.is_old {
            return Err(Unknown::OldVersion);
        }
        match self.kinds.get(&file.history(batch_sha256)) {
            Some(kind) if kind.verdicts > 0 => Ok(kind.batches as f64 / kind.verdicts as f64),
            // Left out: there is no verdict to weigh.
            Some(kind) if kind.skipped == kind.batches => Ok(0.0),
            _ => Err(Unknown::Unreviewed),
        }
    }
}

/// One batch that a profile answered.
pub struct Case<'a> {
    /// [`Sample::weight`].
    pub weight: Result<f64, Unknown>,
    pub speak: Option<Speak>,
    /// Without skipped ones.
    pub judgment: Option<&'a Judgment>,
    /// Messages the model could choose from.
    pub messages: usize,
}

impl Case<'_> {
    pub fn speaks(&self, min_speak: u8) -> Option<Speak> {
        self.speak.filter(|speak| speak.reaches(min_speak))
    }
}

/// A share among verdicts, each counted for the batches it stands for.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Share {
    /// Plain counts.
    pub yes: usize,
    pub all: usize,
    yes_weight: f64,
    weight: f64,
    squares: f64,
}

impl Share {
    fn add(&mut self, weight: f64, is_yes: bool) {
        self.all += 1;
        self.weight += weight;
        self.squares += weight * weight;
        if is_yes {
            self.yes += 1;
            self.yes_weight += weight;
        }
    }

    pub fn value(&self) -> Option<f64> {
        (self.all > 0).then(|| self.yes_weight / self.weight)
    }

    /// 95% Wilson interval. Uneven weights say less than their number, so it uses
    /// the effective sample size (Kish).
    pub fn range(&self) -> Option<(f64, f64)> {
        const Z: f64 = 1.96;
        let share = self.value()?;
        let n = self.weight * self.weight / self.squares;
        let z2 = Z * Z / n;
        let middle = share + z2 / 2.0;
        let spread = Z * (share * (1.0 - share) / n + z2 / (4.0 * n)).sqrt();
        let bound = |at: f64| (at / (1.0 + z2)).clamp(0.0, 1.0);
        Some((bound(middle - spread), bound(middle + spread)))
    }

    fn reaches(&self, target: u8) -> bool {
        // Sums of weights are not exact.
        self.value()
            .is_some_and(|share| share * 100.0 >= f64::from(target) - 1e-9)
    }
}

/// How one profile does at one threshold.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Score {
    /// Reviewed or not.
    pub speaks: usize,
    /// Right among the reviewed speaks.
    pub precision: Share,
    /// It speaks on batches whose verdicts have no weight.
    pub precision_unknown: Option<Unknown>,
    /// Found among the reviewed good moments.
    pub recall: Share,
    /// Like for precision, for any batch.
    pub recall_unknown: Option<Unknown>,
    /// Batches where it stays silent, and those with a verdict.
    pub silent: usize,
    pub silent_verdicts: usize,
    /// The most batches one of those verdicts stands for.
    pub silent_weight: f64,
    /// The model's message among the marked ones. Only where it had a choice and
    /// was right to speak.
    pub selection: Share,
}

impl Score {
    pub fn of(cases: &[Case<'_>], min_speak: u8) -> Self {
        let mut score = Self::default();
        for case in cases {
            let speak = case.speaks(min_speak);
            if speak.is_some() {
                score.speaks += 1;
            } else {
                score.silent += 1;
            }
            let weight = match case.weight {
                Ok(weight) => weight,
                Err(why) => {
                    score.recall_unknown = Some(why);
                    if speak.is_some() {
                        score.precision_unknown = Some(why);
                    }
                    continue;
                }
            };
            let Some(judgment) = case.judgment else {
                continue;
            };
            let is_positive = judgment.is_positive();
            if is_positive {
                score.recall.add(weight, speak.is_some());
            }
            let Some(speak) = speak else {
                score.silent_verdicts += 1;
                score.silent_weight = score.silent_weight.max(weight);
                continue;
            };
            score.precision.add(weight, is_positive);
            if is_positive && case.messages > 1 && !judgment.suitable.is_empty() {
                let hit = speak
                    .selected
                    .is_some_and(|line| judgment.suitable.contains(&line));
                score.selection.add(weight, hit);
            }
        }
        score
    }

    /// Recall if one of the silent verdicts had been a missed good moment.
    pub fn recall_with_a_miss(&self) -> f64 {
        self.recall.yes_weight / (self.recall.weight + self.silent_weight)
    }
}

#[derive(Debug, PartialEq)]
pub enum Advice {
    Threshold(u8, Score),
    /// The threshold with the most verdicts has too few.
    TooFewVerdicts(usize),
    /// It speaks on batches of a kind nobody has reviewed.
    Unknown,
    /// Every threshold with enough verdicts misses the target. The best one.
    TooImprecise(u8, Score),
}

/// The threshold with the highest recall among those that meet `target` with
/// enough verdicts.
pub fn advise(sweep: &[(u8, Score)], target: u8) -> Advice {
    let value = |share: &Share| share.value().unwrap_or_default();
    let enough: Vec<_> = sweep
        .iter()
        .filter(|(_, score)| score.precision_unknown.is_none() && score.precision.all >= ENOUGH)
        .collect();
    let fits = enough.iter().filter(|(_, s)| s.precision.reaches(target));
    // Recall can be unknown, but a lower threshold never finds less.
    let best_recall = fits.max_by(|(a_at, a), (b_at, b)| {
        value(&a.recall)
            .total_cmp(&value(&b.recall))
            .then(value(&a.precision).total_cmp(&value(&b.precision)))
            .then(b_at.cmp(a_at))
    });
    if let Some((at, score)) = best_recall {
        return Advice::Threshold(*at, *score);
    }
    let most_precise = enough.iter().max_by(|(a_at, a), (b_at, b)| {
        let precision = value(&a.precision).total_cmp(&value(&b.precision));
        precision.then(b_at.cmp(a_at))
    });
    match most_precise {
        Some((at, score)) => Advice::TooImprecise(*at, *score),
        None if sweep
            .iter()
            .any(|(_, score)| score.precision_unknown.is_some()) =>
        {
            Advice::Unknown
        }
        None => {
            let most = sweep.iter().map(|(_, score)| score.precision.all).max();
            Advice::TooFewVerdicts(most.unwrap_or_default())
        }
    }
}

/// Reviewed speaks by the model's probability, in steps of ten percent.
pub fn calibration(cases: &[Case<'_>]) -> Vec<Bin> {
    let mut bins: Vec<Bin> = (0..10)
        .map(|tenth| Bin {
            from: tenth * 10,
            ..Bin::default()
        })
        .collect();
    for case in cases {
        let Some(speak) = case.speak else { continue };
        // From the top, so 100% falls into the last one. As exact as the
        // threshold itself.
        let bin = bins.iter_mut().rev().find(|bin| speak.reaches(bin.from));
        match (bin, case.weight, case.judgment) {
            (Some(bin), Err(why), _) => bin.unknown = Some(why),
            (Some(bin), Ok(weight), Some(judgment)) => {
                bin.right.add(weight, judgment.is_positive());
                bin.probabilities += weight * speak.probability;
            }
            _ => {}
        }
    }
    bins.retain(|bin| bin.right.all > 0);
    bins
}

#[derive(Debug, Default, PartialEq)]
pub struct Bin {
    /// Percent.
    pub from: u8,
    pub right: Share,
    /// Like [`Score::precision_unknown`].
    pub unknown: Option<Unknown>,
    probabilities: f64,
}

impl Bin {
    /// Percent.
    pub fn claimed(&self) -> f64 {
        100.0 * self.probabilities / self.right.weight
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

    fn case(weight: f64, speak: Option<f64>, judgment: Option<&Judgment>) -> Case<'_> {
        Case {
            weight: Ok(weight),
            speak: speak.map(|probability| Speak {
                probability,
                selected: Some(line(1)),
            }),
            judgment,
            messages: 2,
        }
    }

    fn close(found: Option<f64>, expected: f64) -> bool {
        found.is_some_and(|found| (found - expected).abs() < 1e-9)
    }

    /// Calculated by hand: a verdict stands for 2 batches or for 25.
    #[test]
    fn a_small_data_set() {
        let good = judgment(Rating::Good, &[1, 2]);
        let other_line = judgment(Rating::Acceptable, &[2]);
        let no_line = judgment(Rating::Good, &[]);
        let bad = judgment(Rating::Bad, &[1]);
        let mut cases = vec![
            case(2.0, Some(0.95), Some(&good)),
            case(2.0, Some(0.9), Some(&other_line)),
            case(2.0, Some(0.8), Some(&no_line)),
            case(2.0, Some(0.7), Some(&bad)),
            case(2.0, Some(0.6), Some(&good)),
        ];
        // Nothing to choose from.
        cases.push(Case {
            messages: 1,
            ..case(2.0, Some(0.9), Some(&good))
        });
        cases.extend((0..5).map(|_| case(2.0, Some(0.9), None)));
        cases.push(case(25.0, None, Some(&good)));
        cases.extend((0..3).map(|_| case(25.0, None, Some(&bad))));
        cases.extend((0..96).map(|_| case(25.0, None, None)));

        let score = Score::of(&cases, 80);
        assert_eq!((score.speaks, score.silent), (9, 102));
        assert_eq!((score.precision.yes, score.precision.all), (4, 4));
        // Found 4 x 2, missed 1 x 2 and 1 x 25.
        assert!(close(score.recall.value(), 8.0 / 35.0));
        assert_eq!((score.recall.yes, score.recall.all), (4, 6));
        assert_eq!((score.selection.yes, score.selection.all), (1, 2));
        assert_eq!(score.silent_verdicts, 6);
        let low = Score::of(&cases, 50);
        assert!(close(low.precision.value(), 5.0 / 6.0));
        assert!(close(low.recall.value(), 10.0 / 35.0));

        let bins = calibration(&cases);
        let counts: Vec<_> = bins
            .iter()
            .map(|b| (b.from, b.right.yes, b.right.all))
            .collect();
        assert_eq!(counts, [(60, 1, 1), (70, 0, 1), (80, 1, 1), (90, 3, 3)]);
        assert!((bins[3].claimed() - 275.0 / 3.0).abs() < 1e-9);

        // Another model speaks on both kinds: 5 good and 1 bad verdict for 2
        // batches each, 1 good and 3 bad ones for 25 each.
        for case in &mut cases {
            case.speak = Some(Speak {
                probability: 0.6,
                selected: None,
            });
        }
        let always = Score::of(&cases, 50);
        assert_eq!((always.precision.yes, always.precision.all), (6, 10));
        assert!(close(always.precision.value(), 35.0 / 112.0));
        assert!(close(calibration(&cases)[0].right.value(), 35.0 / 112.0));

        // A kind without a verdict.
        cases.push(Case {
            weight: Err(Unknown::Unreviewed),
            ..case(1.0, None, None)
        });
        let score = Score::of(&cases, 50);
        assert!(score.recall_unknown.is_some() && score.precision_unknown.is_none());
        cases.push(Case {
            weight: Err(Unknown::Unreviewed),
            ..case(1.0, Some(0.9), None)
        });
        assert!(Score::of(&cases, 50).precision_unknown.is_some());
    }

    /// 60 verdicts each on 115 picked and 1,085 ignored batches, as reviews by
    /// hand found them. The plain counts say 48% and 77%.
    #[test]
    fn a_share_counts_batches_and_not_verdicts() {
        for (picked, ignored, expected) in [(54, 3, 13), (56, 36, 63)] {
            let mut share = Share::default();
            for n in 0..60 {
                share.add(115.0 / 60.0, n < picked);
                share.add(1085.0 / 60.0, n < ignored);
            }
            assert_eq!((share.value().unwrap() * 100.0).round() as i32, expected);
        }
    }

    #[test]
    fn the_range_is_wilsons_and_grows_with_uneven_weights() {
        let share = |weights: &[(f64, bool)]| {
            let mut share = Share::default();
            for (weight, is_yes) in weights {
                share.add(*weight, *is_yes);
            }
            share
        };
        let even: Vec<_> = (0..30).map(|n| (3.0, n < 23)).collect();
        let (low, high) = share(&even).range().unwrap();
        // 23 of 30, from a table.
        assert!((low - 0.591).abs() < 0.001 && (high - 0.882).abs() < 0.001);
        let uneven: Vec<_> = (0..30)
            .map(|n| (if n % 10 == 0 { 50.0 } else { 1.0 }, n < 23))
            .collect();
        let (wide_low, wide_high) = share(&uneven).range().unwrap();
        assert!(wide_high - wide_low > 1.5 * (high - low));
        assert_eq!(Share::default().range(), None);
        // Never certain.
        let all: Vec<_> = (0..36).map(|_| (1.0, true)).collect();
        let (low, high) = share(&all).range().unwrap();
        assert!((low - 0.904).abs() < 0.001 && high > 0.999);
    }

    #[test]
    fn advice_needs_thirty_verdicts_and_the_target() {
        let share = |yes: usize, all: usize| {
            let mut share = Share::default();
            (0..all).for_each(|n| share.add(1.0, n < yes));
            share
        };
        let score = |right, wrong, found| Score {
            speaks: 100,
            precision: share(right, right + wrong),
            recall: share(found, 10),
            ..Score::default()
        };
        // Exactly 75% and 30 verdicts, more recall below but too imprecise.
        let sweep = [
            (50, score(25, 15, 9)),
            (60, score(24, 8, 7)),
            (70, score(23, 7, 6)),
            (80, score(29, 0, 5)),
        ];
        assert_eq!(advise(&sweep, 75), Advice::Threshold(60, sweep[1].1));
        assert_eq!(advise(&sweep, 76), Advice::Threshold(70, sweep[2].1));
        assert_eq!(advise(&sweep, 95), Advice::TooImprecise(70, sweep[2].1));
        // 29 right ones are not enough, however good that looks.
        assert_eq!(advise(&sweep[3..], 75), Advice::TooFewVerdicts(29));
        assert_eq!(advise(&[], 75), Advice::TooFewVerdicts(0));
        // No difference between them, so the lower one.
        let same = [(50, score(30, 0, 5)), (55, score(30, 0, 5))];
        assert_eq!(advise(&same, 75), Advice::Threshold(50, same[0].1));
        let unknown = Score {
            precision_unknown: Some(Unknown::Unreviewed),
            ..same[0].1
        };
        assert_eq!(advise(&[(50, unknown)], 75), Advice::Unknown);
    }

    #[test]
    fn latency_uses_the_nearest_rank() {
        assert_eq!(latency(Vec::new()), None);
        assert_eq!(latency(vec![7]), Some((7, 7)));
        assert_eq!(latency((1..=20).rev().collect()), Some((10, 19)));
        assert_eq!(latency((1..=21).collect()), Some((11, 20)));
    }
}
