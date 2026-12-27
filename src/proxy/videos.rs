//! Video generation. The backend answers at once and renders for minutes, so a job is followed by
//! [`jobs`] and belongs to the API key that started it.

use std::sync::Arc;

use axum::{
    Json,
    body::{Body, to_bytes},
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};
use reqwest::Method;
use serde_json::{Value, json};
use tokio::sync::watch;

use super::{
    comfyui::openai as workflows,
    forward::{Endpoint, head, shutdown_error},
    list_json,
    media::{self, Client, MediaBody},
};
use crate::{
    api::{DownloadVideoQuery, ListVideosQuery},
    config::{Api, Scope},
    db::{JobPage, MediaJob, VIDEO, now_ms},
    error::ApiError,
    jobs,
    metrics::Recording,
    router::{EndpointKind, RouteKind},
    state::{App, Caller},
};

pub const ENDPOINT: Endpoint = Endpoint {
    path: "/v1/videos",
    api: Api::Videos,
    kind: EndpointKind::Videos,
    takes_slot: true,
};
/// A description of a job is much smaller.
const MAX_JOB: usize = 1 << 20;
const MAX_PAGE: u32 = 100;

fn answer(result: Result<Response, ApiError>) -> Response {
    result.unwrap_or_else(|error| error.response(Api::Videos))
}

pub async fn create(State(app): State<Arc<App>>, headers: HeaderMap, body: Body) -> Response {
    if *app.shutdown.borrow() {
        return shutdown_error().response(Api::Videos);
    }
    let result = async {
        let caller = app.authenticate(&headers, &[Scope::Videos])?;
        let body = MediaBody::read(&caller, &headers, body).await?;
        submit(&app, caller, headers, body).await
    };
    answer(result.await)
}

/// Starts a video, and follows it until its end.
pub async fn submit(
    app: &Arc<App>,
    caller: Caller,
    headers: HeaderMap,
    body: MediaBody,
) -> Result<Response, ApiError> {
    // Dropped together with this future when the client leaves.
    let (_connected, client) = watch::channel(());
    // Once the request is on its way, the job has to be noted even if the client is gone, or
    // nobody could cancel it and its slot would be free too early.
    let task = tokio::spawn(start(Arc::clone(app), caller, headers, body, client));
    task.await.unwrap_or_else(|error| {
        tracing::error!("starting a video: {error}");
        Err(ApiError::Unavailable(
            "the video could not be started".into(),
        ))
    })
}

async fn start(
    app: Arc<App>,
    caller: Caller,
    headers: HeaderMap,
    body: MediaBody,
    client: Client,
) -> Result<Response, ApiError> {
    let mut recording = Recording::new(&app.metrics, &caller.key.id, ENDPOINT.api);
    let requested = body.text("model").unwrap_or_default().to_owned();
    recording.requested_model(&requested);
    let connected = client.clone();
    let sent = media::generate(
        &app,
        &caller,
        ENDPOINT,
        &headers,
        body,
        &mut recording,
        Some(client),
    );
    let (upstream, slot, backend) = match sent.await {
        Ok(sent) => sent,
        Err(error) => {
            if connected.has_changed().is_err() {
                // Unfinished, it is recorded as a client that left.
                drop(recording);
                return Err(error);
            }
            return Err(media::refused(recording, error));
        }
    };
    if !upstream.status().is_success() {
        return Ok(media::respond(upstream, slot, recording));
    }
    recording.record.status = upstream.status().as_u16();
    let mut response = head(
        &upstream,
        &backend.id,
        recording.record.route.unwrap_or(RouteKind::Primary),
    );
    // The name of the model changes the length.
    response.headers_mut().remove(header::CONTENT_LENGTH);
    let bytes = to_bytes(Body::from_stream(upstream.bytes_stream()), MAX_JOB).await;
    let state = bytes
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok());
    let id = state
        .as_ref()
        .and_then(|state| state["id"].as_str())
        .filter(|id| is_plain(id))
        .map(str::to_owned);
    let (Some(mut state), Some(id)) = (state, id) else {
        let error = ApiError::Unavailable("the backend did not answer with a video job".into());
        return Err(media::refused(recording, error));
    };
    state["model"] = requested.clone().into();
    let job = MediaJob {
        id,
        kind: VIDEO.to_owned(),
        api_key_id: caller.key.id,
        backend_id: backend.id,
        backend_base_url: backend.base_url,
        requested_model: requested,
        session: String::new(),
        job: state.into(),
        created_at: now_ms(),
        finished_at: None,
        engine: backend.engine.as_str().to_owned(),
    };
    if let Err(error) = app.db.add_media_job(&job).await {
        tracing::error!("{error:#}");
        // Nobody could ask for it.
        let _ = discard(&app, &job).await;
        let error = ApiError::Unavailable("the video job could not be saved".into());
        return Err(media::refused(recording, error));
    }
    *response.body_mut() = Body::from(job.job.0.to_string());
    jobs::track(&app, job, Some(slot), recording);
    Ok(response)
}

