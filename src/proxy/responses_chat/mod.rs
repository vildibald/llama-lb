//! Answers `/v1/responses` with an engine that only has `/v1/chat/completions`.
//!
//! State is not a concern here: the gateway keeps it for all engines, and what arrives has the whole
//! history in `input`.

mod answer;
mod citations;
mod code;
mod computer;
mod file_search;
mod images;
mod mcp;
mod request;
mod tools;

use std::{future::Future, sync::Arc, time::Duration};

use axum::body::Bytes;
use futures::{Stream, StreamExt, stream, stream::BoxStream};
use reqwest::header;
use serde_json::{Map, Value};
use tokio::time::timeout;

use self::answer::{Answer, HostedCall, Outcome};
pub use self::{
    code::{Executed, Made, Output, last_container, shortened, tool as code_tool},
    file_search::Options as FileSearch,
    images::{Drawn, Order, decoded, model as image_model},
    mcp::{McpCall, object, without_credentials},
    request::to_chat,
    tools::Hosted,
};
use super::{
    forward::{SendError, is_sse, new_id, send_error},
    mcp_client,
};
use crate::metrics::{Splitter, data};

/// Whole answers are collected before they are translated.
const MAX_WHOLE: usize = 32 << 20;
/// More pictures are not made for one response.
const MAX_PICTURES: usize = 4;
/// The base64 of all of them. They are together in the last event, which must not be larger than
/// what the relay and the storage take.
const MAX_PICTURE_BYTES: usize = 24 << 20;
/// More tools of MCP servers are not called for one response.
const MAX_MCP_CALLS: usize = 32;
/// How often clients hear something while a tool runs, so that proxies do not cut the connection.
const KEEP_ALIVE: Duration = Duration::from_secs(15);

/// Why the web cannot be searched when the gateway is not set up for it, or the key not allowed to.
pub const NO_SEARCH_ENGINE: &str = "`web_search` needs a search engine in the gateway's settings";
pub const NO_SEARCH_ALLOWED: &str = "the API key may not use `web_search`";

/// What it takes to run tools and to go on after that.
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

    /// Returns the parts of files that were found, or nothing if the search failed.
    fn search_files(
        &self,
        query: &str,
        options: &FileSearch,
    ) -> impl Future<Output = Option<Vec<Value>>> + Send;

    /// How many searches in files one response may take.
    fn max_file_searches(&self) -> usize;

    /// The container in which code runs, as far as this is known before.
    fn container(&self) -> String;

    /// Files that code has written there for earlier responses.
    fn made(&self) -> Vec<Made>;

    /// Runs Python code.
    fn run(&self, code: &str) -> impl Future<Output = Executed> + Send;

    /// How many times code may run for one response.
    fn max_runs(&self) -> usize;

    /// Makes a picture, or tells the model why there is none.
    fn draw(&self, order: Order) -> impl Future<Output = Result<Drawn, String>> + Send;

    /// Calls a tool of an MCP server.
    fn call(
        &self,
        call: &McpCall,
    ) -> impl Future<Output = Result<String, mcp_client::Error>> + Send;
}

/// Whether only a translated request can search the web here: because it offers the tool, or
/// because its history has searches, which engines do not know.
pub fn needs_search(request: &Map<String, Value>) -> bool {
    has(request, "tools", tools::is_web_search)
        || has(request, "input", |item| item["type"] == "web_search_call")
}

/// The same for making pictures.
pub fn needs_images(request: &Map<String, Value>) -> bool {
    has(request, "tools", images::is_tool)
        || has(request, "input", |item| {
            item["type"] == "image_generation_call"
        })
}

/// The same for searches in files.
pub fn needs_file_search(request: &Map<String, Value>) -> bool {
    has(request, "tools", file_search::is_tool) || has(request, "input", file_search::is_item)
}

/// The same for running code.
pub fn needs_code(request: &Map<String, Value>) -> bool {
    has(request, "tools", code::is_tool) || has(request, "input", code::is_item)
}

/// The tools that search in files.
pub fn file_search_tools(request: &Map<String, Value>) -> Vec<&Value> {
    let tools = request.get("tools").and_then(Value::as_array);
    let tools = tools.into_iter().flatten();
    tools.filter(|tool| file_search::is_tool(tool)).collect()
}

