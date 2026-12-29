//! A stand-in for an engine, which speaks the OpenAI, Anthropic, and Responses formats and makes
//! pictures.

use std::{
    collections::BTreeMap,
    io,
    sync::{Arc, Mutex},
    time::Duration,
};

use axum::{
    Json, Router,
    body::{Body, Bytes},
    extract::{DefaultBodyLimit, OriginalUri, Path, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use futures::{Stream, StreamExt, stream};
use serde_json::{Value, json};
use tokio::{net::TcpListener, sync::watch, task::JoinHandle};

/// A request as the engine saw it.
#[derive(Debug, Clone)]
pub struct Seen {
    pub path: String,
    pub headers: HeaderMap,
    pub body: Value,
}

struct Shared {
    seen: Mutex<Vec<Seen>>,
    behaviour: Mutex<Behaviour>,
    health: Mutex<(u16, Value)>,
    /// The reasoning efforts the model accepts; any when `None`. `disabled` is thinking switched
    /// off.
    efforts: Mutex<Option<&'static [&'static str]>>,
    /// The videos, by id.
    videos: Mutex<BTreeMap<String, Value>>,
    /// The first frame and the file of every video, which is then completed at once.
    clip: Mutex<Option<(Vec<u8>, Vec<u8>)>>,
    /// How many videos clients have removed.
    removed: Mutex<usize>,
    /// What its pictures are, in base64.
    picture: Mutex<String>,
    /// More capabilities of its models.
    capabilities: Mutex<Value>,
    /// While true, answers stop after the first token, and unstreamed ones do not come at all.
    hold: watch::Sender<bool>,
}

#[derive(Clone, Copy)]
struct Behaviour {
    status: u16,
    /// Before the first token and before each following one.
    delays: (Duration, Duration),
    break_off: bool,
    /// Requests after this many are answered with 503.
    fail_after: usize,
}

pub struct Mock {
    url: String,
    shared: Arc<Shared>,
    task: JoinHandle<()>,
}

impl Mock {
    pub async fn start() -> Self {
        let shared = Arc::new(Shared {
            seen: Mutex::default(),
            behaviour: Mutex::new(Behaviour {
                status: 200,
                delays: (Duration::ZERO, Duration::ZERO),
                break_off: false,
                fail_after: usize::MAX,
            }),
            health: Mutex::new((200, Value::Null)),
            efforts: Mutex::new(None),
            videos: Mutex::default(),
            clip: Mutex::default(),
            removed: Mutex::default(),
            picture: Mutex::new(PICTURE.to_owned()),
            capabilities: Mutex::new(json!({})),
            hold: watch::Sender::new(false),
        });
        let app = Router::new()
            .route("/v1/chat/completions", post(generate))
            .route("/v1/completions", post(generate))
            .route("/v1/embeddings", post(generate))
            .route("/v1/responses", post(generate))
            .route("/v1/responses/input_tokens", post(generate))
            .route("/v1/responses/compact", post(generate))
            .route("/v1/messages", post(generate))
            .route(
                "/v1/messages/count_tokens",
                post(async || Json(json!({"input_tokens": 10}))),
            )
            .route("/v1/images/generations", post(image))
            .route("/v1/images/edits", post(image))
            .route("/v1/images/mask", post(image))
            .route("/v1/videos", post(create_video))
            .route("/v1/videos/{id}", get(video).delete(delete_video))
            .route("/v1/videos/{id}/content", get(video_content))
            .route("/v1/loras", get(loras))
            .route("/health", get(health))
            .route("/v1/models", get(async || "[]"))
            .route("/v1/models/{*id}", get(card))
            .layer(DefaultBodyLimit::disable())
            .with_state(Arc::clone(&shared));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let task = tokio::spawn(async move {
            axum::serve(crate::server::without_delay(listener), app)
                .await
                .unwrap();
        });
        Self { url, shared, task }
    }

    pub fn url(&self) -> String {
        self.url.clone()
    }

    pub fn requests(&self) -> Vec<Seen> {
        self.shared.seen.lock().unwrap().clone()
    }

    pub fn hold(&self, hold: bool) {
        self.shared.hold.send_replace(hold);
    }

    /// The answer to health checks.
    pub fn health(&self, status: u16, body: Value) {
        *self.shared.health.lock().unwrap() = (status, body);
    }

    pub fn delays(&self, first: Duration, each: Duration) {
        self.shared.behaviour.lock().unwrap().delays = (first, each);
    }

    /// Its pictures from now on, in base64.
    pub fn picture(&self, picture: String) {
        *self.shared.picture.lock().unwrap() = picture;
    }

    /// Any status but 200 is answered with a plain error.
    pub fn status(&self, status: u16) {
        self.shared.behaviour.lock().unwrap().status = status;
    }

    pub fn fail_after(&self, requests: usize) {
        self.shared.behaviour.lock().unwrap().fail_after = requests;
    }

    /// Changes the status of all videos.
    pub fn videos(&self, status: &str) {
        for video in self.shared.videos.lock().unwrap().values_mut() {
            video["status"] = status.into();
        }
    }

    /// Completes new videos at once, with this first frame and file.
    pub fn clip(&self, first_frame: &[u8], file: &[u8]) {
        *self.shared.clip.lock().unwrap() = Some((first_frame.to_vec(), file.to_vec()));
    }

    /// Adds to the capabilities of its models.
    pub fn capabilities(&self, more: Value) {
        *self.shared.capabilities.lock().unwrap() = more;
    }

    /// The ids of the videos it has.
    pub fn video_ids(&self) -> Vec<String> {
        self.shared.videos.lock().unwrap().keys().cloned().collect()
    }

    /// How many videos clients have removed.
    pub fn removed_videos(&self) -> usize {
        *self.shared.removed.lock().unwrap()
    }

    /// What a restart does.
    pub fn forget_videos(&self) {
        self.shared.videos.lock().unwrap().clear();
    }

    /// Any other reasoning effort is rejected.
    pub fn efforts(&self, accepted: &'static [&'static str]) {
        *self.shared.efforts.lock().unwrap() = Some(accepted);
    }

    /// Closes the connection after the first token.
    pub fn break_off(&self, break_off: bool) {
        self.shared.behaviour.lock().unwrap().break_off = break_off;
    }
}

