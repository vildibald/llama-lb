//! A stand-in for `SearXNG`, and one for an engine whose model uses a tool of llama-lb once.

use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};

use axum::{
    Json, Router,
    extract::{Query, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde_json::{Value, json};
use tokio::sync::watch;

use super::Served;

pub type Search = (HashMap<String, String>, HeaderMap);

struct Engine {
    searches: Mutex<Vec<Search>>,
    status: Mutex<StatusCode>,
    /// While true, searches get no answer.
    hold: watch::Sender<bool>,
}

/// Finds one page for everything.
pub struct SearXng {
    served: Served,
    engine: Arc<Engine>,
}

impl SearXng {
    pub async fn start() -> Self {
        let engine = Arc::new(Engine {
            searches: Mutex::default(),
            status: Mutex::new(StatusCode::OK),
            hold: watch::Sender::new(false),
        });
        let app = Router::new()
            .route("/search", get(search))
            .with_state(Arc::clone(&engine));
        Self {
            served: Served::start(app).await,
            engine,
        }
    }

    pub fn url(&self) -> String {
        self.served.url.clone()
    }

    pub fn searches(&self) -> Vec<Search> {
        self.engine.searches.lock().unwrap().clone()
    }

    pub fn status(&self, status: StatusCode) {
        *self.engine.status.lock().unwrap() = status;
    }

    pub fn hold(&self, hold: bool) {
        self.engine.hold.send_replace(hold);
    }
}

async fn search(
    State(engine): State<Arc<Engine>>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    engine.searches.lock().unwrap().push((query, headers));
    let mut hold = engine.hold.subscribe();
    hold.wait_for(|hold| !hold).await.unwrap();
    let status = *engine.status.lock().unwrap();
    let results = json!({"results": [{
        "url": "https://weather.example/paris", "title": "Weather in Paris",
        "content": "It is 17 degrees in Paris.", "engine": "mock",
    }]});
    (status, Json(results)).into_response()
}

type Requests = Arc<Mutex<Vec<(&'static str, Value)>>>;

#[derive(Clone)]
struct Model {
    requests: Requests,
    /// After so many more chats, its answers are no completions.
    good: Arc<AtomicUsize>,
}

/// Calls `web_search`, `file_search`, `image_generation`, `python` or the tool of an MCP server that the user names if it can,
/// and answers when it has the result. It edits `image_1` if the user says so. Its Responses API does
/// not know the tools. With `computer`, it looks at the screen, then clicks, and then answers.
pub struct Searcher {
    served: Served,
    model: Model,
}

impl Searcher {
    pub async fn start() -> Self {
        let model = Model {
            requests: Requests::default(),
            good: Arc::new(AtomicUsize::new(usize::MAX)),
        };
        let app = Router::new()
            .route("/v1/chat/completions", post(complete))
            .route("/v1/responses", post(respond))
            .with_state(model.clone());
        Self {
            served: Served::start(app).await,
            model,
        }
    }

    pub fn url(&self) -> String {
        self.served.url.clone()
    }

    /// The paths and bodies.
    pub fn requests(&self) -> Vec<(&'static str, Value)> {
        self.model.requests.lock().unwrap().clone()
    }

    pub fn break_after(&self, chats: usize) {
        self.model.good.store(chats, Ordering::Relaxed);
    }
}

/// What the user wants to be run, after `run: `.
fn code_in(content: &Value) -> String {
    let parts = content.as_array().into_iter().flatten();
    let mut texts = parts.map(|part| &part["text"]).chain([content]);
    let code = texts.find_map(|text| Some(text.as_str()?.split_once("run: ")?.1));
    code.unwrap_or("print 4").to_owned()
}

async fn complete(State(model): State<Model>, Json(body): Json<Value>) -> Response {
    let last = body["messages"].as_array().unwrap().last().unwrap();
    let tools = body["tools"].as_array().into_iter().flatten();
    let mut offered = tools.filter_map(|tool| tool["function"]["name"].as_str());
    let wanted = last["content"].as_str().unwrap_or_default();
    let tool = offered.find(|name| {
        let of_server = name.split_once("__").map(|(_, tool)| tool);
        ["web_search", "file_search", "image_generation", "python"].contains(name)
            || of_server.is_some_and(|tool| wanted.contains(tool))
    });
    let arguments = if tool == Some("web_search") {
        json!({"query": "weather in Paris"})
    } else if tool == Some("file_search") {
        json!({"query": "salary"})
    } else if tool == Some("python") {
        json!({"code": code_in(&last["content"])})
    } else if tool.is_some_and(|tool| tool.contains("__")) {
        json!({"title": "Rust"})
    } else if last.to_string().contains("image_1") {
        json!({"prompt": "at night", "images": ["image_1"]})
    } else {
        json!({"prompt": "a lighthouse"})
    };
    let mut offered = body["tools"].as_array().into_iter().flatten();
    let has_computer = offered.any(|tool| tool["function"]["name"] == "computer");
    let seen = body["messages"].as_array().unwrap().iter();
    let seen = seen.filter(|message| message["role"] == "tool").count();
    let (tool, arguments) = match seen {
        0 if has_computer => (Some("computer"), json!({"action": "screenshot"})),
        1 if has_computer => (
            Some("computer"),
            json!({"action": "click", "x": 750, "y": 500}),
        ),
        _ => (tool, arguments),
    };
    let (message, reason) =
        if (has_computer && seen < 2) || tool.is_some() && last["role"] == "user" {
            let function = json!({"name": tool, "arguments": arguments.to_string()});
            let call = json!({"index": 0, "id": "call", "type": "function", "function": function});
            (
                json!({"role": "assistant", "content": null, "tool_calls": [call]}),
                "tool_calls",
            )
        } else {
            let text = if wanted.contains("/mnt/data/out.txt") {
                "Here: [out.txt](sandbox:/mnt/data/out.txt)"
            } else {
                "17 degrees, see https://weather.example/paris and [money.md]."
            };
            (json!({"role": "assistant", "content": text}), "stop")
        };
    let is_streamed = body["stream"] == true;
    let mut requests = model.requests.lock().unwrap();
    requests.push(("/v1/chat/completions", body));
    drop(requests);
    let left = model.good.load(Ordering::Relaxed);
    if left == 0 {
        return Json(json!({})).into_response();
    }
    model.good.store(left - 1, Ordering::Relaxed);
    let part = if is_streamed { "delta" } else { "message" };
    let completion = json!({
        "object": "chat.completion", "model": "searcher",
        "choices": [{"index": 0, part: message, "finish_reason": reason}],
        "usage": {"prompt_tokens": 10, "completion_tokens": 3},
    });
    if is_streamed {
        let events = format!("data: {completion}\n\ndata: [DONE]\n\n");
        ([(header::CONTENT_TYPE, "text/event-stream")], events).into_response()
    } else {
        Json(completion).into_response()
    }
}

async fn respond(State(model): State<Model>, Json(body): Json<Value>) -> Json<Value> {
    let mut requests = model.requests.lock().unwrap();
    requests.push(("/v1/responses", body));
    drop(requests);
    Json(
        json!({"id": "resp_native", "object": "response", "status": "completed", "output": [], "usage": null}),
    )
}
