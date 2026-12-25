//! Summed speeds: what all requests that ran at the same moment delivered together.
//!
//! The speeds of requests that run at the same time are added, and this is averaged over the time
//! in which at least one of them ran. Idle time does not count.

use std::collections::BTreeMap;

use serde::Serialize;

use super::Sample;
use crate::db::Period;

/// The speeds of one finished request and when it ran.
#[derive(Debug, Clone, Copy)]
pub struct Work {
    pub finished_at: i64,
    pub duration_ms: i64,
    pub ttft_ms: Option<i64>,
    pub completion_tokens: Option<i64>,
    pub prefill_tps: Option<f64>,
    pub tg_tps: Option<f64>,
}

/// Summed speeds in tokens per second; `None` when nothing was measured.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize)]
pub struct Summed {
    pub prefill: Option<f64>,
    pub tg: Option<f64>,
}

/// A time in which tokens were processed at a speed. The end is not part of it.
#[derive(Debug, Clone, Copy)]
struct Span {
    from: i64,
    to: i64,
    speed: f64,
}

impl Work {
    pub fn new(finished_at: i64, duration_ms: u32, sample: &Sample) -> Self {
        Self {
            finished_at,
            duration_ms: duration_ms.into(),
            ttft_ms: sample.ttft_ms.map(i64::from),
            completion_tokens: sample.completion_tokens.map(i64::from),
            prefill_tps: sample.prefill_tps,
            tg_tps: sample.tg_tps,
        }
    }

    /// When the prompt was read and when the answer was generated. Generation ends with the
    /// request and takes as long as its tokens need at its speed. The prompt was read before
    /// that, for as long as the first token took.
    fn spans(&self) -> (Option<Span>, Option<Span>) {
        let duration = self.duration_ms.max(0);
        let generating = match (self.completion_tokens, self.tg_tps) {
            (Some(tokens), Some(speed)) if speed > 0.0 => millis(tokens, speed).min(duration),
            _ => self.ttft_ms.map_or(0, |ttft| (duration - ttft).max(0)),
        };
        let first_token = self.finished_at - generating;
        let rest = duration - generating;
        let reading = self.ttft_ms.map_or(rest, |ttft| ttft.clamp(0, rest));
        let span = |from: i64, to: i64, speed: Option<f64>| {
            speed
                .filter(|_| to > from)
                .map(|speed| Span { from, to, speed })
        };
        (
            span(first_token - reading, first_token, self.prefill_tps),
            span(first_token, self.finished_at, self.tg_tps),
        )
    }
}

/// How long it takes to produce `tokens` at `speed` per second.
#[allow(clippy::cast_possible_truncation, clippy::cast_precision_loss)]
fn millis(tokens: i64, speed: f64) -> i64 {
    (tokens as f64 / speed * 1000.0).round() as i64
}

/// Summed speeds for every step of the period that has some, by the start of the step.
pub fn summed(work: impl IntoIterator<Item = Work>, period: Period) -> BTreeMap<i64, Summed> {
    let (mut prefill, mut tg) = (Vec::new(), Vec::new());
    for item in work {
        let (reading, generating) = item.spans();
        prefill.extend(reading);
        tg.extend(generating);
    }
    let mut out: BTreeMap<i64, Summed> = BTreeMap::new();
    for (ts, speed) in per_step(&prefill, period) {
        out.entry(ts).or_default().prefill = Some(speed);
    }
    for (ts, speed) in per_step(&tg, period) {
        out.entry(ts).or_default().tg = Some(speed);
    }
    out
}

/// Summed speeds over the whole period.
pub fn summed_over(work: impl IntoIterator<Item = Work>, from: i64, to: i64) -> Summed {
    let step = (to - from).max(1);
    let period = Period { from, to, step };
    summed(work, period).remove(&from).unwrap_or_default()
}

