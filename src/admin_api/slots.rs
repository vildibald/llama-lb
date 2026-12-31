//! Which API key uses how many slots.

use std::{collections::HashMap, sync::Arc};

use axum::{
    Json,
    extract::{Query, State},
};
use serde::Serialize;
use serde_json::{Value, json};

use super::{AdminError, history::PeriodQuery};
use crate::{
    api::SlotUsageQuery,
    db::{MINUTE_MS, Period, SlotFilter, SlotUsage, now_ms},
    live::Snapshot,
    state::App,
};

/// Slots in use right now, per key, backend and serving model.
pub fn holders(snapshot: &Snapshot) -> Vec<Value> {
    let names: HashMap<_, _> = snapshot
        .config()
        .api_keys
        .iter()
        .map(|key| (key.id.as_str(), key.name.as_str()))
        .collect();
    let live = snapshot.pools().usage.live();
    live.iter()
        .map(|(holder, slots)| {
            let id = holder.api_key_id.as_str();
            json!({
                "api_key_id": id,
                "name": names.get(id).unwrap_or(&id),
                "backend_id": holder.backend_id,
                "model": holder.model,
                "slots": slots,
            })
        })
        .collect()
}

/// One entry per slot in use, oldest first, with the numbers known so far (`null`
/// when they are not known yet).
pub fn slot_prompts(snapshot: &Snapshot) -> Vec<Value> {
    let names: HashMap<_, _> = snapshot
        .config()
        .api_keys
        .iter()
        .map(|key| (key.id.as_str(), key.name.as_str()))
        .collect();
    snapshot
        .pools()
        .usage
        .live_slots()
        .into_iter()
        .map(|slot| {
            let id = slot.holder.api_key_id.as_str();
            let mut entry = json!(slot.numbers);
            entry["api_key_id"] = json!(id);
            entry["name"] = json!(names.get(id).unwrap_or(&id));
            entry["backend_id"] = json!(slot.holder.backend_id);
            entry["model"] = json!(slot.holder.model);
            entry["started_at"] = json!(slot.started_at);
            entry
        })
        .collect()
}

pub fn live(State(app): State<Arc<App>>) -> Json<Value> {
    let snapshot = app.live.snapshot();
    let backends: Vec<_> = snapshot
        .backends()
        .map(|(backend, pool)| {
            let (slots, in_flight) = (pool.capacity(), pool.in_flight());
            json!({
                "id": backend.id,
                "display_name": backend.display_name,
                "model": backend.model,
                "enabled": backend.enabled,
                "slots": slots,
                "in_flight": in_flight,
                "free": slots.saturating_sub(in_flight),
            })
        })
        .collect();
    Json(json!({
        "holders": holders(&snapshot),
        "slot_prompts": slot_prompts(&snapshot),
        "backends": backends,
    }))
}

/// The usage of one key on one backend for one model.
#[derive(Debug, PartialEq, Serialize)]
struct Series {
    api_key_id: String,
    backend_id: String,
    model: String,
    /// Over the whole period, idle time included.
    avg_slots: f64,
    peak: i64,
    slot_hours: f64,
    requests: i64,
    points: Vec<Point>,
}

/// One step. Steps without any use are left out.
#[derive(Debug, PartialEq, Serialize)]
struct Point {
    ts: i64,
    avg_slots: f64,
    peak: i64,
    requests: i64,
}

pub async fn history(
    State(app): State<Arc<App>>,
    Query(query): Query<SlotUsageQuery>,
) -> Result<Json<Value>, AdminError> {
    let period = PeriodQuery::new(query.from, query.to, query.step).resolve(now_ms())?;
    let filter = SlotFilter {
        key: query.key,
        backend: query.backend,
        model: query.model,
    };
    let rows = app.db.slot_usage(period, &filter).await?;
    let items = series(period, rows);

    // Keys that were deleted keep their history, and their name if it is still known.
    let stored = app.db.stored_config().await?;
    let snapshot = app.live.snapshot();
    let mut keys: HashMap<_, _> = items
        .iter()
        .map(|item| {
            (
                item.api_key_id.as_str(),
                json!({"name": item.api_key_id, "deleted": true}),
            )
        })
        .collect();
    for row in &stored.api_keys {
        if let (Some(key), Some(name)) = (keys.get_mut(row.id.as_str()), row.patch.get("name")) {
            key["name"] = name.clone();
        }
    }
    for key in &snapshot.config().api_keys {
        if let Some(known) = keys.get_mut(key.id.as_str()) {
            *known = json!({"name": key.name, "deleted": false});
        }
    }
    Ok(Json(
        json!({"period": period, "items": items, "keys": keys}),
    ))
}

/// Groups rows that are sorted by key, backend and model.
fn series(period: Period, rows: Vec<SlotUsage>) -> Vec<Series> {
    let minutes = |from, to| f64::from(u32::try_from((to - from) / MINUTE_MS).unwrap_or(u32::MAX));
    let total = minutes(period.from, period.to);
    let mut all: Vec<Series> = Vec::new();
    for row in rows {
        let is_same = |last: &Series| {
            (&last.api_key_id, &last.backend_id, &last.model)
                == (&row.api_key_id, &row.backend_id, &row.model)
        };
        if !all.last().is_some_and(is_same) {
            all.push(Series {
                api_key_id: row.api_key_id,
                backend_id: row.backend_id,
                model: row.model,
                avg_slots: 0.0,
                peak: 0,
                slot_hours: 0.0,
                requests: 0,
                points: Vec::new(),
            });
        }
        let Some(series) = all.last_mut() else {
            continue;
        };
        series.avg_slots += row.slot_minutes / total;
        series.peak = series.peak.max(row.peak);
        series.slot_hours += row.slot_minutes / 60.0;
        series.requests += row.requests;
        // The last step ends with the period.
        let end = (row.ts + period.step).min(period.to);
        series.points.push(Point {
            ts: row.ts,
            avg_slots: row.slot_minutes / minutes(row.ts, end),
            peak: row.peak,
            requests: row.requests,
        });
    }
    all
}
