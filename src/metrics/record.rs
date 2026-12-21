//! Collects what is known about a request and hands it over when the request ends.

use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Mutex, PoisonError},
};

use tokio::time::Instant;

use super::{Meter, Sample};
use crate::{config::Api, db::now_ms, router::RouteKind};

/// Requests kept per target for the live numbers.
const RECENT: usize = 500;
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

/// Receives the records of all requests.
#[derive(Debug, Default)]
pub struct Metrics {
    recent: Mutex<HashMap<String, VecDeque<Record>>>,
}

impl Metrics {
    fn add(&self, record: Record) {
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

    /// The last requests of a target, oldest first.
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
        let metrics = Arc::default();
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
    fn keeps_a_limited_number_of_requests() {
        let metrics = Arc::default();
        for i in 0..RECENT + 10 {
            let mut recording = recording(&metrics);
            recording.record.ts = i64::try_from(i).unwrap();
            recording.finish(None);
        }
        let recent = metrics.recent("a1");
        assert_eq!((recent.len(), recent[0].ts), (RECENT, 10));
    }
}
