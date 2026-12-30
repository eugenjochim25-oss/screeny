// Copyright (c) 2024-2026 ScreenerBot (screenerbot.io)
// SPDX-License-Identifier: BUSL-1.1

//! How long Screeny needs from a fill of the source until its own order is answered.
//!
//! The samples are kept in memory only, the most recent ones, and are summarised for
//! the status page.

use std::collections::VecDeque;
use std::sync::{Mutex, PoisonError};

use serde::Serialize;

/// How many samples are kept.
pub const CAPACITY: usize = 1024;

/// The latency of the recent orders, in milliseconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct LatencySummary {
    /// How many samples the percentiles are computed from.
    pub count: usize,
    /// The median: half of the samples are at or below it.
    pub p50_ms: i64,
    /// 95 percent of the samples are at or below it.
    pub p95_ms: i64,
    /// The most recent sample.
    pub last_ms: i64,
}

/// The latency samples of the perps module.
#[derive(Debug, Default)]
pub struct Telemetry {
    samples: Mutex<VecDeque<i64>>,
}

impl Telemetry {
    /// A telemetry without samples.
    pub fn new() -> Self {
        Self::default()
    }

    /// Record one latency in milliseconds. A negative value comes from a clock that
    /// runs behind the exchange's and counts as zero.
    pub fn record(&self, ms: i64) {
        push(&mut lock(&self.samples), ms.max(0));
    }

    /// The percentiles of the samples kept, nearest-rank: the percentile is the
    /// sample at the rank `ceil(q × count)`. Without samples everything is zero.
    pub fn summary(&self) -> LatencySummary {
        let samples = lock(&self.samples);
        let mut sorted: Vec<i64> = samples.iter().copied().collect();
        sorted.sort_unstable();
        LatencySummary {
            count: sorted.len(),
            p50_ms: percentile(&sorted, 50, 100),
            p95_ms: percentile(&sorted, 95, 100),
            last_ms: samples.back().copied().unwrap_or(0),
        }
    }
}

/// A poisoned lock still holds usable data: the samples are only pushed and read.
fn lock<T>(lock: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    lock.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The sample at the rank `numerator / denominator` of the sorted `samples`, or
/// zero if there are none.
fn percentile(samples: &[i64], numerator: usize, denominator: usize) -> i64 {
    if samples.is_empty() {
        return 0;
    }
    let rank = (numerator * samples.len() + denominator - 1) / denominator;
    samples[rank.saturating_sub(1).min(samples.len() - 1)]
}

/// A queue that never holds more than `CAPACITY` samples.
fn push(samples: &mut VecDeque<i64>, ms: i64) {
    if samples.len() == CAPACITY {
        samples.pop_front();
    }
    samples.push_back(ms);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn without_samples_the_summary_is_zero() {
        assert_eq!(
            Telemetry::new().summary(),
            LatencySummary {
                count: 0,
                p50_ms: 0,
                p95_ms: 0,
                last_ms: 0,
            }
        );
    }

    #[test]
    fn the_summary_of_a_hundred_values_gives_the_median_and_the_95th_percentile() {
        let telemetry = Telemetry::new();
        // Recorded newest first, so that the summary has to sort.
        for ms in (1..=100).rev() {
            telemetry.record(ms);
        }
        assert_eq!(
            telemetry.summary(),
            LatencySummary {
                count: 100,
                p50_ms: 50,
                p95_ms: 95,
                last_ms: 1,
            }
        );
    }

    #[test]
    fn a_single_sample_is_every_percentile() {
        let telemetry = Telemetry::new();
        telemetry.record(312);
        assert_eq!(
            telemetry.summary(),
            LatencySummary {
                count: 1,
                p50_ms: 312,
                p95_ms: 312,
                last_ms: 312,
            }
        );
    }

    #[test]
    fn two_samples_give_the_lower_as_the_median_and_the_higher_as_the_95th() {
        let telemetry = Telemetry::new();
        telemetry.record(400);
        telemetry.record(200);
        assert_eq!(
            telemetry.summary(),
            LatencySummary {
                count: 2,
                p50_ms: 200,
                p95_ms: 400,
                last_ms: 200,
            }
        );
    }

    #[test]
    fn a_negative_latency_counts_as_zero() {
        let telemetry = Telemetry::new();
        telemetry.record(-40);
        telemetry.record(300);
        assert_eq!(
            telemetry.summary(),
            LatencySummary {
                count: 2,
                p50_ms: 0,
                p95_ms: 300,
                last_ms: 300,
            }
        );
    }

    #[test]
    fn only_the_most_recent_samples_are_kept() {
        let telemetry = Telemetry::new();
        let total = CAPACITY as i64 + 10;
        for ms in 1..=total {
            telemetry.record(ms);
        }
        // Kept are the values 11 to 1034.
        assert_eq!(
            telemetry.summary(),
            LatencySummary {
                count: CAPACITY,
                p50_ms: 522,
                p95_ms: 983,
                last_ms: total,
            }
        );
    }

    #[test]
    fn the_summary_is_serialized_for_the_status_page() {
        let telemetry = Telemetry::new();
        telemetry.record(120);
        assert_eq!(
            serde_json::to_value(telemetry.summary()).unwrap(),
            serde_json::json!({
                "count": 1,
                "p50_ms": 120,
                "p95_ms": 120,
                "last_ms": 120,
            })
        );
    }

    #[test]
    fn the_telemetry_can_be_shared_between_threads() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<Telemetry>();
    }
}
