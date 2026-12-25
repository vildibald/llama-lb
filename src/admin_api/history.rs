//! What happened before.

use std::{collections::BTreeMap, convert::Infallible, sync::Arc, time::Duration};

use axum::{
    Extension, Json,
    extract::{Query, State},
    response::{
        IntoResponse, Response,
        sse::{Event, Sse},
    },
};
use futures::{Stream, stream};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::time::{MissedTickBehavior, interval};

use super::{AdminError, session::Session};
use crate::{
    db::{LogFilter, MINUTE_MS, Period, TimedRequest, minute_of, now_ms},
    metrics::{Summed, Work, summed, summed_over},
    state::App,
};

const LOG_STREAM_INTERVAL: Duration = Duration::from_secs(1);

const HOUR_MS: i64 = 60 * MINUTE_MS;
/// Steps to choose from when the request has none.
const STEPS: [i64; 6] = [
    MINUTE_MS,
    5 * MINUTE_MS,
    15 * MINUTE_MS,
    HOUR_MS,
    6 * HOUR_MS,
    24 * HOUR_MS,
];
/// As many as a chart can show.
const GOOD_POINTS: i64 = 300;
const MAX_POINTS: i64 = 3000;
/// The numbers of a minute are saved a moment after it ends.
const SETTLE_MS: i64 = 5000;
const MAX_PAGE: u32 = 500;

/// A period as requested. By default the last hour.
#[derive(Debug, Default, Deserialize)]
pub struct PeriodQuery {
    from: Option<i64>,
    to: Option<i64>,
    step: Option<i64>,
}

impl PeriodQuery {
    /// Does not go back further than `oldest`.
    pub fn since(self, oldest: i64) -> Self {
        let from = self.from.map(|from| from.max(oldest));
        Self { from, ..self }
    }

    /// Only whole minutes that are over.
    pub fn resolve(&self, now: i64) -> Result<Period, AdminError> {
        let last = minute_of(now - SETTLE_MS);
        let to = minute_of(self.to.unwrap_or(last)).min(last);
        let from = minute_of(self.from.unwrap_or(to - HOUR_MS)).max(0);
        if from >= to {
            return Err(AdminError::bad_request("the period has no complete minute"));
        }
        let length = to - from;
        let step = self.step.unwrap_or_else(|| {
            let fits = |step: &i64| length / step <= GOOD_POINTS;
            STEPS.into_iter().find(fits).unwrap_or(24 * HOUR_MS)
        });
        if step < MINUTE_MS || step % MINUTE_MS != 0 {
            return Err(AdminError::bad_request("step must be whole minutes"));
        }
        if length / step > MAX_POINTS {
            return Err(AdminError::bad_request("step is too short for the period"));
        }
        Ok(Period { from, to, step })
    }
}

#[derive(Deserialize)]
pub struct StatsFilter {
    target: Option<String>,
    model: Option<String>,
}

pub async fn stats(
    State(app): State<Arc<App>>,
    Query(period): Query<PeriodQuery>,
    Query(filter): Query<StatsFilter>,
) -> Result<Json<Value>, AdminError> {
    let period = period.resolve(now_ms())?;
    let points = app
        .db
        .perf(period, filter.target.as_deref(), filter.model.as_deref())
        .await?;
    Ok(Json(json!({"period": period, "points": points})))
}

#[derive(Deserialize)]
pub struct ThroughputQuery {
    /// `backend` (the default) or `model`.
    by: Option<String>,
    model: Option<String>,
}

const OPENROUTER: &str = "openrouter:";

/// Summed speeds over time, one line per backend or model and one for all local backends.
pub async fn throughput(
    State(app): State<Arc<App>>,
    Query(period): Query<PeriodQuery>,
    Query(query): Query<ThroughputQuery>,
) -> Result<Json<Value>, AdminError> {
    let now = now_ms();
    let period = period.resolve(now)?;
    let by_model = match query.by.as_deref() {
        None | Some("backend") => false,
        Some("model") => true,
        Some(_) => return Err(AdminError::bad_request("by must be backend or model")),
    };
    let requests = app
        .db
        .timed_requests(period, query.model.as_deref())
        .await?;

    // A line is named like a point of `stats`: by its target, or by its model and whether
    // OpenRouter served it.
    let mut lines: BTreeMap<(String, String), Vec<Work>> = BTreeMap::new();
    let mut local = Vec::new();
    for request in requests {
        let work = work(&request);
        let is_openrouter = request.target.starts_with(OPENROUTER);
        if !is_openrouter {
            local.push(work);
        }
        let line = if by_model {
            let target = if is_openrouter { OPENROUTER } else { "" };
            (target.to_owned(), request.model)
        } else {
            (request.target, String::new())
        };
        lines.entry(line).or_default().push(work);
    }

    let lines: Vec<_> = lines
        .into_iter()
        .map(|((target, model), work)| {
            let mut line = series(&work, period);
            line["target"] = json!(target);
            line["model"] = json!(model);
            line
        })
        .collect();
    let days = app.live.snapshot().config().retention.request_log_days;
    Ok(Json(json!({
        "period": period,
        "lines": lines,
        "total": series(&local, period),
        // The request log, which these numbers come from, goes back this far.
        "kept_from": now - i64::from(days) * 24 * HOUR_MS,
    })))
}

