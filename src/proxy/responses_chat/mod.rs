//! Answers `/v1/responses` with an engine that only has `/v1/chat/completions`.
//!
//! State is not a concern here: the gateway keeps it for all engines, and what arrives has the whole
//! history in `input`.

mod answer;
mod request;
mod tools;

use axum::body::Bytes;
use futures::{Stream, StreamExt, stream};
use reqwest::header;
use serde_json::{Map, Value};

use self::answer::Answer;
pub use self::request::to_chat;
use super::forward::{SendError, is_sse, send_error};
use crate::metrics::{Splitter, data};

/// Whole answers are collected before they are translated.
const MAX_WHOLE: usize = 32 << 20;

/// Turns the answer to a translated request into one to `request`. Errors stay as they are, because
/// both formats have the same ones.
///
/// # Errors
///
/// When an unstreamed answer is cut off or no chat completion. Nothing has reached the client then,
/// so another backend can be tried.
pub async fn from_chat(
    upstream: reqwest::Response,
    request: &Map<String, Value>,
) -> Result<reqwest::Response, SendError> {
    if !upstream.status().is_success() {
        return Ok(upstream);
    }
    let answer = Answer::new(request);
    let status = upstream.status();
    let mut headers = upstream.headers().clone();
    // They describe the body that is replaced.
    for name in [
        header::CONTENT_LENGTH,
        header::CONTENT_ENCODING,
        header::ETAG,
    ] {
        headers.remove(name);
    }
    let body = if is_sse(&headers) {
        reqwest::Body::wrap_stream(events(upstream.bytes_stream(), answer))
    } else {
        whole(upstream, answer).await?.into()
    };
    let mut response = axum::http::Response::new(body);
    *response.status_mut() = status;
    *response.headers_mut() = headers;
    Ok(response.into())
}

async fn whole(upstream: reqwest::Response, answer: Answer) -> Result<Vec<u8>, SendError> {
    let mut failure = None;
    let body = upstream.bytes_stream().map(|chunk| {
        chunk.map_err(|error| {
            failure = Some(send_error(error));
            std::io::Error::other("cut off")
        })
    });
    // The body is read here, so it does not have to be `'static`.
    let mut body = std::pin::pin!(body);
    let mut collected = Vec::new();
    while let Some(chunk) = body.next().await {
        let Ok(chunk) = chunk else { break };
        if collected.len() + chunk.len() > MAX_WHOLE {
            return Err(SendError::Lost("the answer is too large".to_owned()));
        }
        collected.extend_from_slice(&chunk);
    }
    if let Some(failure) = failure {
        return Err(failure);
    }
    serde_json::from_slice(&collected)
        .ok()
        .and_then(|completion| answer.whole(&completion))
        .map(|response| response.to_string().into_bytes())
        .ok_or_else(|| SendError::Lost("the answer is no chat completion".to_owned()))
}

struct Events<S> {
    upstream: S,
    splitter: Splitter,
    answer: Answer,
}

/// Translates a stream. It ends with exactly one terminal event, unless the connection breaks.
fn events<S, E>(upstream: S, answer: Answer) -> impl Stream<Item = Result<Bytes, E>>
where
    S: Stream<Item = Result<Bytes, E>> + Send + Unpin,
{
    let state = Events {
        upstream,
        splitter: Splitter::default(),
        answer,
    };
    stream::unfold(state, async |mut state| {
        while !state.answer.is_finished() {
            let mut out = Vec::new();
            match state.upstream.next().await {
                Some(Ok(chunk)) => {
                    for event in state.splitter.push(&chunk) {
                        translate(&mut state.answer, &event, &mut out);
                    }
                }
                Some(Err(error)) => return Some((Err(error), state)),
                None => {
                    let rest = state.splitter.finish();
                    translate(&mut state.answer, &rest, &mut out);
                    encode(&state.answer.eof(), &mut out);
                }
            }
            // Part of an event, or one without a counterpart.
            if !out.is_empty() {
                return Some((Ok(out.into()), state));
            }
        }
        None
    })
}

fn translate(answer: &mut Answer, event: &[u8], out: &mut Vec<u8>) {
    let Some(data) = data(event) else {
        // Comments keep the connection alive while the prompt is read.
        if event.starts_with(b":") && !answer.is_finished() {
            out.extend_from_slice(event);
        }
        return;
    };
    let events = match data.trim() {
        "" => return,
        "[DONE]" => answer.end(),
        data => match serde_json::from_str(data) {
            Ok(chunk) => answer.chunk(&chunk),
            Err(_) => answer.fail("the backend returned a malformed event"),
        },
    };
    encode(&events, out);
}

fn encode(events: &[Value], out: &mut Vec<u8>) {
    for event in events {
        let kind = event["type"].as_str().unwrap_or_default();
        out.extend_from_slice(format!("event: {kind}\ndata: {event}\n\n").as_bytes());
    }
}

#[cfg(test)]
mod tests;
