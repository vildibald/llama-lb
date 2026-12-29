//! Answers `/v1/responses` with an engine that only has `/v1/chat/completions`.
//!
//! State is not a concern here: the gateway keeps it for all engines, and what arrives has the whole
//! history in `input`.

mod answer;
mod citations;
mod request;
mod tools;

use std::future::Future;

use axum::body::Bytes;
use futures::{Stream, StreamExt, future::join_all, stream, stream::BoxStream};
use reqwest::header;
use serde_json::{Map, Value, json};

use self::answer::Answer;
pub use self::request::to_chat;
use super::forward::{SendError, is_sse, send_error};
use crate::metrics::{Splitter, data};

/// Whole answers are collected before they are translated.
const MAX_WHOLE: usize = 32 << 20;

/// Why the web cannot be searched when the gateway is not set up for it, or the key not allowed to.
pub const NO_SEARCH_ENGINE: &str = "`web_search` needs a search engine in the gateway's settings";
pub const NO_SEARCH_ALLOWED: &str = "the API key may not use `web_search`";

/// What it takes to go on after the model has searched the web.
pub(super) trait Gateway: Send + Sync + 'static {
    /// Asks the engine that gave the first answer.
    fn ask(
        &self,
        chat: Map<String, Value>,
    ) -> impl Future<Output = Result<reqwest::Response, SendError>> + Send;

    /// Returns what was found, or nothing if the search failed.
    fn search(
        &self,
        query: &str,
        domains: &[String],
    ) -> impl Future<Output = Option<Vec<Value>>> + Send;

    /// How many searches one response may take.
    fn max_searches(&self) -> usize;
}

/// Whether only a translated request can search the web here: because it offers the tool, or
/// because its history has searches, which engines do not know.
pub fn needs_search(request: &Map<String, Value>) -> bool {
    let has = |field: &str, test: fn(&Value) -> bool| {
        let values = request.get(field).and_then(Value::as_array);
        values.is_some_and(|values| values.iter().any(test))
    };
    has("tools", tools::is_web_search) || has("input", |item| item["type"] == "web_search_call")
}

/// Turns the answer to a translated request into one to `request`. Errors stay as they are, because
/// both formats have the same ones.
///
/// # Errors
///
/// When an unstreamed answer is cut off or no chat completion. Nothing has reached the client then,
/// so another backend can be tried.
pub(super) async fn from_chat(
    upstream: reqwest::Response,
    request: &Map<String, Value>,
    gateway: impl Gateway,
) -> Result<reqwest::Response, SendError> {
    if !upstream.status().is_success() {
        return Ok(upstream);
    }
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
    let rounds = Rounds::new(request, gateway);
    let body = if is_sse(&headers) {
        reqwest::Body::wrap_stream(events(upstream, rounds))
    } else {
        match whole(upstream, rounds).await? {
            Whole::Response(response) => response.to_string().into(),
            Whole::Refused(refusal) => return Ok(refusal),
        }
    };
    let mut response = axum::http::Response::new(body);
    *response.status_mut() = status;
    *response.headers_mut() = headers;
    Ok(response.into())
}

/// The chat completions that make up one response.
struct Rounds<G> {
    answer: Answer,
    /// Grows by what the model did in each round. Empty if it cannot search.
    request: Map<String, Value>,
    gateway: G,
    /// How many more searches may be run.
    left: usize,
    /// Whether the model was told to stop searching.
    is_last: bool,
}

impl<G: Gateway> Rounds<G> {
    fn new(request: &Map<String, Value>, gateway: G) -> Self {
        let answer = Answer::new(request);
        let limit = request.get("max_tool_calls").and_then(Value::as_u64);
        let limit = limit.and_then(|limit| usize::try_from(limit).ok());
        let max = gateway.max_searches();
        Self {
            request: if answer.may_search() {
                request.clone()
            } else {
                Map::new()
            },
            answer,
            gateway,
            left: limit.map_or(max, |limit| limit.min(max)),
            is_last: false,
        }
    }

    /// Announces the searches of the completion that is over.
    fn start_searches(&mut self) -> (Vec<Value>, Vec<String>) {
        let mut events = Vec::new();
        // The model did not listen, so it does not get another chance.
        let limit = if self.is_last { 0 } else { self.left };
        let queries = self.answer.start_searches(limit, &mut events);
        (events, queries)
    }

    async fn search(&mut self, queries: &[String]) -> Vec<Value> {
        let domains = self.answer.domains();
        let searches = queries
            .iter()
            .map(|query| self.gateway.search(query, domains));
        let outcomes = join_all(searches).await;
        self.left -= outcomes.len();
        self.answer.finish_searches(outcomes, self.is_last)
    }

    /// Asks the engine again, now that it can know the results.
    async fn ask(&mut self) -> Result<reqwest::Response, SendError> {
        let round = self.answer.take_round();
        let is_over_limit = round
            .iter()
            .any(|item| item["type"] == "web_search_call" && item["status"] == "incomplete");
        let mut input = match self.request.get_mut("input").map(Value::take) {
            Some(Value::Array(items)) => items,
            Some(text @ Value::String(_)) => vec![json!({"role": "user", "content": text})],
            _ => Vec::new(),
        };
        input.extend(round);
        self.request.insert("input".to_owned(), input.into());
        if is_over_limit {
            self.is_last = true;
            self.request.insert("tool_choice".to_owned(), "none".into());
        } else if let Some(choice) = self.request.get_mut("tool_choice") {
            // The model has done what it was forced to, and would never get to answer.
            if choice["type"] == "allowed_tools" {
                choice["mode"] = "auto".into();
            } else if choice != "none" {
                *choice = "auto".into();
            }
        }
        let chat = to_chat(&self.request, Ok(()));
        let chat = chat.map_err(|error| SendError::Lost(error.to_string()))?;
        self.gateway.ask(chat).await
    }
}