fn per_step(spans: &[Span], period: Period) -> impl Iterator<Item = (i64, f64)> {
    let Period { from, to, step } = period;
    let mut steps: BTreeMap<i64, Vec<Span>> = BTreeMap::new();
    for span in spans {
        let end = span.to.min(to);
        let mut start = span.from.max(from);
        while start < end {
            let ts = from + (start - from) / step * step;
            let next = end.min(ts.saturating_add(step));
            steps.entry(ts).or_default().push(Span {
                from: start,
                to: next,
                speed: span.speed,
            });
            start = next;
        }
    }
    steps.into_iter().map(|(ts, mut spans)| {
        spans.sort_unstable_by_key(|span| span.from);
        let (mut tokens, mut busy, mut covered) = (0.0, 0, i64::MIN);
        for span in spans {
            tokens = span.speed.mul_add(seconds(span.to - span.from), tokens);
            busy += (span.to - span.from.max(covered)).max(0);
            covered = covered.max(span.to);
        }
        (ts, tokens / seconds(busy))
    })
}

#[allow(clippy::cast_precision_loss)]
fn seconds(millis: i64) -> f64 {
    millis as f64 / 1000.0
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A request that read its prompt for `reading` ms and then generated for `generating` ms.
    fn run(finished_at: i64, reading: i64, generating: i64, prefill: f64, tg: u32) -> Work {
        Work {
            finished_at,
            duration_ms: reading + generating,
            ttft_ms: Some(reading),
            completion_tokens: Some(i64::from(tg) * generating / 1000),
            prefill_tps: Some(prefill),
            tg_tps: Some(tg.into()),
        }
    }

    #[test]
    fn requests_at_the_same_time_are_added() {
        let both = [
            run(10_000, 1000, 4000, 500.0, 20),
            run(10_000, 1000, 4000, 300.0, 30),
        ];
        assert_eq!(
            summed_over(both, 0, 20_000),
            Summed {
                prefill: Some(800.0),
                tg: Some(50.0)
            }
        );
    }

    #[test]
    fn idle_time_and_gaps_do_not_count() {
        let one_after_the_other = [
            run(5000, 1000, 4000, 500.0, 20),
            run(60_000, 1000, 4000, 300.0, 30),
        ];
        assert_eq!(
            summed_over(one_after_the_other, 0, 100_000),
            Summed {
                prefill: Some(400.0),
                tg: Some(25.0)
            }
        );
    }

    #[test]
    fn a_partial_overlap_counts_by_its_share() {
        // 20 t/s from 0 to 4 s and 30 t/s from 2 to 6 s: 200 tokens in 6 busy seconds.
        let both = [run(4000, 0, 4000, 1.0, 20), run(6000, 0, 4000, 1.0, 30)];
        let tg = summed_over(both, 0, 6000).tg.unwrap();
        assert!((tg - 200.0 / 6.0).abs() < 1e-9, "{tg}");
    }

    #[test]
    fn a_request_is_split_over_the_steps() {
        let period = Period {
            from: 10_000,
            to: 40_000,
            step: 10_000,
        };
        // Reads from 8 s to 12 s and generates until 25 s; the part before the period is cut off.
        let steps = summed([run(25_000, 4000, 13_000, 100.0, 40)], period);
        let both = Summed {
            prefill: Some(100.0),
            tg: Some(40.0),
        };
        let generation = Summed {
            prefill: None,
            tg: Some(40.0),
        };
        assert_eq!(
            steps.into_iter().collect::<Vec<_>>(),
            [(10_000, both), (20_000, generation)]
        );
    }

    #[test]
    fn unknown_speeds_are_left_out() {
        let unknown = Work {
            finished_at: 5000,
            duration_ms: 5000,
            ttft_ms: None,
            completion_tokens: None,
            prefill_tps: None,
            tg_tps: None,
        };
        assert_eq!(summed_over([unknown], 0, 10_000), Summed::default());
    }
}
