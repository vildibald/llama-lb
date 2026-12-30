//! Making vectors of texts from the inside, to search by meaning.

use std::{sync::Arc, time::Duration};

use axum::http::HeaderMap;
use futures::StreamExt;
use reqwest::StatusCode;
use serde_json::{Map, Value, json};
use tokio::time::Instant;

use super::forward::{Target, report_dead, send};
use crate::{
    config::{Api, Model},
    live::Snapshot,
    metrics::Recording,
    proxy::forward::Endpoint,
    router::{EndpointKind, Plan, RouteKind},
    state::{App, Caller},
};

/// Longer answers are not read.
const MAX_ANSWER: usize = 64 << 20;

const EMBEDDINGS: Endpoint = Endpoint {
    path: "/v1/embeddings",
    api: Api::Embeddings,
    kind: EndpointKind::Embeddings,
    takes_slot: true,
};

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Error {
    /// The engine does not take these texts, probably because they are too long.
    #[error("the texts were refused with {0}")]
    Refused(StatusCode),
    /// Another try may help.
    #[error("{0}")]
    Failed(String),
}

fn failed<T>(why: impl Into<String>) -> Result<T, Error> {
    Err(Error::Failed(why.into()))
}

/// The configured model of this name that a backend makes vectors for, even if it is down now.
fn local<'a>(snapshot: &'a Snapshot, name: &str) -> Option<&'a Model> {
    let model = snapshot.model(name)?;
    let mut backends = snapshot.config().backends.iter();
    let is_served = backends.any(|b| b.model == model.name && b.serves(Api::Embeddings));
    is_served.then_some(model)
}

/// Tells vectors apart that cannot be compared.
pub fn maker(snapshot: &Snapshot) -> Option<String> {
    let config = &snapshot.config().file_search;
    let name = config.embedding_model.as_deref()?;
    let name = local(snapshot, name).map_or(name, |model| &model.name);
    Some(format!("{name}\n{}", config.document_prefix))
}

/// The vectors of texts by the model in the settings, with one signed byte for each number.
///
/// An admin has chosen the model for this, so it does not have to be one of the API key, and its
/// slots do not count for the key: a chat may already have the only one, and waits for this.
pub async fn embed(
    app: &Arc<App>,
    caller: &Caller,
    texts: &[String],
    wait: Duration,
) -> Result<Vec<Vec<u8>>, Error> {
    let config = caller.snapshot.config();
    let Some(name) = config.file_search.embedding_model.as_deref() else {
        return failed("no embedding model is set");
    };
    let mut recording = Recording::new(&app.metrics, &caller.key.id, Api::Embeddings);
    recording.requested_model(name);
    let answer = match local(&caller.snapshot, name) {
        Some(model) => ask_local(app, caller, model, texts, wait, &mut recording).await,
        None => ask_openrouter(app, caller, name, texts, &mut recording).await,
    };
    let vectors = answer.and_then(|answer| {
        recording.whole(&answer);
        vectors(&answer, texts.len())
    });
    match &vectors {
        Ok(_) => {
            recording.record.status = StatusCode::OK.as_u16();
            recording.finish(None);
        }
        Err(error) => {
            recording.record.status = match error {
                Error::Refused(status) => status.as_u16(),
                Error::Failed(_) => StatusCode::BAD_GATEWAY.as_u16(),
            };
            recording.finish(Some(error.to_string()));
        }
    }
    vectors
}

fn question(texts: &[String]) -> Map<String, Value> {
    let mut body = Map::new();
    body.insert("input".to_owned(), json!(texts));
    body.insert("encoding_format".to_owned(), "float".into());
    body
}

async fn ask_local(
    app: &Arc<App>,
    caller: &Caller,
    model: &Model,
    texts: &[String],
    wait: Duration,
    recording: &mut Recording,
) -> Result<Value, Error> {
    let mut key = caller.key.clone();
    key.models = vec!["*".to_owned()];
    key.max_slots = None;
    key.user = None;
    let snapshot = &caller.snapshot;
    let mut plan = Plan::new(
        snapshot,
        &key,
        model,
        Api::Embeddings,
        EndpointKind::Embeddings,
        None,
    );
    plan.deadline = Instant::now() + wait;
    let mut body = question(texts);
    let mut failure = None;
    for _ in 0..snapshot.config().routing.max_attempts {
        let Some(choice) = plan.next().await else {
            break;
        };
        let target = Target::local(choice.backend, EMBEDDINGS);
        recording.sent_to(&target.name, target.model, choice.route);
        recording.track_slot(&choice.slot);
        let sent = send(app, &target, EMBEDDINGS, &HeaderMap::new(), &mut body).await;
        match sent {
            Ok((response, _)) => return read(response).await,
            Err(error) => {
                report_dead(app, caller, choice.slot.pool(), &error).await;
                failure = Some(error);
                plan.tried.push(choice.backend.id.clone());
            }
        }
    }
    failed(match failure {
        Some(error) => error.to_string(),
        None if plan.is_only_full() => "all slots of the embedding model are in use".to_owned(),
        None => "no backend of the embedding model is up".to_owned(),
    })
}