/// Where the backend of a video has it.
fn path_of(job: &MediaJob) -> String {
    let kind = if jobs::is_wan2gp(job) {
        "jobs"
    } else {
        "v1/videos"
    };
    format!("/{kind}/{}", job.id)
}

/// Whether an id can be put into a path as it is.
pub fn is_plain(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 200
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

fn database(error: &anyhow::Error) -> ApiError {
    tracing::error!("{error:#}");
    ApiError::Unavailable("the video jobs are temporarily unavailable".to_owned())
}

/// A job of the caller. Those of others do not exist for it.
async fn own_job(app: &App, headers: &HeaderMap, id: &str) -> Result<MediaJob, ApiError> {
    let caller = app.authenticate(headers, &[Scope::Videos])?;
    job_of(app, &caller.key.id, id).await
}

pub async fn job_of(app: &App, api_key_id: &str, id: &str) -> Result<MediaJob, ApiError> {
    app.db
        .media_job(api_key_id, VIDEO, id)
        .await
        .map_err(|error| database(&error))?
        .ok_or_else(|| ApiError::VideoNotFound(id.to_owned()))
}

/// The newest state known.
pub async fn state(app: &App, job: MediaJob) -> Result<Value, ApiError> {
    if let Some(state) = app.jobs.latest(&job.id) {
        return Ok(state);
    }
    if jobs::has_ended(&job.job.0) {
        return Ok(job.job.0);
    }
    // It ended after `job` was read. The end is saved before a job is no longer followed.
    let saved = app.db.media_job(&job.api_key_id, &job.kind, &job.id).await;
    let saved = saved.map_err(|error| database(&error))?;
    Ok(saved.unwrap_or(job).job.0)
}

pub async fn show(
    State(app): State<Arc<App>>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Response {
    let found = async {
        let job = own_job(&app, &headers, &id).await?;
        Ok(Json(state(&app, job).await?).into_response())
    };
    answer(found.await)
}

pub async fn list(
    State(app): State<Arc<App>>,
    Query(query): Query<ListVideosQuery>,
    headers: HeaderMap,
) -> Response {
    answer(page(&app, &query, &headers).await)
}

async fn page(
    app: &App,
    query: &ListVideosQuery,
    headers: &HeaderMap,
) -> Result<Response, ApiError> {
    let limit = query.limit.unwrap_or(20);
    if !(1..=MAX_PAGE).contains(&limit) {
        return Err(ApiError::BadRequest(format!(
            "\"limit\" must be between 1 and {MAX_PAGE}"
        )));
    }
    let oldest_first = match query.order.as_deref() {
        None | Some("desc") => false,
        Some("asc") => true,
        Some(_) => {
            return Err(ApiError::BadRequest(
                "\"order\" must be asc or desc".to_owned(),
            ));
        }
    };
    let key = if let Some(after) = &query.after {
        own_job(app, headers, after).await?.api_key_id
    } else {
        app.authenticate(headers, &[Scope::Videos])?.key.id
    };
    let page = JobPage {
        after: query.after.as_deref(),
        oldest_first,
        // One more shows whether there is another page.
        limit: limit + 1,
    };
    let mut found = app
        .db
        .media_jobs(&key, VIDEO, page)
        .await
        .map_err(|error| database(&error))?;
    let has_more = found.len() > limit as usize;
    found.truncate(limit as usize);
    let ids: Vec<_> = found.iter().map(|job| job.id.clone()).collect();
    let mut data = Vec::with_capacity(found.len());
    for job in found {
        data.push(state(app, job).await?);
    }
    Ok(Json(list_json(&data, &ids, has_more)).into_response())
}

pub fn unreachable(error: reqwest::Error) -> ApiError {
    tracing::warn!("video job: {:#}", anyhow::Error::from(error.without_url()));
    ApiError::Unavailable("the backend of this video cannot be reached".to_owned())
}

pub async fn delete(
    State(app): State<Arc<App>>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Response {
    let result = async {
        let job = own_job(&app, &headers, &id).await?;
        remove(&app, &job).await
    };
    answer(result.await)
}

/// Lets the backend stop a job and forget it.
async fn discard(app: &App, job: &MediaJob) -> reqwest::Result<reqwest::Response> {
    if jobs::is_comfyui(job) {
        return workflows::discard(app, job).await;
    }
    let request = jobs::upstream(app, job, Method::DELETE, &path_of(job));
    request.send().await
}

/// Cancels a running job, or deletes a finished video.
pub async fn remove(app: &App, job: &MediaJob) -> Result<Response, ApiError> {
    let id = &job.id;
    let upstream = discard(app, job).await.map_err(unreachable)?;
    // The backend forgets finished videos by itself.
    if !upstream.status().is_success() && upstream.status() != StatusCode::NOT_FOUND {
        return passed_on(upstream, job);
    }
    app.db
        .delete_media_job(id)
        .await
        .map_err(|error| database(&error))?;
    app.jobs.stop(id);
    Ok(Json(json!({"id": id, "object": "video.deleted", "deleted": true})).into_response())
}

pub async fn content(
    State(app): State<Arc<App>>,
    Path(id): Path<String>,
    Query(query): Query<DownloadVideoQuery>,
    headers: HeaderMap,
) -> Response {
    let result = async {
        let job = own_job(&app, &headers, &id).await?;
        download(&app, &job, query.variant.as_deref()).await
    };
    answer(result.await)
}

/// The file of a video, or a variant such as its thumbnail.
pub async fn download(
    app: &App,
    job: &MediaJob,
    variant: Option<&str>,
) -> Result<Response, ApiError> {
    if jobs::is_comfyui(job) {
        return workflows::download(app, job, variant).await;
    }
    let is_wan2gp = jobs::is_wan2gp(job);
    let file = if is_wan2gp { "files/0" } else { "content" };
    let path = format!("{}/{file}", path_of(job));
    // The name of the video itself.
    let variant = variant.filter(|variant| !is_wan2gp || *variant != "video");
    let mut request = jobs::upstream(app, job, Method::GET, &path);
    if let Some(variant) = variant {
        request = request.query(&[("variant", variant)]);
    }
    let upstream = request.send().await.map_err(unreachable)?;
    passed_on(upstream, job)
}

pub fn passed_on(upstream: reqwest::Response, job: &MediaJob) -> Result<Response, ApiError> {
    if upstream.status() == StatusCode::UNAUTHORIZED {
        // The key in the config is wrong, not that of the client.
        tracing::warn!(to = job.backend_id, "video job: the key was refused");
        let message = "the backend of this video cannot be reached";
        return Err(ApiError::Unavailable(message.to_owned()));
    }
    let mut response = head(&upstream, &job.backend_id, RouteKind::Primary);
    *response.body_mut() = Body::from_stream(upstream.bytes_stream());
    Ok(response)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::{
        auth::api_key,
        metrics::Record,
        testing::{KEY, Mock, TestServer, dead_url, eventually},
    };

    const OTHER: &str = "other";

    /// Only a1 makes videos, one at a time.
    async fn server(url: String) -> TestServer {
        TestServer::start(|c| {
            c.backends[0].base_url = url;
            c.backends[0].api = vec![Api::Videos];
            c.backends[0].slots = 1;
            c.backends[0].upstream_model = Some("upstream".into());
            let mut other = c.api_keys[0].clone();
            other.id = OTHER.into();
            other.key_sha256 = api_key::hash(OTHER);
            c.api_keys.push(other);
        })
        .await
    }

    async fn create(server: &TestServer) -> Value {
        let body = json!({"model": "default", "prompt": "waves"});
        let response = server.post("/v1/videos", &body).await;
        assert_eq!(response.status(), 200);
        response.json().await.unwrap()
    }

    async fn get(server: &TestServer, path: &str) -> Value {
        server.get(path).await.json().await.unwrap()
    }

    async fn delete(server: &TestServer, id: &Value, key: &str) -> StatusCode {
        let url = server.url(&format!("/v1/videos/{}", id.as_str().unwrap()));
        let request = server.http.delete(url).bearer_auth(key);
        request.send().await.unwrap().status()
    }

    async fn record(server: &TestServer) -> Record {
        eventually(|| !server.app.metrics.recent("a1").is_empty()).await;
        server.app.metrics.recent("a1").remove(0)
    }

    #[tokio::test]
    async fn a_video_holds_its_slot_until_it_is_done() {
        let mock = Mock::start().await;
        let server = server(mock.url()).await;
        let video = create(&server).await;
        assert_eq!(video["model"], "default");
        assert_eq!(mock.requests()[0].body["model"], "upstream");
        let path = format!("/v1/videos/{}", video["id"].as_str().unwrap());
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert_eq!(server.in_flight(), 1);
        assert_eq!(server.app.metrics.recent("a1").len(), 0);
        let body = json!({"model": "default", "prompt": "waves"});
        assert_eq!(server.post("/v1/videos", &body).await.status(), 429);
        assert_eq!(get(&server, &path).await["status"], "in_progress");

        mock.videos("completed");
        eventually(|| server.in_flight() == 0).await;
        let done = get(&server, &path).await;
        assert_eq!(
            (&done["status"], &done["model"]),
            (&json!("completed"), &json!("default"))
        );
        let record = record(&server).await;
        assert_eq!((record.api, record.status), (Api::Videos, 200));
        assert!(record.duration_ms >= 60, "{}", record.duration_ms);

        let content = server
            .get(&format!("{path}/content?variant=thumbnail"))
            .await;
        assert_eq!(content.headers()["content-type"], "video/mp4");
        let content = content.text().await.unwrap();
        assert!(content.ends_with("?variant=thumbnail"), "{content}");
    }

    #[tokio::test]
    async fn a_video_that_ends_while_it_is_looked_up_has_ended() {
        let mock = Mock::start().await;
        let server = server(mock.url()).await;
        let video = create(&server).await;
        let id = video["id"].as_str().unwrap();
        let unfinished = server.app.db.unfinished_media_jobs().await.unwrap();
        let job = unfinished.into_iter().find(|job| job.id == id).unwrap();
        mock.videos("completed");
        eventually(|| server.app.jobs.latest(id).is_none()).await;
        let state = state(&server.app, job).await.unwrap();
        assert_eq!(state["status"], "completed");
    }

    #[tokio::test]
    async fn a_failed_or_forgotten_video_gives_back_its_slot() {
        let mock = Mock::start().await;
        let server = server(mock.url()).await;
        for forget in [false, true] {
            let video = create(&server).await;
            if forget {
                mock.forget_videos();
            } else {
                mock.videos("failed");
            }
            eventually(|| server.in_flight() == 0).await;
            let path = format!("/v1/videos/{}", video["id"].as_str().unwrap());
            let video = get(&server, &path).await;
            assert_eq!(video["status"], "failed");
            assert_eq!(video["error"]["code"] == "backend_lost", forget);
        }
        assert_eq!(record(&server).await.status, 500);
    }

    #[tokio::test]
    async fn a_backend_that_stays_away_loses_its_videos() {
        let mock = Mock::start().await;
        let server = server(mock.url()).await;
        let video = create(&server).await;
        drop(mock);
        eventually(|| server.in_flight() == 0).await;
        let path = format!("/v1/videos/{}", video["id"].as_str().unwrap());
        assert_eq!(get(&server, &path).await["error"]["code"], "backend_lost");
    }

    #[tokio::test]
    async fn deleting_cancels_and_gives_back_the_slot() {
        let mock = Mock::start().await;
        let server = server(mock.url()).await;
        let video = create(&server).await;
        assert_eq!(delete(&server, &video["id"], KEY).await, 200);
        assert_eq!(mock.video_ids().len(), 0);
        eventually(|| server.in_flight() == 0).await;
        let record = record(&server).await;
        assert_eq!(record.status, 499);
        assert_eq!(record.error.as_deref(), Some("cancelled by the client"));
        assert_eq!(delete(&server, &video["id"], KEY).await, 404);

        // The backend has already forgotten this one.
        let video = create(&server).await;
        mock.videos("completed");
        eventually(|| server.in_flight() == 0).await;
        mock.forget_videos();
        assert_eq!(delete(&server, &video["id"], KEY).await, 200);
        assert_eq!(get(&server, "/v1/videos").await["data"], json!([]));
    }

    #[tokio::test]
    async fn other_keys_do_not_see_a_video() {
        let mock = Mock::start().await;
        let server = server(mock.url()).await;
        let video = create(&server).await;
        let path = format!("/v1/videos/{}", video["id"].as_str().unwrap());
        let other = async |path: &str| {
            let request = server.http.get(server.url(path)).bearer_auth(OTHER);
            request.send().await.unwrap()
        };
        assert_eq!(other(&path).await.status(), 404);
        assert_eq!(other(&format!("{path}/content")).await.status(), 404);
        assert_eq!(delete(&server, &video["id"], OTHER).await, 404);
        let list: Value = other("/v1/videos").await.json().await.unwrap();
        assert_eq!(list["data"], json!([]));
        let after = format!("/v1/videos?after={}", video["id"].as_str().unwrap());
        assert_eq!(other(&after).await.status(), 404);
        assert_eq!(mock.video_ids().len(), 1);
        assert_eq!(server.in_flight(), 1);
    }

    #[tokio::test]
    async fn lists_videos_in_pages() {
        let mock = Mock::start().await;
        let server = server(mock.url()).await;
        for _ in 0..3 {
            create(&server).await;
            mock.videos("completed");
            eventually(|| server.in_flight() == 0).await;
        }
        let first = get(&server, "/v1/videos?limit=2").await;
        assert_eq!(first["data"].as_array().unwrap().len(), 2);
        assert_eq!(first["has_more"], true);
        let after = first["last_id"].as_str().unwrap();
        let second = get(&server, &format!("/v1/videos?limit=2&after={after}")).await;
        assert_eq!(second["data"].as_array().unwrap().len(), 1);
        assert_eq!(second["has_more"], false);
        for query in ["limit=0", "limit=101", "order=up"] {
            let status = server.get(&format!("/v1/videos?{query}")).await.status();
            assert_eq!(status, 400, "{query}");
        }
    }

    #[tokio::test]
    async fn a_client_that_leaves_does_not_lose_track_of_its_video() {
        let mock = Mock::start().await;
        let server = server(mock.url()).await;
        mock.hold(true);
        let body = json!({"model": "default", "prompt": "waves"});
        tokio::select! {
            _ = server.post("/v1/videos", &body) => panic!("the mock was held"),
            () = eventually(|| mock.requests().len() == 1) => {}
        }
        mock.hold(false);
        eventually(|| mock.video_ids().len() == 1).await;
        let id = mock.video_ids().remove(0);
        eventually(|| server.app.jobs.latest(&id).is_some()).await;
        let list = get(&server, "/v1/videos").await;
        assert_eq!(list["data"][0]["id"], json!(id));
        assert_eq!(server.in_flight(), 1);
    }

    #[tokio::test]
    async fn a_client_that_leaves_the_queue_starts_nothing() {
        let mock = Mock::start().await;
        let url = mock.url();
        let server = TestServer::start(|c| {
            c.backends[0].base_url = url;
            c.backends[0].api = vec![Api::Videos];
            c.backends[0].slots = 1;
            c.routing.queue_wait_ms = 60_000;
        })
        .await;
        create(&server).await;
        let body = json!({"model": "default", "prompt": "waves"});
        let waiting = server.post("/v1/videos", &body);
        let left = tokio::time::timeout(Duration::from_millis(100), waiting).await;
        assert!(left.is_err());
        mock.videos("completed");
        eventually(|| server.in_flight() == 0).await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(mock.requests().len(), 1);
    }

    #[tokio::test]
    async fn a_running_video_is_followed_again_after_a_restart() {
        let mock = Mock::start().await;
        let server = server(mock.url()).await;
        let video = create(&server).await;
        let id = video["id"].as_str().unwrap();
        // What a shutdown does: the job stays unfinished and is not logged yet.
        server.app.shutdown.send_replace(true);
        eventually(|| server.in_flight() == 0).await;
        assert_eq!(server.app.metrics.recent("a1").len(), 0);
        server.app.shutdown.send_replace(false);

        jobs::resume(&server.app).await.unwrap();
        assert_eq!(server.in_flight(), 1);
        mock.videos("completed");
        eventually(|| server.in_flight() == 0).await;
        let video = get(&server, &format!("/v1/videos/{id}")).await;
        assert_eq!(video["status"], "completed");
        assert_eq!(record(&server).await.status, 200);
        assert_eq!(
            server.app.db.unfinished_media_jobs().await.unwrap().len(),
            0
        );
    }

    #[tokio::test]
    async fn a_refused_backend_key_is_no_401_for_the_client() {
        let mock = Mock::start().await;
        let server = server(mock.url()).await;
        let id = create(&server).await["id"].as_str().unwrap().to_owned();
        let job = server.app.db.own_media_jobs("laptop", VIDEO, &[id]).await;
        let job = job.unwrap().remove(0);
        let answer = |status: u16| {
            let answer = axum::http::Response::builder().status(status);
            passed_on(answer.body("").unwrap().into(), &job)
        };
        assert_eq!(answer(401).unwrap_err().status(), 502);
        assert_eq!(answer(403).unwrap().status(), 403);
    }

    #[tokio::test]
    async fn refusals_of_the_backend_are_passed_on() {
        let mock = Mock::start().await;
        let backend = server(mock.url()).await;
        mock.status(400);
        let body = json!({"model": "default"});
        let response = backend.post("/v1/videos", &body).await;
        assert_eq!(response.status(), 400);
        assert_eq!(response.text().await.unwrap(), "mock error");
        eventually(|| backend.in_flight() == 0).await;

        let dead = server(dead_url().await).await;
        assert_eq!(dead.post("/v1/videos", &body).await.status(), 502);
    }
}
