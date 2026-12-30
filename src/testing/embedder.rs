//! A stand-in for an engine with an embedding model, which knows what a few words mean.

use std::sync::{Arc, Mutex};

use axum::{
    Json, Router,
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::post,
};
use serde_json::{Value, json};

use super::Served;

/// Words of the same meaning, one line for each number of a vector.
const MEANINGS: [&[&str]; 3] = [
    &["dog", "puppy", "pes"],
    &["money", "salary", "peniaze"],
    &["rain", "weather", "dážď"],
];

struct Shared {
    asked: Mutex<Vec<Vec<String>>>,
    status: Mutex<StatusCode>,
    /// Longer texts are refused, as real engines do.
    longest: Mutex<usize>,
}

pub struct Embedder {
    served: Served,
    shared: Arc<Shared>,
}

impl Embedder {
    pub async fn start() -> Self {
        let shared = Arc::new(Shared {
            asked: Mutex::default(),
            status: Mutex::new(StatusCode::OK),
            longest: Mutex::new(usize::MAX),
        });
        let app = Router::new()
            .route("/v1/embeddings", post(embed))
            .with_state(Arc::clone(&shared));
        Self {
            served: Served::start(app).await,
            shared,
        }
    }

    pub fn url(&self) -> String {
        self.served.url.clone()
    }

    /// The texts of each request.
    pub fn asked(&self) -> Vec<Vec<String>> {
        self.shared.asked.lock().unwrap().clone()
    }

    pub fn status(&self, status: StatusCode) {
        *self.shared.status.lock().unwrap() = status;
    }

    pub fn longest(&self, bytes: usize) {
        *self.shared.longest.lock().unwrap() = bytes;
    }
}

async fn embed(State(shared): State<Arc<Shared>>, Json(body): Json<Value>) -> Response {
    let texts = body["input"].as_array().unwrap().iter();
    let texts: Vec<_> = texts
        .map(|text| text.as_str().unwrap().to_owned())
        .collect();
    let longest = *shared.longest.lock().unwrap();
    let data = texts.iter().enumerate().map(|(i, text)| {
        let has = |words: &&[&str]| words.iter().any(|word| text.contains(word));
        let mut vector: Vec<_> = MEANINGS
            .iter()
            .map(|words| f64::from(u8::from(has(words))))
            .collect();
        vector.push(0.1);
        json!({"object": "embedding", "index": i, "embedding": vector})
    });
    let answer = json!({
        "object": "list", "model": "embedder", "data": data.collect::<Vec<_>>(),
        "usage": {"prompt_tokens": 5, "total_tokens": 5},
    });
    let is_too_long = texts.iter().any(|text| text.len() > longest);
    shared.asked.lock().unwrap().push(texts);
    let status = *shared.status.lock().unwrap();
    if status != StatusCode::OK {
        return (status, Json(json!({"error": "down"}))).into_response();
    }
    if is_too_long {
        return (StatusCode::BAD_REQUEST, "input is too large").into_response();
    }
    Json(answer).into_response()
}