const fn work(request: &TimedRequest) -> Work {
    Work {
        finished_at: request.finished_at,
        duration_ms: request.duration_ms,
        ttft_ms: request.ttft_ms,
        completion_tokens: request.completion_tokens,
        prefill_tps: request.prefill_tps,
        tg_tps: request.tg_tps,
    }
}

/// The values of every step, and over the whole period.
fn series(work: &[Work], period: Period) -> Value {
    let points: Vec<_> = summed(work.iter().copied(), period)
        .into_iter()
        .map(|(ts, summed)| SummedPoint { ts, summed })
        .collect();
    let overall = summed_over(work.iter().copied(), period.from, period.to);
    json!({"points": points, "overall": overall})
}

#[derive(serde::Serialize)]
struct SummedPoint {
    ts: i64,
    #[serde(flatten)]
    summed: Summed,
}

#[derive(Deserialize)]
pub struct LogQuery {
    key: Option<String>,
    target: Option<String>,
    model: Option<String>,
    route: Option<String>,
    /// `ok`, `error` or a number.
    status: Option<String>,
    from: Option<i64>,
    to: Option<i64>,
    before: Option<i64>,
    after: Option<i64>,
    limit: Option<u32>,
}

fn filter_from(query: LogQuery) -> Result<LogFilter, AdminError> {
    let status = match query.status.as_deref() {
        None => None,
        Some("ok") => Some((0, 399)),
        Some("error") => Some((400, u16::MAX)),
        Some(number) => {
            let status = number
                .parse()
                .map_err(|_| AdminError::bad_request("status must be ok, error or a number"))?;
            Some((status, status))
        }
    };
    Ok(LogFilter {
        key: query.key,
        target: query.target,
        model: query.model,
        route: query.route,
        status,
        from: query.from,
        to: query.to,
        before: query.before,
        after: query.after,
    })
}

/// One page of the log. `next` is the `before` of the page after it.
pub async fn logs(
    State(app): State<Arc<App>>,
    Query(mut query): Query<LogQuery>,
) -> Result<Json<Value>, AdminError> {
    let limit = query.limit.unwrap_or(100).clamp(1, MAX_PAGE);
    query.after = None;
    let filter = filter_from(query)?;
    // One more tells whether there is another page.
    let mut items = app.db.requests(&filter, limit + 1).await?;
    let page = usize::try_from(limit).unwrap_or(usize::MAX);
    let has_more = items.len() > page;
    items.truncate(page);
    let next = items.last().filter(|_| has_more).map(|entry| entry.id);
    Ok(Json(json!({"items": items, "next": next})))
}

/// Sends only log entries newer than `after`, polled from the database, until the session
/// or the server ends. Without `after`, the newest existing entry is the starting point,
/// so a page that just loaded is not replayed.
pub async fn log_stream(
    State(app): State<Arc<App>>,
    Extension(session): Extension<Session>,
    headers: axum::http::HeaderMap,
    Query(query): Query<LogQuery>,
) -> Result<Response, AdminError> {
    let mut filter = filter_from(query)?;
    // The stream only ever sends what is newer than the cursor.
    filter.before = None;
    filter.from = None;
    filter.to = None;
    // A reconnect resumes from the last event the browser saw, which wins
    // over the `after` of the original URL.
    let mut cursor = headers
        .get("last-event-id")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<i64>().ok())
        .or_else(|| filter.after.take());
    if cursor.is_none() {
        let newest = app.db.requests(&filter, 1).await?;
        cursor = newest.first().map(|entry| entry.id);
    }
    let headers = [("x-accel-buffering", "no")];
    Ok((
        headers,
        Sse::new(log_stream_events(app, session, filter, cursor)),
    )
        .into_response())
}