/// The texts only go there if an admin has chosen its model for them.
async fn ask_openrouter(
    app: &App,
    caller: &Caller,
    name: &str,
    texts: &[String],
    recording: &mut Recording,
) -> Result<Value, Error> {
    let model = caller.snapshot.config().openrouter.embedding_model.as_ref();
    let Some(model) = model.filter(|model| *model == name) else {
        return failed(format!("no backend makes embeddings with {name:?}"));
    };
    let Some(target) = Target::openrouter_embeddings(caller, model) else {
        return failed("the API key may not use OpenRouter, which has the embedding model");
    };
    recording.sent_to(&target.name, target.model, RouteKind::OpenRouter);
    let mut body = question(texts);
    let sent = send(app, &target, EMBEDDINGS, &HeaderMap::new(), &mut body).await;
    match sent {
        Ok((response, _)) => read(response).await,
        Err(error) => failed(error.to_string()),
    }
}

async fn read(response: reqwest::Response) -> Result<Value, Error> {
    let status = response.status();
    if matches!(status.as_u16(), 400 | 413 | 422 | 500) {
        return Err(Error::Refused(status));
    }
    if !status.is_success() {
        return failed(format!("the embedding model answered {status}"));
    }
    let mut stream = response.bytes_stream();
    let mut body = Vec::new();
    while let Some(part) = stream.next().await {
        let part = part.map_err(|error| Error::Failed(error.without_url().to_string()))?;
        if body.len() + part.len() > MAX_ANSWER {
            return failed("the answer with the vectors is too large");
        }
        body.extend_from_slice(&part);
    }
    serde_json::from_slice(&body)
        .map_err(|_| Error::Failed("the embedding model did not answer with JSON".to_owned()))
}

fn vectors(answer: &Value, count: usize) -> Result<Vec<Vec<u8>>, Error> {
    let mut found = vec![Vec::new(); count];
    for (i, item) in answer["data"].as_array().into_iter().flatten().enumerate() {
        let at = item["index"]
            .as_u64()
            .map_or(Some(i), |i| i.try_into().ok());
        let numbers = item["embedding"].as_array().into_iter().flatten();
        let numbers: Vec<_> = numbers.filter_map(Value::as_f64).collect();
        if let Some(place) = at.and_then(|at| found.get_mut(at)) {
            *place = packed(&numbers);
        }
    }
    if found.iter().any(Vec::is_empty) {
        return failed("the embedding model did not answer with a vector for every text");
    }
    Ok(found)
}

/// Only the direction of a vector matters, so it is stretched to make the best of the bytes. This is
/// empty for a vector without a direction.
#[allow(clippy::cast_possible_truncation)]
fn packed(numbers: &[f64]) -> Vec<u8> {
    let largest = numbers.iter().fold(0_f64, |max, n| max.max(n.abs()));
    if largest == 0.0 || !largest.is_finite() {
        return Vec::new();
    }
    let byte = |n: &f64| ((n / largest * 127.0).round() as i8).cast_unsigned();
    numbers.iter().map(byte).collect()
}

/// How much two vectors point in the same direction, from -1 to 1. Nothing if they cannot be
/// compared.
#[allow(clippy::cast_precision_loss)]
pub fn similarity(a: &[u8], b: &[u8]) -> Option<f32> {
    if a.len() != b.len() {
        return None;
    }
    let (mut product, mut a_square, mut b_square) = (0_i32, 0_i32, 0_i32);
    for (a, b) in a.iter().zip(b) {
        let (a, b) = (i32::from(a.cast_signed()), i32::from(b.cast_signed()));
        product += a * b;
        a_square += a * a;
        b_square += b * b;
    }
    let length = (a_square as f32).sqrt() * (b_square as f32).sqrt();
    (length > 0.0).then_some(product as f32 / length)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packed_vectors_keep_their_direction() {
        let a = packed(&[0.1, -0.2, 0.05]);
        assert_eq!(a, [64, 129, 32]);
        let same = similarity(&a, &packed(&[1.0, -2.0, 0.5])).unwrap();
        assert!(same > 0.9999, "{same}");
        let opposite = similarity(&a, &packed(&[-1.0, 2.0, -0.5])).unwrap();
        assert!(opposite < -0.9999, "{opposite}");
        assert_eq!(similarity(&a, &[1, 2]), None);
        assert_eq!(packed(&[0.0, 0.0]), [0; 0]);
    }

    #[test]
    fn vectors_are_put_in_order_and_none_may_be_missing() {
        let answer = json!({"data": [
            {"index": 1, "embedding": [0.0, 1.0]}, {"index": 0, "embedding": [1.0, 0.0]},
        ]});
        assert_eq!(vectors(&answer, 2).unwrap(), [[127, 0], [0, 127]]);
        assert!(vectors(&answer, 3).is_err());
        assert!(vectors(&json!({"error": "x"}), 1).is_err());
    }
}
