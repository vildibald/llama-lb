//! Collects what is known about a request and hands it over when the request ends.

use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Mutex, PoisonError},
};

use serde::Serialize;
use tokio::{
    sync::mpsc::{self, error::TrySendError},
    time::Instant,
};

use super::{Meter, Sample};
use crate::{
    config::Api,
    db::{Stats, now_ms},
    router::RouteKind,
};

/// Requests kept per target for the live numbers.
const RECENT: usize = 500;
/// Requests waiting to be saved.
const LOG_QUEUE: usize = 10_000;
/// Model names come from clients and can have any length.
const MAX_MODEL_CHARS: usize = 200;
/// The status nginx logs when the client closes the connection.
const CLIENT_CLOSED: u16 = 499;

/// One finished request.
#[derive(Debug, Clone, PartialEq)]
pub struct Record {
    /// When the request arrived.
    pub ts: i64,
    pub api_key_id: String,
    pub api: Api,
    pub requested_model: String,
    pub served_model: Option<String>,
    /// A backend id, or `openrouter:` and the account. Unset when the request was refused.
    pub target: Option<String>,
    pub route: Option<RouteKind>,
    /// Targets the request was sent to.
    pub attempts: u32,
    pub status: u16,
    pub stream: bool,
    pub sample: Sample,
    pub duration_ms: u32,
    pub error: Option<String>,
}

impl Record {
    pub fn finished_at(&self) -> i64 {
        self.ts + i64::from(self.duration_ms)
    }
}

#[derive(Debug, Serialize)]
pub struct Speeds {
    pub requests: usize,
    pub prefill: Stats,
    pub tg: Stats,
    pub ttft_ms: Stats,
}

/// Receives the records of all requests.
#[derive(Debug)]
pub struct Metrics {
    recent: Mutex<HashMap<String, VecDeque<Record>>>,
    log: mpsc::Sender<Record>,
}

impl Metrics {
    /// Also returns the records to be saved, for [`write_log`](super::write_log).
    pub fn new() -> (Arc<Self>, mpsc::Receiver<Record>) {
        let (log, records) = mpsc::channel(LOG_QUEUE);
        let metrics = Self {
            recent: Mutex::default(),
            log,
        };
        (Arc::new(metrics), records)
    }

    fn add(&self, record: Record) {
        // Losing a line of the log is better than making a request wait for the disk.
        if let Err(TrySendError::Full(_)) = self.log.try_send(record.clone()) {
            tracing::warn!("the request log cannot keep up, a request was not logged");
        }
        let Some(target) = record.target.clone() else {
            return;
        };
        let mut recent = self.recent.lock().unwrap_or_else(PoisonError::into_inner);
        let ring = recent.entry(target).or_default();
        if ring.len() == RECENT {
            ring.pop_front();
        }
        ring.push_back(record);
        drop(recent);
    }

    /// Speeds of the requests that finished on a target since a time, up to the last 500.
    pub fn speeds(&self, target: &str, since: i64) -> Speeds {
        let recent = self.recent.lock().unwrap_or_else(PoisonError::into_inner);
        let samples: Vec<_> = recent
            .get(target)
            .into_iter()
            .flatten()
            .filter(|record| record.finished_at() >= since)
            .map(|record| record.sample)
            .collect();
        drop(recent);
        Speeds {
            requests: samples.len(),
            prefill: Stats::of(samples.iter().filter_map(|s| s.prefill_tps)),
            tg: Stats::of(samples.iter().filter_map(|s| s.tg_tps)),
            ttft_ms: Stats::of(samples.iter().filter_map(|s| s.ttft_ms.map(f64::from))),
        }
    }

    /// The last requests of a target, oldest first.
    #[cfg(test)]
    pub fn recent(&self, target: &str) -> Vec<Record> {
        let recent = self.recent.lock().unwrap_or_else(PoisonError::into_inner);
        recent
            .get(target)
            .map(|ring| ring.iter().cloned().collect())
            .unwrap_or_default()
    }
}

