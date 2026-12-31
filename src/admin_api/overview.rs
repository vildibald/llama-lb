//! What is going on right now.

use std::{convert::Infallible, sync::Arc, time::Duration};

use axum::{
    Extension, Json,
    extract::State,
    response::{
        IntoResponse, Response,
        sse::{Event, Sse},
    },
};
use futures::{Stream, stream};
use serde_json::{Value, json};
use tokio::time::{MissedTickBehavior, interval};

use super::{session::Session, slots};
use crate::{
    db::{MINUTE_MS, now_ms},
    state::App,
};

const EVENT_INTERVAL: Duration = Duration::from_secs(2);
/// The live speeds cover this time.
const LIVE_MS: i64 = 5 * MINUTE_MS;

pub fn get(State(app): State<Arc<App>>) -> Json<Value> {
    Json(overview(&app))
}

fn overview(app: &App) -> Value {
    let snapshot = app.live.snapshot();
    let now = now_ms();
    let backends: Vec<_> = snapshot
        .backends()
        .map(|(backend, pool)| {
            let models = &snapshot.config().models;
            let model = models.iter().find(|model| model.name == backend.model);
            json!({
                "id": backend.id,
                "display_name": backend.display_name,
                "model": backend.model,
                "model_display_name": model.and_then(|model| model.display_name.as_ref()),
                "enabled": backend.enabled,
                "model_enabled": snapshot.model_named(&backend.model).is_some(),
                // Without it, there is nothing to count in tokens.
                "text": backend.formats().any(|api| !api.is_media()),
                "slots": pool.capacity(),
                "in_flight": pool.in_flight(),
                "health": pool.health.get(),
                "speeds": app.metrics.speeds(&backend.id, now - LIVE_MS),
            })
        })
        .collect();
    let accounts = snapshot.config().openrouter.accounts.iter();
    let openrouter: Vec<_> = accounts
        .map(|account| {
            let target = format!("openrouter:{}", account.id);
            let speeds = app.metrics.speeds(&target, now - LIVE_MS);
            json!({"id": account.id, "target": target, "speeds": speeds})
        })
        .collect();
    json!({
        "ts": now,
        "backends": backends,
        "openrouter": openrouter,
        "traffic": app.metrics.traffic(now),
        "aggregate": app.metrics.speeds_all(now - LIVE_MS),
        "holders": slots::holders(&snapshot),
        "slot_prompts": slots::slot_prompts(&snapshot),
    })
}

/// Sends the overview now and every two seconds.
pub fn events(State(app): State<Arc<App>>, Extension(session): Extension<Session>) -> Response {
    // nginx would otherwise collect the events before it passes them on.
    let headers = [("x-accel-buffering", "no")];
    (headers, Sse::new(event_stream(app, session))).into_response()
}

fn event_stream(app: Arc<App>, session: Session) -> impl Stream<Item = Result<Event, Infallible>> {
    let mut ticks = interval(EVENT_INTERVAL);
    ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let shutdown = app.shutdown.subscribe();
    stream::unfold((ticks, shutdown), move |(mut ticks, mut shutdown)| {
        let (app, session) = (Arc::clone(&app), session.clone());
        async move {
            tokio::select! {
                _ = ticks.tick() => {}
                _ = shutdown.wait_for(|stop| *stop) => return None,
            }
            // Logging out also ends what is already running.
            if !session.is_current(&app).await {
                return None;
            }
            let event = Event::default().data(overview(&app).to_string());
            Some((Ok(event), (ticks, shutdown)))
        }
    })
}