/// The same for tools of MCP servers.
pub fn needs_mcp(request: &Map<String, Value>) -> bool {
    has(request, "tools", mcp::is_tool) || has(request, "input", mcp::is_item)
}

/// Whether only a translated request can use the client's computer.
pub fn needs_computer(request: &Map<String, Value>) -> bool {
    has(request, "tools", computer::is_tool) || has(request, "input", computer::is_item)
}

fn has(request: &Map<String, Value>, field: &str, test: fn(&Value) -> bool) -> bool {
    let values = request.get(field).and_then(Value::as_array);
    values.is_some_and(|values| values.iter().any(test))
}

/// Turns the answer to a translated request into one to `request`. The response begins with the items
/// `before`, which are the last ones of the request. Errors stay as they are, because both formats
/// have the same ones.
///
/// # Errors
///
/// When an unstreamed answer is cut off or no chat completion. Nothing has reached the client then,
/// so another backend can be tried.
pub(super) async fn from_chat(
    upstream: reqwest::Response,
    request: &Map<String, Value>,
    before: Vec<Value>,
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
    let rounds = Rounds::new(request, before, gateway);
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

/// How many more calls may be run.
struct Left {
    all: usize,
    searches: usize,
    file_searches: usize,
    runs: usize,
    pictures: usize,
    mcp_calls: usize,
}

impl Left {
    const fn take(&mut self, call: &HostedCall) -> bool {
        let kind = match call {
            HostedCall::Search(_) => &mut self.searches,
            HostedCall::FileSearch(_) => &mut self.file_searches,
            HostedCall::Code(_) => &mut self.runs,
            HostedCall::Image(_) => &mut self.pictures,
            HostedCall::Mcp(_) => &mut self.mcp_calls,
        };
        let is_free = self.all > 0 && *kind > 0;
        if is_free {
            self.all -= 1;
            *kind -= 1;
        }
        is_free
    }
}

/// The outcomes of calls as they come, with the places of the calls in the output.
type Work = BoxStream<'static, (usize, Outcome)>;

/// The chat completions that make up one response.
struct Rounds<G> {
    answer: Answer,
    /// Grows by what the model did in each round. Empty if no tool runs here.
    request: Map<String, Value>,
    gateway: Arc<G>,
    left: Left,
    /// How much base64 of pictures still fits into the response.
    picture_bytes: usize,
    /// Whether a call was not run in this round because of a limit.
    is_over_limit: bool,
    /// Whether the model was told to stop calling tools.
    is_last: bool,
}

impl<G: Gateway> Rounds<G> {
    fn new(request: &Map<String, Value>, before: Vec<Value>, gateway: G) -> Self {
        let limit = request.get("max_tool_calls").and_then(Value::as_u64);
        let limit = limit.and_then(|limit| usize::try_from(limit).ok());
        let called = before.iter().filter(|item| item["type"] == "mcp_call");
        let called = called.count();
        let mut answer = Answer::new(request, before);
        if answer.has_code() {
            answer.set_container(gateway.container(), &gateway.made());
        }
        Self {
            request: if answer.has_hosted_tools() {
                request.clone()
            } else {
                Map::new()
            },
            answer,
            left: Left {
                all: limit.unwrap_or(usize::MAX).saturating_sub(called),
                searches: gateway.max_searches(),
                file_searches: gateway.max_file_searches(),
                runs: gateway.max_runs(),
                pictures: MAX_PICTURES,
                mcp_calls: MAX_MCP_CALLS.saturating_sub(called),
            },
            gateway: Arc::new(gateway),
            picture_bytes: MAX_PICTURE_BYTES,
            is_over_limit: false,
            is_last: false,
        }
    }

    /// Starts the calls of the completion that is over, up to the limit. Searches run at the same
    /// time, but pictures one after the other, because each takes a slot, and so do code and calls of
    /// MCP servers, because one can depend on what another has changed.
    fn start(&mut self) -> (Vec<Value>, Work) {
        let (mut searches, mut orders, mut calls) = (Vec::new(), Vec::new(), Vec::new());
        let (mut file_searches, mut codes) = (Vec::new(), Vec::new());
        let (mut started, mut skipped) = (Vec::new(), Vec::new());
        for (index, call) in self.answer.pending() {
            // If the model did not listen, it does not get another chance.
            if self.is_last || !self.left.take(call) {
                skipped.push((*index, Outcome::NotRun));
                continue;
            }
            started.push(*index);
            match call {
                HostedCall::Search(query) => searches.push((*index, query.clone())),
                HostedCall::FileSearch(query) => file_searches.push((*index, query.clone())),
                HostedCall::Code(code) => codes.push((*index, code.clone())),
                HostedCall::Image(wish) => {
                    let order = self.answer.images().order(&self.request, wish);
                    orders.push((*index, order));
                }
                HostedCall::Mcp(call) => calls.push((*index, call.clone())),
            }
        }
        self.is_over_limit = !skipped.is_empty();
        let mut events = Vec::new();
        for index in started {
            events.extend(self.answer.start_call(index));
        }

        let searches = stream::select(self.searches(searches), self.file_searches(file_searches));
        let pictures = stream::select(self.pictures(orders), self.codes(codes));
        let run = stream::select(stream::select(searches, pictures), self.calls(calls));
        (events, run.chain(stream::iter(skipped)).boxed())
    }

    fn searches(&self, searches: Vec<(usize, String)>) -> Work {
        let count = searches.len().max(1);
        let (gateway, domains) = (Arc::clone(&self.gateway), Arc::from(self.answer.domains()));
        stream::iter(searches)
            .map(move |(index, query)| {
                let (gateway, domains) = (Arc::clone(&gateway), Arc::<[String]>::clone(&domains));
                async move {
                    let found = gateway.search(&query, &domains).await;
                    let failed = || Outcome::Failed("the search failed".to_owned());
                    (index, found.map_or_else(failed, Outcome::Found))
                }
            })
            .buffered(count)
            .boxed()
    }

    fn file_searches(&self, searches: Vec<(usize, String)>) -> Work {
        let count = searches.len().max(1);
        let (gateway, options) = (Arc::clone(&self.gateway), Arc::clone(self.answer.files()));
        stream::iter(searches)
            .map(move |(index, query)| {
                let (gateway, options) = (Arc::clone(&gateway), Arc::clone(&options));
                async move {
                    let found = gateway.search_files(&query, &options).await;
                    let failed = || Outcome::Failed("the search failed".to_owned());
                    (index, found.map_or_else(failed, Outcome::Found))
                }
            })
            .buffered(count)
            .boxed()
    }

    fn pictures(&self, orders: Vec<(usize, Result<Order, String>)>) -> Work {
        let gateway = Arc::clone(&self.gateway);
        let pictures = stream::iter(orders).then(move |(index, order)| {
            let gateway = Arc::clone(&gateway);
            async move {
                let drawn = match order {
                    Ok(order) => gateway.draw(order).await,
                    Err(why) => Err(why),
                };
                (index, drawn.map_or_else(Outcome::Failed, Outcome::Drawn))
            }
        });
        pictures.boxed()
    }

    fn codes(&self, codes: Vec<(usize, String)>) -> Work {
        let gateway = Arc::clone(&self.gateway);
        let codes = stream::iter(codes).then(move |(index, code)| {
            let gateway = Arc::clone(&gateway);
            async move { (index, Outcome::Ran(gateway.run(&code).await)) }
        });
        codes.boxed()
    }

    fn calls(&self, calls: Vec<(usize, McpCall)>) -> Work {
        let gateway = Arc::clone(&self.gateway);
        let calls = stream::iter(calls).then(move |(index, call)| {
            let gateway = Arc::clone(&gateway);
            async move { (index, Outcome::Called(gateway.call(&call).await)) }
        });
        calls.boxed()
    }

    fn finish(&mut self, index: usize, mut outcome: Outcome) -> Vec<Value> {
        if let Outcome::Drawn(drawn) = &outcome {
            if let Some(left) = self.picture_bytes.checked_sub(drawn.data.len()) {
                self.picture_bytes = left;
            } else {
                let why = "the picture is too large for the response; a smaller size or jpeg as \
                           `output_format` may help";
                outcome = Outcome::Failed(why.to_owned());
            }
        }
        if let Outcome::Ran(Executed {
            output: Ok(output), ..
        }) = &mut outcome
        {
            let count = output.images.len();
            output.images.retain(|image| {
                let left = self.picture_bytes.checked_sub(image.len());
                self.picture_bytes = left.unwrap_or(self.picture_bytes);
                left.is_some()
            });
            let left_out = count - output.images.len();
            if left_out > 0 {
                output.note(&format!(
                    "Figures that the user does not see, as they are too large: {left_out}"
                ));
            }
        }
        self.answer.finish_hosted(index, outcome)
    }

    /// Asks the engine again, now that it can know the results.
    async fn ask(&mut self) -> Result<reqwest::Response, SendError> {
        mcp::append(&mut self.request, self.answer.take_round());
        if self.is_over_limit {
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
        let chat = to_chat(&self.request, &Hosted::ALL);
        let chat = chat.map_err(|error| SendError::Lost(error.to_string()))?;
        self.gateway.ask(chat).await
    }
}

/// Tools of MCP servers in a request, before any backend is asked.
pub struct Preparation {
    /// The request with the items, so that it can be translated.
    pub request: Map<String, Value>,
    /// The first items of the response.
    pub items: Vec<Value>,
}

impl Preparation {
    pub fn new(request: &Map<String, Value>) -> Self {
        Self {
            request: request.clone(),
            items: Vec::new(),
        }
    }

    /// The labels of the servers whose tools are to be listed.
    pub fn unlisted(&self) -> Vec<String> {
        mcp::unlisted(&self.request)
    }

    pub fn list(&mut self, label: &str, tools: &[Value]) {
        self.add(mcp::list_item(label, tools));
    }

    /// Runs what the user has approved, each call once.
    ///
    /// # Errors
    ///
    /// If the history is wrong. Failed calls are for the model.
    pub async fn run_approved<F>(
        &mut self,
        call: impl Fn(McpCall) -> F,
    ) -> Result<(), request::Unsupported>
    where
        F: Future<Output = Result<String, mcp_client::Error>>,
    {
        for approved in mcp::approved(&self.request)? {
            let result = if approved.is_allowed {
                call(approved.call.clone()).await
            } else {
                Err(mcp_client::Error::not_allowed())
            };
            let id = new_id("mcp_").into();
            let mut item = mcp::finished(&id, &approved.call, Some(result));
            item["approval_request_id"] = approved.id.into();
            self.add(item);
        }
        Ok(())
    }

    fn add(&mut self, item: Value) {
        self.items.push(item.clone());
        mcp::append(&mut self.request, [item]);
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
            let (_, mut work) = rounds.start();
            while let Some((index, outcome)) = work.next().await {
                rounds.finish(index, outcome);
            }
            rounds.answer.finish_calls(rounds.is_last)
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
    Run(Work),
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
                        let (events, work) = rounds.start();
                        encode(&events, &mut out);
                        Step::Run(work)
                    } else {
                        Step::Read(upstream, splitter)
                    }
                }
                Step::Run(mut work) => match timeout(KEEP_ALIVE, work.next()).await {
                    Ok(Some((index, outcome))) => {
                        encode(&rounds.finish(index, outcome), &mut out);
                        Step::Run(work)
                    }
                    Ok(None) => {
                        encode(&rounds.answer.finish_calls(rounds.is_last), &mut out);
                        Step::Ask
                    }
                    Err(_) => {
                        out.extend_from_slice(b": keep-alive\n\n");
                        Step::Run(work)
                    }
                },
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
        return Err("the backend failed after a tool call".to_owned());
    };
    let status = upstream.status();
    if status.is_success() {
        return Ok(upstream);
    }
    let error = collected(upstream).await.unwrap_or_default();
    let error: Value = serde_json::from_slice(&error).unwrap_or_default();
    let message = error["error"]["message"].as_str().map(str::to_owned);
    Err(message.unwrap_or_else(|| format!("the backend answered {status} after a tool call")))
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