impl Drop for Mock {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn health(State(shared): State<Arc<Shared>>) -> Response {
    let (status, body) = shared.health.lock().unwrap().clone();
    (StatusCode::from_u16(status).unwrap(), Json(body)).into_response()
}

/// The picture every image request is answered with.
pub const PICTURE: &str = "cGljdHVyZQ==";

async fn card(State(shared): State<Arc<Shared>>, Path(id): Path<String>) -> Json<Value> {
    let mut capabilities = json!({"image_generation": true, "described": id});
    for (name, value) in shared.capabilities.lock().unwrap().as_object().unwrap() {
        capabilities[name] = value.clone();
    }
    Json(json!({"id": id, "capabilities": capabilities}))
}

async fn loras(OriginalUri(uri): OriginalUri) -> Json<Value> {
    Json(json!({"object": "list", "data": [], "query": uri.query()}))
}

/// Keeps a form as a list of its parts.
async fn image(
    State(shared): State<Arc<Shared>>,
    OriginalUri(uri): OriginalUri,
    headers: HeaderMap,
    bytes: Bytes,
) -> Response {
    let content_type = headers[header::CONTENT_TYPE].to_str().unwrap();
    let body = if let Ok(boundary) = multer::parse_boundary(content_type) {
        let bytes = stream::iter([Ok::<_, io::Error>(bytes)]);
        let mut form = multer::Multipart::new(bytes, boundary);
        let mut parts = Vec::new();
        while let Some(field) = form.next_field().await.unwrap() {
            let (name, file) = (field.name().map(str::to_owned), field.file_name());
            let (file, kind) = (
                file.map(str::to_owned),
                field.content_type().map(ToString::to_string),
            );
            let data = field.bytes().await.unwrap().to_vec();
            parts.push(json!({"name": name, "file": file, "type": kind, "data": data}));
        }
        Value::Array(parts)
    } else {
        serde_json::from_slice(&bytes).unwrap()
    };
    let streamed = body["stream"] == true;
    shared.seen.lock().unwrap().push(Seen {
        path: uri.path().to_owned(),
        headers,
        body,
    });
    let behaviour = *shared.behaviour.lock().unwrap();
    if behaviour.status != 200 {
        let status = StatusCode::from_u16(behaviour.status).unwrap();
        return (status, "mock error").into_response();
    }
    released(&shared).await;
    if streamed {
        let event = json!({"type": "image_generation.completed", "b64_json": PICTURE});
        let event = format!("event: image_generation.completed\ndata: {event}\n\n");
        return ([(header::CONTENT_TYPE, "text/event-stream")], event).into_response();
    }
    let picture = shared.picture.lock().unwrap().clone();
    Json(json!({"created": 0, "data": [{"b64_json": picture}]})).into_response()
}

async fn create_video(
    State(shared): State<Arc<Shared>>,
    uri: OriginalUri,
    headers: HeaderMap,
    bytes: Bytes,
) -> Response {
    let response = image(State(Arc::clone(&shared)), uri, headers, bytes).await;
    if !response.status().is_success() {
        return response;
    }
    let id = format!("video_{:032x}", rand::random::<u128>());
    let is_done = shared.clip.lock().unwrap().is_some();
    let status = if is_done { "completed" } else { "in_progress" };
    let video = json!({
        "id": id, "object": "video", "model": "upstream", "status": status, "progress": 0,
    });
    shared.videos.lock().unwrap().insert(id, video.clone());
    Json(video).into_response()
}

async fn video(State(shared): State<Arc<Shared>>, Path(id): Path<String>) -> Response {
    let video = shared.videos.lock().unwrap().get(&id).cloned();
    video.map_or_else(
        || StatusCode::NOT_FOUND.into_response(),
        |video| Json(video).into_response(),
    )
}

async fn delete_video(State(shared): State<Arc<Shared>>, Path(id): Path<String>) -> StatusCode {
    let removed = shared.videos.lock().unwrap().remove(&id);
    if removed.is_none() {
        return StatusCode::NOT_FOUND;
    }
    *shared.removed.lock().unwrap() += 1;
    StatusCode::OK
}

async fn video_content(
    State(shared): State<Arc<Shared>>,
    Path(id): Path<String>,
    OriginalUri(uri): OriginalUri,
) -> Response {
    let clip = shared.clip.lock().unwrap().clone();
    if let Some((first_frame, file)) = clip {
        let is_thumbnail = uri.query() == Some("variant=thumbnail");
        return if is_thumbnail { first_frame } else { file }.into_response();
    }
    let body = format!("{id}?{}", uri.query().unwrap_or_default());
    ([(header::CONTENT_TYPE, "video/mp4")], body).into_response()
}

const TOKENS: usize = 3;

async fn generate(
    State(shared): State<Arc<Shared>>,
    OriginalUri(uri): OriginalUri,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let path = uri.path().to_owned();
    let streamed = body["stream"] == true;
    let with_usage = body["stream_options"]["include_usage"] == true;
    let rejection = effort_rejection(&shared, &body);
    shared.seen.lock().unwrap().push(Seen {
        path: path.clone(),
        headers,
        body,
    });
    let behaviour = *shared.behaviour.lock().unwrap();
    if shared.seen.lock().unwrap().len() > behaviour.fail_after {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }
    if behaviour.status != 200 {
        let status = StatusCode::from_u16(behaviour.status).unwrap();
        return (status, "mock error").into_response();
    }
    if let Some(error) = rejection {
        return (StatusCode::BAD_REQUEST, Json(error)).into_response();
    }
    let input_tokens = path == "/v1/responses/input_tokens";
    let compact = path == "/v1/responses/compact";
    if input_tokens || compact {
        released(&shared).await;
        tokio::time::sleep(behaviour.delays.0).await;
        return Json(if input_tokens {
            json!({"object": "response.input_tokens", "input_tokens": 10})
        } else {
            whole_compaction()
        })
        .into_response();
    }
    let anthropic = path == "/v1/messages";
    let responses = path == "/v1/responses";
    if !streamed {
        released(&shared).await;
        tokio::time::sleep(behaviour.delays.0).await;
        return Json(if anthropic {
            whole_message()
        } else if responses {
            whole_response()
        } else if path == "/v1/embeddings" {
            json!({
                "object": "list", "model": "mock", "usage": {"prompt_tokens": 7, "total_tokens": 7},
                "data": [{"object": "embedding", "index": 0, "embedding": [0.6, 0.8]}],
            })
        } else {
            whole_completion()
        })
        .into_response();
    }
    let events = if anthropic {
        message_events()
    } else if responses {
        response_events()
    } else {
        completion_events(with_usage)
    };
    let body = Body::from_stream(paced(events, shared, behaviour));
    ([(header::CONTENT_TYPE, "text/event-stream")], body).into_response()
}

fn effort_rejection(shared: &Shared, body: &Value) -> Option<Value> {
    let accepted = (*shared.efforts.lock().unwrap())?;
    let effort = [
        &body["reasoning_effort"],
        &body["reasoning"]["effort"],
        &body["chat_template_kwargs"]["reasoning_effort"],
        &body["output_config"]["effort"],
        &body["thinking"]["type"],
    ]
    .into_iter()
    .filter_map(Value::as_str)
    .find(|effort| !accepted.contains(effort))?;
    Some(json!({"error": {"message": format!("effort or thinking: '{effort}' is not supported")}}))
}

async fn released(shared: &Shared) {
    let _ = shared.hold.subscribe().wait_for(|hold| !hold).await;
}

/// Sends the events up to the first token at once, and the rest when not held.
fn paced(
    events: Vec<String>,
    shared: Arc<Shared>,
    behaviour: Behaviour,
) -> impl Stream<Item = Result<Bytes, io::Error>> {
    let first = events.iter().position(|e| e.contains("t0 ")).unwrap_or(0);
    stream::iter(events.into_iter().enumerate()).then(move |(i, event)| {
        let (shared, break_off) = (Arc::clone(&shared), behaviour.break_off);
        async move {
            if i > first {
                if break_off {
                    // Let what was sent so far get out first.
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    return Err(io::Error::other("mock broke off"));
                }
                released(&shared).await;
            }
            if event.contains("t0 ") {
                tokio::time::sleep(behaviour.delays.0).await;
            } else if event.contains("t1 ") || event.contains("t2 ") {
                tokio::time::sleep(behaviour.delays.1).await;
            }
            Ok(Bytes::from(event))
        }
    })
}

fn text() -> String {
    (0..TOKENS).map(token).collect()
}

fn token(i: usize) -> String {
    format!("t{i} ")
}

fn whole_completion() -> Value {
    json!({
        "object": "chat.completion",
        "choices": [{"index": 0, "message": {"role": "assistant", "content": text()}, "finish_reason": "stop"}],
        "usage": {"prompt_tokens": 10, "completion_tokens": TOKENS, "total_tokens": 10 + TOKENS},
    })
}

fn whole_message() -> Value {
    json!({
        "type": "message",
        "role": "assistant",
        "content": [{"type": "text", "text": text()}],
        "stop_reason": "end_turn",
        "usage": {"input_tokens": 10, "output_tokens": TOKENS},
    })
}

fn whole_response() -> Value {
    json!({
        "id": "resp_mock",
        "object": "response",
        "created_at": 0,
        "status": "completed",
        "model": "mock",
        "output": [{
            "id": "msg_mock",
            "type": "message",
            "status": "completed",
            "role": "assistant",
            "content": [{
                "type": "output_text",
                "text": text(),
                "annotations": []
            }]
        }],
        "usage": {
            "input_tokens": 10,
            "output_tokens": TOKENS,
            "total_tokens": 10 + TOKENS,
            "input_tokens_details": {"cached_tokens": 0}
        }
    })
}

fn whole_compaction() -> Value {
    let mut response = whole_response();
    response["object"] = "response.compaction".into();
    response["output"] = json!([{
        "id": "cmp_mock",
        "type": "compaction",
        "encrypted_content": "mock-compaction"
    }]);
    response
}

fn response_events() -> Vec<String> {
    let started = || {
        json!({
            "response": {
                "id": "resp_mock",
                "object": "response",
                "status": "in_progress",
                "model": "mock",
                "output": []
            }
        })
    };
    let mut events = vec![
        json!({"type": "response.created", "response": started()["response"]}),
        json!({"type": "response.in_progress", "response": started()["response"]}),
        json!({
            "type": "response.output_item.added",
            "output_index": 0,
            "item": {"id": "msg_mock", "type": "message", "status": "in_progress", "role": "assistant", "content": []}
        }),
        json!({
            "type": "response.content_part.added",
            "item_id": "msg_mock",
            "output_index": 0,
            "content_index": 0,
            "part": {"type": "output_text", "text": "", "annotations": []}
        }),
    ];
    events.extend((0..TOKENS).map(|i| {
        json!({
            "type": "response.output_text.delta",
            "item_id": "msg_mock",
            "output_index": 0,
            "content_index": 0,
            "delta": token(i)
        })
    }));
    events.push(json!({"type": "response.completed", "response": whole_response()}));
    events
        .into_iter()
        .map(|event| {
            format!(
                "event: {}\ndata: {event}\n\n",
                event["type"].as_str().unwrap()
            )
        })
        .collect()
}

fn completion_events(with_usage: bool) -> Vec<String> {
    let chunk = |delta: Value, finish: Value| {
        let chunk = json!({
            "object": "chat.completion.chunk",
            "choices": [{"index": 0, "delta": delta, "finish_reason": finish}],
        });
        format!("data: {chunk}\n\n")
    };
    let mut events: Vec<_> = (0..TOKENS)
        .map(|i| chunk(json!({"content": token(i)}), Value::Null))
        .collect();
    events.push(chunk(json!({}), "stop".into()));
    if with_usage {
        let usage = json!({"choices": [], "usage": whole_completion()["usage"]});
        events.push(format!("data: {usage}\n\n"));
    }
    events.push("data: [DONE]\n\n".to_owned());
    events
}

fn message_events() -> Vec<String> {
    let mut events = vec![
        json!({"type": "message_start", "message": {"type": "message", "usage": {"input_tokens": 10, "output_tokens": 0}}}),
        json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
    ];
    events.extend((0..TOKENS).map(|i| {
        json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": token(i)}})
    }));
    events.extend([
        json!({"type": "content_block_stop", "index": 0}),
        json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"}, "usage": {"output_tokens": TOKENS}}),
        json!({"type": "message_stop"}),
    ]);
    events
        .into_iter()
        .map(|event| {
            format!(
                "event: {}\ndata: {event}\n\n",
                event["type"].as_str().unwrap()
            )
        })
        .collect()
}