enum Whole {
    Response(Value),
    /// What the engine answered instead of a later completion.
    Refused(reqwest::Response),
}

async fn whole<G: Gateway>(
    mut upstream: reqwest::Response,
    mut rounds: Rounds<G>,
) -> Result<Whole, SendError> {
    let no_completion = || SendError::Lost("the answer is no chat completion".to_owned());
    loop {
        let completion = collected(upstream).await?;
        let completion = serde_json::from_slice(&completion).map_err(|_| no_completion())?;
        let events = rounds.answer.whole(&completion);
        let events = events.ok_or_else(no_completion)?;
        let mut events = if rounds.answer.is_waiting() {
            let (_, queries) = rounds.start_searches();
            rounds.search(&queries).await
        } else {
            events
        };
        if rounds.answer.is_finished() {
            let mut last = events.pop().ok_or_else(no_completion)?;
            if last["type"] == "response.failed" {
                return Err(no_completion());
            }
            let mut response = last["response"].take();
            if last["timings"].is_object() {
                response["timings"] = last["timings"].take();
            }
            return Ok(Whole::Response(response));
        }
        upstream = rounds.ask().await?;
        if !upstream.status().is_success() {
            return Ok(Whole::Refused(upstream));
        }
    }
}

async fn collected(upstream: reqwest::Response) -> Result<Vec<u8>, SendError> {
    let mut body = upstream.bytes_stream();
    let mut collected = Vec::new();
    while let Some(chunk) = body.next().await {
        let chunk = chunk.map_err(send_error)?;
        if collected.len() + chunk.len() > MAX_WHOLE {
            return Err(SendError::Lost("the answer is too large".to_owned()));
        }
        collected.extend_from_slice(&chunk);
    }
    Ok(collected)
}

/// What comes next in a stream.
enum Step {
    Read(BoxStream<'static, reqwest::Result<Bytes>>, Splitter),
    Search(Vec<String>),
    Ask,
}

impl Step {
    fn read(upstream: reqwest::Response) -> Self {
        Self::Read(upstream.bytes_stream().boxed(), Splitter::default())
    }
}

/// Translates a stream. It ends with exactly one terminal event, unless the connection breaks.
fn events<G: Gateway>(
    upstream: reqwest::Response,
    rounds: Rounds<G>,
) -> impl Stream<Item = reqwest::Result<Bytes>> + Send {
    let state = (rounds, Step::read(upstream));
    stream::unfold(state, async |(mut rounds, mut step)| {
        while !rounds.answer.is_finished() {
            let mut out = Vec::new();
            step = match step {
                Step::Read(mut upstream, mut splitter) => {
                    match upstream.next().await {
                        Some(Ok(chunk)) => {
                            for event in splitter.push(&chunk) {
                                translate(&mut rounds.answer, &event, &mut out);
                            }
                        }
                        Some(Err(error)) => {
                            let step = Step::Read(upstream, splitter);
                            return Some((Err(error), (rounds, step)));
                        }
                        None => {
                            let rest = splitter.finish();
                            translate(&mut rounds.answer, &rest, &mut out);
                            encode(&rounds.answer.eof(), &mut out);
                        }
                    }
                    if rounds.answer.is_waiting() {
                        let (events, queries) = rounds.start_searches();
                        encode(&events, &mut out);
                        Step::Search(queries)
                    } else {
                        Step::Read(upstream, splitter)
                    }
                }
                Step::Search(queries) => {
                    encode(&rounds.search(&queries).await, &mut out);
                    Step::Ask
                }
                Step::Ask => match next_round(&mut rounds).await {
                    Ok(upstream) => Step::read(upstream),
                    Err(message) => {
                        encode(&rounds.answer.fail(&message), &mut out);
                        Step::Ask
                    }
                },
            };
            // Part of an event, or one without a counterpart.
            if !out.is_empty() {
                return Some((Ok(out.into()), (rounds, step)));
            }
        }
        None
    })
}

/// The next stream, or why there is none. The client has got a part of the response already.
async fn next_round<G: Gateway>(rounds: &mut Rounds<G>) -> Result<reqwest::Response, String> {
    let Ok(upstream) = rounds.ask().await else {
        return Err("the backend failed after a web search".to_owned());
    };
    let status = upstream.status();
    if status.is_success() {
        return Ok(upstream);
    }
    let error = collected(upstream).await.unwrap_or_default();
    let error: Value = serde_json::from_slice(&error).unwrap_or_default();
    let message = error["error"]["message"].as_str().map(str::to_owned);
    Err(message.unwrap_or_else(|| format!("the backend answered {status} after a web search")))
}

fn translate(answer: &mut Answer, event: &[u8], out: &mut Vec<u8>) {
    let Some(data) = data(event) else {
        // Comments keep the connection alive while the prompt is read.
        if event.starts_with(b":") && !answer.is_finished() && !answer.is_waiting() {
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
