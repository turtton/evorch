//! The latency of the analysis: percentiles of the first-token time (TTFT) and a scatter of it
//! against the duration, from the individual requests the ledger still retains.
//!
//! The values are collected in the same pass that totals the rows: one `u32` per dimension a
//! request falls in (never the row), and the scatter keeps a bounded set. A rolled-up day has
//! no individual value, so it adds nothing here, and the percentiles are exact over what is
//! retained: they are never derived from the scatter, nor from percentiles of smaller sets.
//!
//! A percentile is the nearest rank: the `p`-th of `n` sorted observations is the one at
//! rank `ceil(p * n / 100)` (1-based, at least 1).
use super::{Facts, Key, Model};
use std::{
    collections::{BTreeMap, BinaryHeap, HashMap},
    hash::Hash,
};
use workbench_protocol::namespaces::diagnostics::{
    LatencyPoint, MAX_LATENCY_MONTHS, MAX_LATENCY_POINTS, MAX_LATENCY_WEEKS, MAX_USAGE_DAYS,
    TtftQuantiles, UsageDayLatency, UsageLatency, UsageSpanLatency,
};

fn millis(value: u64) -> u32 {
    u32::try_from(value).unwrap_or(u32::MAX)
}

/// The value at the nearest rank of `percent` in `sorted` (ascending, not empty).
fn nearest_rank(sorted: &[u32], percent: u64) -> u32 {
    let rank = (percent * sorted.len() as u64).div_ceil(100).max(1);
    sorted[usize::try_from(rank)
        .unwrap_or(usize::MAX)
        .min(sorted.len())
        - 1]
}

/// The percentiles of `values`, which are sorted in place; none without an observation.
pub(super) fn quantiles(values: &mut [u32]) -> Option<TtftQuantiles> {
    if values.is_empty() {
        return None;
    }
    values.sort_unstable();
    Some(TtftQuantiles {
        samples: u32::try_from(values.len()).unwrap_or(u32::MAX),
        p50_ms: nearest_rank(values, 50),
        p95_ms: nearest_rank(values, 95),
    })
}

/// A hash of a request id that does not depend on the process or the order rows are read in
/// (FNV-1a, then a finaliser so that the low and the high bits are both well mixed).
fn spread(id: &str) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    for byte in id.bytes() {
        hash = (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3);
    }
    hash ^= hash >> 30;
    hash = hash.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    hash ^= hash >> 27;
    hash = hash.wrapping_mul(0x94d0_49bb_1331_11eb);
    hash ^ (hash >> 31)
}

/// The requests of the scatter: when more than [`MAX_LATENCY_POINTS`] qualify, the ones whose
/// id hashes lowest, whatever the order they arrive in (ties on the hash fall to the values).
#[derive(Default)]
struct Scatter {
    population: u64,
    kept: BinaryHeap<(u64, u32, u32)>,
}

impl Scatter {
    fn offer(&mut self, id: &str, ttft: u32, duration: u32) {
        self.population += 1;
        let candidate = (spread(id), ttft, duration);
        if self.kept.len() < MAX_LATENCY_POINTS {
            self.kept.push(candidate);
        } else if let Some(mut worst) = self.kept.peek_mut()
            && candidate < *worst
        {
            *worst = candidate;
        }
    }
}

/// The observations of every dimension, borrowing the keys from the rows.
#[derive(Default)]
pub(super) struct Latency<'a> {
    all: Vec<u32>,
    days: BTreeMap<&'a str, Vec<u32>>,
    pub(super) providers: HashMap<Key<'a>, Vec<u32>>,
    pub(super) models: HashMap<Model<'a>, Vec<u32>>,
    pub(super) projects: HashMap<Key<'a>, Vec<u32>>,
    pub(super) threads: HashMap<Key<'a>, Vec<u32>>,
    pub(super) roles: HashMap<Key<'a>, Vec<u32>>,
    pub(super) purposes: HashMap<Key<'a>, Vec<u32>>,
    scatter: Scatter,
}

impl<'a> Latency<'a> {
    /// A retained request that observed a first-token time. The scatter also needs a duration
    /// (a request without one has no point to draw, but its first-token time still counts).
    pub(super) fn observe(&mut self, facts: &Facts<'a>, id: &str, ttft_ms: u64, duration_ms: u64) {
        let ttft = millis(ttft_ms);
        self.all.push(ttft);
        self.days.entry(facts.day).or_default().push(ttft);
        self.providers
            .entry(Key::Value(facts.provider))
            .or_default()
            .push(ttft);
        self.models
            .entry((facts.provider, facts.model))
            .or_default()
            .push(ttft);
        self.projects.entry(facts.project).or_default().push(ttft);
        self.threads.entry(facts.thread).or_default().push(ttft);
        self.roles.entry(facts.role).or_default().push(ttft);
        self.purposes.entry(facts.purpose).or_default().push(ttft);
        if duration_ms > 0 {
            self.scatter.offer(id, ttft, millis(duration_ms));
        }
    }