/// A request in progress. It is recorded however it ends: when this is dropped without
/// [`finish`](Self::finish), the client went away.
#[derive(Debug)]
pub struct Recording {
    metrics: Arc<Metrics>,
    arrived: Instant,
    pub meter: Meter,
    pub record: Record,
    finished: bool,
}

impl Recording {
    pub fn new(metrics: &Arc<Metrics>, api_key_id: &str, api: Api) -> Self {
        Self {
            metrics: Arc::clone(metrics),
            arrived: Instant::now(),
            meter: Meter::new(api),
            record: Record {
                ts: now_ms(),
                api_key_id: api_key_id.to_owned(),
                api,
                requested_model: String::new(),
                served_model: None,
                target: None,
                route: None,
                attempts: 0,
                status: CLIENT_CLOSED,
                stream: false,
                sample: Sample::default(),
                duration_ms: 0,
                error: None,
            },
            finished: false,
        }
    }

    pub fn requested_model(&mut self, name: &str) {
        self.record.requested_model = name.chars().take(MAX_MODEL_CHARS).collect();
    }

    /// Notes that the request is being sent to a target, which starts the clock.
    pub fn sent_to(&mut self, target: &str, model: &str, route: RouteKind) {
        self.record.target = Some(target.to_owned());
        self.record.served_model = Some(model.to_owned());
        self.record.route = Some(route);
        self.record.attempts += 1;
        self.meter = Meter::new(self.record.api);
    }

    pub fn finish(mut self, error: Option<String>) {
        self.finished = true;
        self.record.error = error;
    }
}

impl Drop for Recording {
    fn drop(&mut self) {
        let mut record = self.record.clone();
        if !self.finished {
            record.status = CLIENT_CLOSED;
            record.error = Some("the client disconnected".to_owned());
        }
        record.sample = self.meter.sample();
        record.duration_ms = u32::try_from(self.arrived.elapsed().as_millis()).unwrap_or(u32::MAX);
        self.metrics.add(record);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn recording(metrics: &Arc<Metrics>) -> Recording {
        let mut recording = Recording::new(metrics, "laptop", Api::OpenAi);
        recording.requested_model(&"m".repeat(1000));
        recording.sent_to("a1", "model-a", RouteKind::Primary);
        recording.record.status = 200;
        recording
    }

    #[test]
    fn records_every_way_a_request_can_end() {
        let (metrics, _log) = Metrics::new();
        recording(&metrics).finish(None);
        recording(&metrics).finish(Some("cut off".into()));
        drop(recording(&metrics));
        // Refused before it had a target.
        Recording::new(&metrics, "laptop", Api::OpenAi).finish(None);
        let ends: Vec<_> = metrics
            .recent("a1")
            .into_iter()
            .map(|r| (r.status, r.error))
            .collect();
        assert_eq!(
            ends,
            [
                (200, None),
                (200, Some("cut off".into())),
                (499, Some("the client disconnected".into())),
            ]
        );
        assert_eq!(metrics.recent("a1")[0].requested_model.len(), 200);
    }

    #[test]
    fn a_full_log_queue_does_not_block() {
        let (metrics, mut log) = Metrics::new();
        for _ in 0..LOG_QUEUE + 5 {
            recording(&metrics).finish(None);
        }
        let mut logged = 0;
        while log.try_recv().is_ok() {
            logged += 1;
        }
        assert_eq!(logged, LOG_QUEUE);
    }

    #[test]
    fn keeps_a_limited_number_of_requests() {
        let (metrics, _log) = Metrics::new();
        for i in 0..RECENT + 10 {
            let mut recording = recording(&metrics);
            recording.record.ts = i64::try_from(i).unwrap();
            recording.finish(None);
        }
        let recent = metrics.recent("a1");
        assert_eq!((recent.len(), recent[0].ts), (RECENT, 10));
    }
}
