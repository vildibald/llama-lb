//! What happened before.

use std::sync::Arc;

use axum::{
    Json,
    extract::{Query, State},
};
use serde::Deserialize;
use serde_json::{Value, json};

use super::AdminError;
use crate::{
    db::{LogFilter, MINUTE_MS, Period, minute_of, now_ms},
    state::App,
};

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
    limit: Option<u32>,
}

/// One page of the log. `next` is the `before` of the page after it.
pub async fn logs(
    State(app): State<Arc<App>>,
    Query(query): Query<LogQuery>,
) -> Result<Json<Value>, AdminError> {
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
    let filter = LogFilter {
        key: query.key,
        target: query.target,
        model: query.model,
        route: query.route,
        status,
        from: query.from,
        to: query.to,
        before: query.before,
    };
    let limit = query.limit.unwrap_or(100).clamp(1, MAX_PAGE);
    // One more tells whether there is another page.
    let mut items = app.db.requests(&filter, limit + 1).await?;
    let page = usize::try_from(limit).unwrap_or(usize::MAX);
    let has_more = items.len() > page;
    items.truncate(page);
    let next = items.last().filter(|_| has_more).map(|entry| entry.id);
    Ok(Json(json!({"items": items, "next": next})))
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