    /// The period, the days (the newest [`MAX_USAGE_DAYS`]), the weeks and the months, and the
    /// scatter. The weeks and months rank the requests of their days together (a percentile
    /// of daily percentiles is not one), and only the days from `oldest` on, which are the days
    /// the analysis lists: the totals beside them cover the same requests. The dimensions are
    /// taken from the public maps by [`ttft_of`].
    pub(super) fn summary(&mut self, oldest: &str) -> UsageLatency {
        let mut days: Vec<UsageDayLatency> = Vec::new();
        let mut weeks: BTreeMap<String, Vec<u32>> = BTreeMap::new();
        let mut months: BTreeMap<String, Vec<u32>> = BTreeMap::new();
        for (day, mut values) in std::mem::take(&mut self.days) {
            if day < oldest {
                continue;
            }
            if let Some(number) = super::super::day_number(day)
                && let Some(month) = day.get(..7)
            {
                let monday = number - (number + 3).rem_euclid(7);
                weeks
                    .entry(super::super::day_label(monday))
                    .or_default()
                    .extend_from_slice(&values);
                months
                    .entry(format!("{month}-01"))
                    .or_default()
                    .extend_from_slice(&values);
            }
            if let Some(ttft) = quantiles(&mut values) {
                days.push(UsageDayLatency {
                    day: super::first_line(day, 16),
                    ttft,
                });
            }
        }
        days.drain(..days.len().saturating_sub(MAX_USAGE_DAYS));
        let mut scatter: Vec<LatencyPoint> = std::mem::take(&mut self.scatter.kept)
            .into_iter()
            .map(|(_, ttft, duration)| LatencyPoint(ttft, duration))
            .collect();
        scatter.sort_unstable_by_key(|point| (point.0, point.1));
        UsageLatency {
            period: quantiles(&mut self.all),
            days,
            weeks: spans(weeks, MAX_LATENCY_WEEKS),
            months: spans(months, MAX_LATENCY_MONTHS),
            scatter_population: u32::try_from(self.scatter.population).unwrap_or(u32::MAX),
            scatter,
        }
    }
}

/// The newest `most` spans that have an observation, oldest first.
fn spans(by_start: BTreeMap<String, Vec<u32>>, most: usize) -> Vec<UsageSpanLatency> {
    let mut spans: Vec<UsageSpanLatency> = by_start
        .into_iter()
        .filter_map(|(start, mut values)| {
            Some(UsageSpanLatency {
                start,
                ttft: quantiles(&mut values)?,
            })
        })
        .collect();
    spans.drain(..spans.len().saturating_sub(most));
    spans
}

/// The percentiles of one group, none when none of its requests observed a first-token time.
pub(super) fn ttft_of<K: Hash + Eq>(
    observed: &mut HashMap<K, Vec<u32>>,
    key: &K,
) -> Option<TtftQuantiles> {
    observed.get_mut(key).and_then(|values| quantiles(values))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn of(mut values: Vec<u32>) -> Option<(u32, u32, u32)> {
        quantiles(&mut values).map(|q| (q.samples, q.p50_ms, q.p95_ms))
    }

    #[test]
    fn nearest_rank_is_the_value_at_the_ceiling_of_the_rank() {
        // n = 20: p95 is the 19th value, p50 the 10th.
        let values: Vec<u32> = (1..=20).map(|i| i * 10).rev().collect();
        assert_eq!(of(values), Some((20, 100, 190)));
        // n = 21: ceil(0.95 * 21) = 20, ceil(0.5 * 21) = 11.
        let values: Vec<u32> = (1..=21).map(|i| i * 10).collect();
        assert_eq!(of(values), Some((21, 110, 200)));
        // n = 100: the 95th value exactly, never a value in between.
        let values: Vec<u32> = (1..=100).collect();
        assert_eq!(of(values), Some((100, 50, 95)));
    }

    #[test]
    fn no_observation_has_no_percentile_and_one_is_every_percentile() {
        assert_eq!(of(Vec::new()), None);
        assert_eq!(of(vec![730]), Some((1, 730, 730)));
        assert_eq!(of(vec![40, 900]), Some((2, 40, 900)));
    }

    #[test]
    fn an_outlier_moves_the_top_percentile_only_when_it_is_in_the_top_rank() {
        let mut values: Vec<u32> = vec![100; 99];
        values.push(60_000);
        // The 95th of 100 is still an ordinary request: the 60 s outlier is the 100th.
        assert_eq!(of(values.clone()), Some((100, 100, 100)));
        values.extend([60_000; 5]);
        // 5 of 105 are slow now: the 100th of 105 is one of them.
        assert_eq!(of(values), Some((105, 100, 60_000)));
    }

    #[test]
    fn a_value_beyond_the_wire_width_is_clamped_not_wrapped() {
        assert_eq!(millis(u64::MAX), u32::MAX);
        assert_eq!(millis(1_500), 1_500);
    }

    fn points(ids: impl Iterator<Item = usize>) -> (u64, Vec<(u32, u32)>) {
        let mut scatter = Scatter::default();
        for index in ids {
            scatter.offer(&format!("req-{index}"), index as u32, index as u32 + 1);
        }
        let mut kept: Vec<(u32, u32)> = scatter.kept.into_iter().map(|(_, t, d)| (t, d)).collect();
        kept.sort_unstable();
        (scatter.population, kept)
    }

    #[test]
    fn the_scatter_keeps_every_request_up_to_the_bound() {
        let (population, kept) = points(0..MAX_LATENCY_POINTS);
        assert_eq!(population, MAX_LATENCY_POINTS as u64);
        assert_eq!(kept.len(), MAX_LATENCY_POINTS);
    }

    #[test]
    fn the_scatter_keeps_the_same_requests_whatever_the_order_and_never_more_than_the_bound() {
        let total = MAX_LATENCY_POINTS * 5 + 17;
        let (population, forward) = points(0..total);
        let (_, backward) = points((0..total).rev());
        let (_, shuffled) = points((0..total).map(|i| (i * 7919) % total));
        assert_eq!(population, total as u64);
        assert_eq!(forward.len(), MAX_LATENCY_POINTS);
        assert_eq!(forward, backward);
        assert_eq!(forward, shuffled);
        // A spread of ids, not the first or the last ones: the kept ids reach both ends.
        assert!(forward.first().is_some_and(|point| point.0 < 200));
        assert!(
            forward
                .last()
                .is_some_and(|point| point.0 as usize > total - 200)
        );
    }
}
