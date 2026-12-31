//! The page for holders of an API key: how busy the models are, and how fast their own requests ran.
//!
//! Nothing here may tell who else uses the models or which backends there are.

use std::{collections::BTreeMap, net::SocketAddr, sync::Arc};

use axum::{
    Extension, Json, Router,
    extract::{ConnectInfo, Path, Query, Request, State},
    http::{HeaderMap, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::get,
};
use serde::Serialize;
use serde_json::{Value, json};

use crate::{
    admin_api::{AdminError, PeriodQuery},
    api::{KeyPerformanceQuery, Server, Usage, usage_routes},
    auth::{basic, limit::client_ip},
    db::{MINUTE_MS, OwnRequest, Period, RequestsOf, Stats, now_ms},
    live::Snapshot,
    state::{App, Caller},
    ui,
};

const DAY_MS: i64 = 24 * 60 * MINUTE_MS;

pub fn routes(app: &Arc<App>) -> Router<Arc<App>> {
    Router::new()
        .route(
            "/usage/",
            get(|headers: HeaderMap| async move { ui::file("usage.html", &headers) }),
        )
        .route(
            "/usage/{*path}",
            get(|Path(path): Path<String>, headers: HeaderMap| async move {
                ui::file(&path, &headers)
            }),
        )
        .merge(usage_routes::<Server>())
        .layer(middleware::from_fn_with_state(
            Arc::clone(app),
            require_key,
        ))
}

// Some answers need no waiting, but the stubs are async.
#[allow(clippy::unused_async_trait_impl)]
impl Usage for Server {
    type Context = Extension<Arc<Caller>>;

    async fn key_models(_: State<Arc<App>>, holder: Self::Context) -> Response {
        models(holder).into_response()
    }

    async fn key_performance(
        app: State<Arc<App>>,
        holder: Self::Context,
        query: Query<KeyPerformanceQuery>,
    ) -> Response {
        performance(app, holder, query).await.into_response()
    }
}

/// HTTP Basic auth with the API key as the password and any username.
async fn require_key(
    State(app): State<Arc<App>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    mut request: Request,
    next: Next,
) -> Response {
    let snapshot = app.live.snapshot();
    let trusted = &snapshot.config().server.trusted_proxies;
    let client = client_ip(peer, request.headers(), trusted);
    let too_many = || {
        AdminError::new(
            StatusCode::TOO_MANY_REQUESTS,
            "too many wrong API keys, try again in 15 minutes",
        )
    };
    if app.key_logins.is_blocked(client) {
        return too_many().into_response();
    }
    let password = password(request.headers());
    let holder = password.as_deref().and_then(|key| app.key_holder(key));
    let Some(holder) = holder else {
        // A browser asks without a password first, which is not a wrong one.
        if password.is_some_and(|password| !password.is_empty())
            && !app.key_logins.try_attempt(client)
        {
            return too_many().into_response();
        }
        let challenge = "Basic realm=\"llama-lb: API key as password\", charset=\"UTF-8\"";
        let error = AdminError::new(StatusCode::UNAUTHORIZED, "the password must be an API key");
        return ([(header::WWW_AUTHENTICATE, challenge)], error).into_response();
    };
    request.extensions_mut().insert(Arc::new(holder));
    next.run(request).await
}

fn password(headers: &HeaderMap) -> Option<String> {
    basic(headers).map(|(_, password)| password)
}

/// Slots of every model, also of those the key may not use.
fn models(Extension(holder): Extension<Arc<Caller>>) -> Json<Value> {
    let Caller { snapshot, key } = &*holder;
    Json(models_report(snapshot, &key.name, |model| {
        key.allows(model)
    }))
}

/// `name` is of whoever asks, and `allows` tells which models they may use.
pub fn models_report(snapshot: &Snapshot, name: &str, allows: impl Fn(&str) -> bool) -> Value {
    let models: Vec<_> = snapshot
        .enabled_models()
        .map(|model| {
            // All enabled backends: leaving out the ones that are down would tell about them.
            let (slots, in_use) = snapshot
                .backends()
                .filter(|(backend, _)| backend.enabled && backend.model == model.name)
                .fold((0, 0), |(slots, in_use), (_, pool)| {
                    (slots + pool.capacity(), in_use + pool.in_flight())
                });
            json!({
                "name": model.name,
                "display_name": model.display_name,
                "allowed": allows(&model.name),
                "slots": slots,
                "in_use": in_use,
            })
        })
        .collect();
    json!({
        "key": name,
        "models": models,
        "days": snapshot.config().retention.request_log_days,
    })
}

/// Speeds of one model during one step, with the names the admin API uses.
#[derive(Debug, Serialize)]
struct Point {
    model: String,
    openrouter: bool,
    ts: i64,
    requests: usize,
    prefill_count: i64,
    prefill_avg: Option<f64>,
    prefill_p50: Option<f64>,
    tg_count: i64,
    tg_avg: Option<f64>,
    tg_p50: Option<f64>,
    ttft_p50: Option<f64>,
    prompt_tokens: i64,
    completion_tokens: i64,
}

/// Only from the holder's own requests.
async fn performance(
    State(app): State<Arc<App>>,
    Extension(holder): Extension<Arc<Caller>>,
    Query(query): Query<KeyPerformanceQuery>,
) -> Result<Json<Value>, AdminError> {
    let of = RequestsOf::Key(&holder.key.id);
    let period = PeriodQuery::new(query.from, query.to, query.step);
    Ok(Json(performance_report(&app, of, period).await?))
}

pub async fn performance_report(
    app: &App,
    of: RequestsOf<'_>,
    period: PeriodQuery,
) -> Result<Value, AdminError> {
    let now = now_ms();
    // There is nothing before that.
    let days = app.live.snapshot().config().retention.request_log_days;
    let period = period.since(now - i64::from(days) * DAY_MS).resolve(now)?;
    let requests = app.db.own_requests(of, period.from, period.to).await?;
    Ok(json!({"period": period, "points": points(period, &requests)}))
}

fn points(period: Period, requests: &[OwnRequest]) -> Vec<Point> {
    let mut groups: BTreeMap<_, Vec<&OwnRequest>> = BTreeMap::new();
    for request in requests {
        let step = (request.finished_at - period.from) / period.step;
        let key = (step, &request.model, request.is_openrouter);
        groups.entry(key).or_default().push(request);
    }
    groups
        .into_iter()
        .map(|((step, model, openrouter), group)| {
            let prefill = Stats::of(group.iter().filter_map(|r| r.prefill_tps));
            let tg = Stats::of(group.iter().filter_map(|r| r.tg_tps));
            Point {
                model: model.clone(),
                openrouter,
                ts: period.from + step * period.step,
                requests: group.len(),
                prefill_count: prefill.count,
                prefill_avg: prefill.avg,
                prefill_p50: prefill.p50,
                tg_count: tg.count,
                tg_avg: tg.avg,
                tg_p50: tg.p50,
                ttft_p50: Stats::of(group.iter().filter_map(|r| r.ttft_ms)).p50,
                prompt_tokens: group.iter().filter_map(|r| r.prompt_tokens).sum(),
                completion_tokens: group.iter().filter_map(|r| r.completion_tokens).sum(),
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        auth::api_key,
        config::ApiKey,
        db::{minute_of, testing::record},
        router::RouteKind,
        testing::{KEY, Mock, TestServer, chat},
    };

    const OTHER: &str = "other";

    /// The fixture with a second key, which has a name that is easy to find.
    async fn server(url: Option<String>) -> TestServer {
        TestServer::start(|c| {
            let other = ApiKey {
                id: "phone-id".into(),
                name: "Phone-name".into(),
                key_sha256: api_key::hash(OTHER),
                ..c.api_keys[0].clone()
            };
            c.api_keys.push(other);
            if let Some(url) = url {
                for backend in &mut c.backends {
                    backend.base_url.clone_from(&url);
                }
            }
        })
        .await
    }

    async fn get(server: &TestServer, path: &str, user: &str, key: &str) -> reqwest::Response {
        let request = server
            .http
            .get(server.url(path))
            .basic_auth(user, Some(key));
        request.send().await.unwrap()
    }

    #[tokio::test]
    async fn the_password_is_the_api_key_and_the_username_does_not_matter() {
        let server = server(None).await;
        for path in [
            "/usage/",
            "/usage/icon.svg",
            "/usage/api/models",
            "/usage/api/performance",
        ] {
            for user in ["", "anyone"] {
                assert_eq!(get(&server, path, user, KEY).await.status(), 200, "{path}");
            }
            let anonymous = server.http.get(server.url(path)).send().await.unwrap();
            assert_eq!(anonymous.status(), 401, "{path}");
            let challenge = anonymous.headers()["www-authenticate"].to_str().unwrap();
            assert!(challenge.starts_with("Basic "));
        }
        assert_eq!(get(&server, "/usage", "", KEY).await.status(), 200);
        // As a username, or as a bearer token, the key does not count.
        assert_eq!(get(&server, "/usage/", KEY, "").await.status(), 401);
        assert_eq!(server.get("/usage/").await.status(), 401);
        // And it opens nothing else.
        for path in ["me", "overview", "keys", "slot-usage"] {
            let response = get(&server, &format!("/admin/api/{path}"), "", KEY).await;
            assert_eq!(response.status(), 401, "{path}");
        }
    }

    #[tokio::test]
    async fn a_disabled_or_deleted_key_is_refused_at_once() {
        let server = server(None).await;
        let live = &server.app.live;
        assert_eq!(get(&server, "/usage/", "", OTHER).await.status(), 200);
        crate::keys::revoke(live, "phone-id").await.unwrap();
        assert_eq!(get(&server, "/usage/", "", OTHER).await.status(), 401);
        crate::keys::delete(live, None, "laptop").await.unwrap();
        assert_eq!(get(&server, "/usage/", "", KEY).await.status(), 401);
    }

    #[tokio::test]
    async fn wrong_keys_block_the_address_but_a_missing_one_does_not() {
        let server = server(None).await;
        for _ in 0..10 {
            let anonymous = server.http.get(server.url("/usage/")).send().await.unwrap();
            assert_eq!(anonymous.status(), 401);
        }
        for _ in 0..5 {
            assert_eq!(get(&server, "/usage/", "", "wrong").await.status(), 401);
        }
        assert_eq!(get(&server, "/usage/", "", "wrong").await.status(), 429);
        assert_eq!(get(&server, "/usage/", "", KEY).await.status(), 429);
        // The client API is not affected.
        assert_eq!(server.get("/v1/models").await.status(), 200);
    }

    #[tokio::test]
    async fn tells_nothing_about_other_keys_or_the_backends() {
        let mock = Mock::start().await;
        mock.hold(true);
        let url = mock.url();
        let server = server(Some(url.clone())).await;
        let mut running = Vec::new();
        for (key, model) in [
            (KEY, "model-a"),
            (OTHER, "model-a"),
            (OTHER, "model-a"),
            (OTHER, "model-b"),
        ] {
            let request = server
                .http
                .post(server.url("/v1/messages"))
                .bearer_auth(key);
            running.push(request.json(&chat(model, true)).send().await.unwrap());
        }
        let start = minute_of(now_ms()) - 10 * MINUTE_MS;
        let mut own = record(start, Some("a1"), Some(100.0));
        let mut own_remote = record(start + 1, Some("openrouter:personal"), None);
        own_remote.route = Some(RouteKind::OpenRouter);
        let mut foreign = record(start + 2, Some("a2"), Some(777.0));
        foreign.api_key_id = "phone-id".into();
        let mut failed = record(start + 3, Some("a2"), Some(888.0));
        failed.status = 502;
        own.sample.tg_tps = Some(30.0);
        let records = [own.clone(), own, own_remote, foreign, failed];
        server.app.db.add_requests(&records).await.unwrap();

        let models = get(&server, "/usage/api/models", "", KEY)
            .await
            .text()
            .await
            .unwrap();
        let path = format!("/usage/api/performance?from={start}");
        let performance = get(&server, &path, "", KEY).await.text().await.unwrap();
        let all = format!("{models}{performance}");
        for secret in [
            "phone",
            "Phone",
            "\"a1\"",
            "\"a2\"",
            "\"b1\"",
            "personal",
            "127.0.0.1",
            // Not only the digits, which the time can have too.
            "777.0",
            "888.0",
            "backend",
            "health",
        ] {
            assert!(!all.contains(secret), "{secret} in {all}");
        }

        // The sums of everyone, without a split.
        let models: Value = serde_json::from_str(&models).unwrap();
        assert_eq!(
            models["models"],
            json!([
                {"name": "model-a", "display_name": null, "allowed": true, "slots": 6, "in_use": 3},
                {"name": "model-b", "display_name": null, "allowed": true, "slots": 4, "in_use": 1},
            ])
        );
        let performance: Value = serde_json::from_str(&performance).unwrap();
        let points = performance["points"].as_array().unwrap();
        assert_eq!(points.len(), 2);
        assert_eq!(
            (&points[0]["requests"], &points[0]["openrouter"]),
            (&json!(2), &json!(false))
        );
        assert_eq!(
            (&points[0]["prefill_avg"], &points[0]["tg_p50"]),
            (&json!(100.0), &json!(30.0))
        );
        assert_eq!(
            (&points[1]["requests"], &points[1]["openrouter"]),
            (&json!(1), &json!(true))
        );
        drop(running);
    }

    #[tokio::test]
    async fn the_period_is_limited_by_the_log_and_looking_is_no_use_of_the_key() {
        let server = server(None).await;
        let response = get(&server, "/usage/api/performance?from=0", "", KEY).await;
        let body: Value = response.json().await.unwrap();
        let days = (now_ms() - body["period"]["from"].as_i64().unwrap()) / DAY_MS;
        assert!((14..=15).contains(&days), "{days}");
        let stored = server.app.db.stored_config().await.unwrap();
        assert!(stored.api_keys.iter().all(|key| key.last_used_at.is_none()));
    }
}
