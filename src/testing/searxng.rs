//! A stand-in for `SearXNG`, and one for an engine whose model uses a tool of llama-lb once.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

use axum::{
    Json, Router,
    extract::{Query, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde_json::{Value, json};
use tokio::{net::TcpListener, sync::watch, task::JoinHandle};

/// Serves until it is dropped.
struct Served {
    url: String,
    task: JoinHandle<()>,
}

impl Served {
    async fn start(app: Router) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self { url, task }
    }
}

impl Drop for Served {
    fn drop(&mut self) {
        self.task.abort();
    }
}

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

/// Calls `web_search` or `image_generation` if it can, and answers when it has the result. It edits
/// `image_1` if the user says so. Its Responses API does not know the tools.
pub struct Searcher {
    served: Served,
    requests: Requests,
}

impl Searcher {
    pub async fn start() -> Self {
        let requests = Requests::default();
        let app = Router::new()
            .route("/v1/chat/completions", post(complete))
            .route("/v1/responses", post(respond))
            .with_state(Arc::clone(&requests));
        Self {
            served: Served::start(app).await,
            requests,
        }
    }

    pub fn url(&self) -> String {
        self.served.url.clone()
    }

    /// The paths and bodies.
    pub fn requests(&self) -> Vec<(&'static str, Value)> {
        self.requests.lock().unwrap().clone()
    }
}

async fn complete(State(requests): State<Requests>, Json(body): Json<Value>) -> Response {
    let last = body["messages"].as_array().unwrap().last().unwrap();
    let tools = body["tools"].as_array().into_iter().flatten();
    let mut offered = tools.filter_map(|tool| tool["function"]["name"].as_str());
    let tool = offered.find(|name| ["web_search", "image_generation"].contains(name));
    let arguments = if tool == Some("web_search") {
        json!({"query": "weather in Paris"})
    } else if last.to_string().contains("image_1") {
        json!({"prompt": "at night", "images": ["image_1"]})
    } else {
        json!({"prompt": "a lighthouse"})
    };
    let (message, reason) = if tool.is_some() && last["role"] == "user" {
        let function = json!({"name": tool, "arguments": arguments.to_string()});
        let call = json!({"index": 0, "id": "call", "type": "function", "function": function});
        (
            json!({"role": "assistant", "content": null, "tool_calls": [call]}),
            "tool_calls",
        )
    } else {
        let text = "17 degrees, see https://weather.example/paris.";
        (json!({"role": "assistant", "content": text}), "stop")
    };
    let is_streamed = body["stream"] == true;
    requests
        .lock()
        .unwrap()
        .push(("/v1/chat/completions", body));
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

async fn respond(State(requests): State<Requests>, Json(body): Json<Value>) -> Json<Value> {
    requests.lock().unwrap().push(("/v1/responses", body));
    Json(
        json!({"id": "resp_native", "object": "response", "status": "completed", "output": [], "usage": null}),
    )
}