fn log_stream_events(
    app: Arc<App>,
    session: Session,
    filter: LogFilter,
    cursor: Option<i64>,
) -> impl Stream<Item = Result<Event, Infallible>> {
    let mut ticks = interval(LOG_STREAM_INTERVAL);
    ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let shutdown = app.shutdown.subscribe();
    stream::unfold(
        (ticks, shutdown, cursor),
        move |(mut ticks, mut shutdown, mut cursor)| {
            let (app, session, filter) = (Arc::clone(&app), session.clone(), filter.clone());
            async move {
                tokio::select! {
                    _ = ticks.tick() => {}
                    _ = shutdown.wait_for(|stop| *stop) => return None,
                }
                if !session.is_current(&app).await {
                    return None;
                }
                let empty = |cursor: Option<i64>| {
                    Event::default()
                        .id(cursor.unwrap_or_default().to_string())
                        .data(json!({"items": []}).to_string())
                };
                // Snapshot the newest id first, so the query below only ever
                // looks at rows that existed at the start of this tick, and
                // the cursor can move over the whole snapshot even when the
                // filter matches none of it.
                let max_id = match app.db.max_request_id().await {
                    Ok(max_id) => max_id,
                    Err(error) => {
                        tracing::warn!(
                            "log stream could not read the newest request id: {error:#}"
                        );
                        return Some((Ok(empty(cursor)), (ticks, shutdown, cursor)));
                    }
                };
                let Some(max_id) = max_id else {
                    return Some((Ok(empty(cursor)), (ticks, shutdown, cursor)));
                };
                if cursor.is_some_and(|cursor| max_id <= cursor) {
                    return Some((Ok(empty(cursor)), (ticks, shutdown, cursor)));
                }
                let mut filter = filter;
                filter.before = None;
                filter.after = cursor;
                // One bounded page, oldest first. A backlog larger than a page
                // is sent over several ticks, never held in memory all at once.
                let items = match app.db.requests_after(&filter, Some(max_id), MAX_PAGE).await {
                    Ok(items) => items,
                    Err(error) => {
                        // Discard the batch and keep the old cursor, so the
                        // entries are fetched again on the next tick.
                        tracing::warn!("log stream could not read new requests: {error:#}");
                        return Some((Ok(empty(cursor)), (ticks, shutdown, cursor)));
                    }
                };
                if items.len() == usize::try_from(MAX_PAGE).unwrap_or(usize::MAX) {
                    // A full page may leave matching rows between its last
                    // entry and `max_id`; only what was sent is covered.
                    if let Some(newest) = items.last() {
                        cursor = Some(newest.id);
                    }
                } else {
                    // Fewer than a page means the whole range up to `max_id`
                    // was scanned, including rows the filter excluded.
                    cursor = Some(max_id);
                }
                let event = Event::default()
                    .id(cursor.unwrap_or_default().to_string())
                    .data(json!({"items": items}).to_string());
                Some((Ok(event), (ticks, shutdown, cursor)))
            }
        },
    )
}

#[derive(Deserialize)]
pub struct EventQuery {
    backend: Option<String>,
    limit: Option<u32>,
}

/// When backends went down and came back, newest first.
pub async fn backend_events(
    State(app): State<Arc<App>>,
    Query(query): Query<EventQuery>,
) -> Result<Json<Value>, AdminError> {
    let limit = query.limit.unwrap_or(100).clamp(1, MAX_PAGE);
    let items = app
        .db
        .backend_events(query.backend.as_deref(), limit)
        .await?;
    Ok(Json(json!({"items": items})))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn resolve(from: Option<i64>, to: Option<i64>, step: Option<i64>) -> Option<(i64, i64, i64)> {
        // Half past minute 1000.
        let now = 1000 * MINUTE_MS + 30_000;
        let query = PeriodQuery {
            from: from.map(|m| m * MINUTE_MS + 7),
            to: to.map(|m| m * MINUTE_MS + 7),
            step,
        };
        let period = query.resolve(now).ok()?;
        let minutes = |ms| ms / MINUTE_MS;
        Some((
            minutes(period.from),
            minutes(period.to),
            minutes(period.step),
        ))
    }

    #[test]
    fn a_period_has_whole_minutes_and_a_fitting_step() {
        assert_eq!(resolve(None, None, None), Some((940, 1000, 1)));
        assert_eq!(resolve(Some(0), None, None), Some((0, 1000, 5)));
        assert_eq!(
            resolve(Some(10), Some(5000), Some(HOUR_MS)),
            Some((10, 1000, 60))
        );
        assert_eq!(resolve(Some(-50), Some(20), None), Some((0, 20, 1)));
        for (from, to, step) in [
            (Some(20), Some(20), None),
            (Some(1000), None, None),
            (None, None, Some(0)),
            (None, None, Some(90_000)),
        ] {
            assert_eq!(resolve(from, to, step), None);
        }
        let long = PeriodQuery {
            from: Some(0),
            step: Some(MINUTE_MS),
            ..PeriodQuery::default()
        };
        assert!(long.resolve(5000 * MINUTE_MS).is_err());
    }

    #[test]
    fn a_minute_counts_only_after_it_was_saved() {
        let to = |now| PeriodQuery::default().resolve(now).unwrap().to / MINUTE_MS;
        assert_eq!(to(1000 * MINUTE_MS + 1000), 999);
        assert_eq!(to(1000 * MINUTE_MS + 5000), 1000);
    }
}
