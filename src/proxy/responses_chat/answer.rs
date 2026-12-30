//! Answers: from `/v1/chat/completions` to `/v1/responses`.

use std::{collections::HashMap, sync::Arc};

use serde_json::{Map, Value, json};

use super::{
    citations::{Source, citations, sources},
    code::{self, Executed, Made},
    computer::Screen,
    file_search,
    images::{self, Drawn, Options, Wish},
    mcp::{self, McpCall},
    tools::{self, Functions, Hosted, Tool, ToolKind},
};
use crate::{
    db::now_ms,
    proxy::{forward::new_id, mcp_client::Error},
};

/// Builds a response from the pieces of a chat completion. An unstreamed one is a single piece.
///
/// If the model uses tools that run here, there are several completions, one after the other. When
/// one is over, [`Answer::is_waiting`] tells that its calls are to be run, and unless the response
/// is finished after that, the next completion follows.
pub struct Answer {
    /// The response without what is only known at the end.
    response: Value,
    /// Number of the next event.
    sequence: u64,
    is_started: bool,
    is_finished: bool,
    /// Items from before the first completion, until they are announced.
    before: Vec<Value>,
    /// Finished items, and running ones as they were announced.
    output: Vec<Value>,
    /// The text that is being written.
    writing: Option<Writing>,
    /// Calls can take turns, so they are all open until the end.
    calls: Vec<Call>,
    /// What the functions of the chat stand for.
    tools: HashMap<String, Tool>,
    /// The only domains to search, if there are any.
    domains: Vec<String>,
    /// Whether the client wants to know the sources of each search.
    lists_sources: bool,
    /// What the model may cite.
    sources: Vec<Source>,
    /// Files that code has written and no text has linked yet.
    unlinked: Vec<Source>,
    /// Where code runs.
    container: String,
    /// Where to search in files, and how.
    files: Arc<file_search::Options>,
    /// How the client has set up the image generation.
    images: Options,
    /// What the model sees of the client's computer.
    screen: Screen,
    /// Calls to be run here, with their places in the output.
    pending: Vec<(usize, HostedCall)>,
    /// Where the items of this completion begin.
    first_item: usize,
    finish_reason: Option<String>,
    usage: Tally,
    /// The engine's own measurements, for the metrics.
    timings: Tally,
}

/// A call of a tool that runs here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostedCall {
    /// What to search for.
    Search(String),
    /// What to search for in files.
    FileSearch(String),
    /// Python.
    Code(String),
    Image(Wish),
    Mcp(McpCall),
}

/// What came out of a call.
#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    Found(Vec<Value>),
    Drawn(Drawn),
    Ran(Executed),
    Called(Result<String, Error>),
    /// Why it failed, which the model gets to know about pictures.
    Failed(String),
    /// The limit was reached.
    NotRun,
}

/// Numbers of all completions.
#[derive(Default)]
struct Tally {
    /// Those of the finished completions.
    before: Value,
    /// The latest of this completion.
    current: Value,
}

impl Tally {
    fn finish_round(&mut self) {
        let current = self.current.take();
        if self.before.is_object() {
            add(&mut self.before, &current);
        } else {
            self.before = current;
        }
    }

    fn total(&mut self) -> Value {
        self.finish_round();
        self.before.take()
    }
}

/// Adds up all numbers. What is only in one of them stays.
fn add(total: &mut Value, more: &Value) {
    match (&mut *total, more) {
        (Value::Object(total), Value::Object(more)) => {
            for (name, value) in more {
                add(total.entry(name.clone()).or_insert(Value::Null), value);
            }
        }
        (Value::Number(a), Value::Number(b)) => {
            *total = match (a.as_u64(), b.as_u64()) {
                (Some(a), Some(b)) => (a + b).into(),
                _ => (a.as_f64().unwrap_or(0.0) + b.as_f64().unwrap_or(0.0)).into(),
            };
        }
        (_, Value::Null) => {}
        (total, more) => total.clone_from(more),
    }
}

/// Makes the speeds right again after the numbers were added up.
fn correct_speeds(timings: &mut Value, latest: &Value) {
    for kind in ["prompt", "predicted"] {
        let number = |what: &str| timings[format!("{kind}_{what}")].as_f64();
        let speed = match (number("n"), number("ms")) {
            (Some(n), Some(ms)) if ms > 0.0 => Some((n * 1000.0 / ms, ms / n)),
            _ => None,
        };
        for (what, value) in [
            ("per_second", speed.map(|speed| speed.0)),
            ("per_token_ms", speed.map(|speed| speed.1)),
        ] {
            let name = format!("{kind}_{what}");
            if !timings[&name].is_null() {
                timings[&name] = value.map_or_else(|| latest[&name].clone(), Value::from);
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Reasoning,
    Text,
    Refusal,
}

struct Writing {
    kind: Kind,
    /// Place in the output.
    index: usize,
    text: String,
    logprobs: Vec<Value>,
}

struct Call {
    /// How the engine numbers it.
    number: u64,
    /// Place in the output. Unset until the name is known, which clients need first.
    index: Option<usize>,
    id: Option<String>,
    name: String,
    arguments: String,
}

impl Kind {
    fn item(self, id: &Value, status: &str, part: Option<Value>) -> Value {
        let content = Value::from_iter(part);
        if self == Self::Reasoning {
            json!({"id": id, "type": "reasoning", "status": status, "summary": [], "content": content})
        } else {
            json!({"id": id, "type": "message", "status": status, "role": "assistant", "content": content})
        }
    }

    fn part(self, text: &str, annotations: &[Value], logprobs: &[Value]) -> Value {
        match self {
            Self::Reasoning => json!({"type": "reasoning_text", "text": text}),
            Self::Text => {
                json!({"type": "output_text", "text": text, "annotations": annotations, "logprobs": logprobs})
            }
            Self::Refusal => json!({"type": "refusal", "refusal": text}),
        }
    }

    const fn event(self) -> &'static str {
        match self {
            Self::Reasoning => "response.reasoning_text",
            Self::Text => "response.output_text",
            Self::Refusal => "response.refusal",
        }
    }
}

impl Call {
    fn for_server(&self, tool: Tool) -> McpCall {
        McpCall {
            server: tool.namespace.unwrap_or_default(),
            tool: tool.name,
            arguments: self.arguments.clone(),
        }
    }

    /// `written` is the arguments, or the input of a custom tool.
    fn item(&self, id: &Value, status: &str, tool: &Tool, written: &str) -> Value {
        let (kind, field) = if tool.kind == ToolKind::Custom {
            ("custom_tool_call", "input")
        } else {
            ("function_call", "arguments")
        };
        let mut item = json!({
            "id": id, "type": kind, "status": status, "call_id": self.id, "name": tool.name,
            field: written,
        });
        if let Some(namespace) = &tool.namespace {
            item["namespace"] = namespace.as_str().into();
        }
        item
    }
}

impl Answer {
    /// `request` is what the client asked for, since a response repeats most of it.
    pub fn new(request: &Map<String, Value>, before: Vec<Value>) -> Self {
        let set = |name: &str| request.get(name).filter(|value| !value.is_null());
        let or = |name: &str, default: Value| set(name).cloned().unwrap_or(default);
        let reasoning = |name: &str| set("reasoning").map(|reasoning| reasoning[name].clone());
        let format = set("text").map(|text| &text["format"]);
        let format = format.filter(|format| !format.is_null());
        let mut response = json!({
            "id": new_id("resp_"),
            "object": "response",
            "created_at": now_ms() / 1000,
            "status": "in_progress",
            "background": false,
            "error": null,
            "incomplete_details": null,
            "instructions": set("instructions"),
            "max_output_tokens": set("max_output_tokens"),
            "metadata": or("metadata", json!({})),
            "model": set("model"),
            "output": [],
            "parallel_tool_calls": or("parallel_tool_calls", true.into()),
            "previous_response_id": null,
            "reasoning": {"effort": reasoning("effort"), "summary": reasoning("summary")},
            "store": false,
            "temperature": set("temperature"),
            "text": {"format": format.cloned().unwrap_or_else(|| json!({"type": "text"}))},
            "tool_choice": or("tool_choice", "auto".into()),
            "tools": or("tools", json!([])),
            "top_p": set("top_p"),
            "truncation": or("truncation", "disabled".into()),
            "usage": null,
        });
        mcp::without_credentials(&mut response);
        // A request with others was not translated.
        let tools = tools::functions(request, &Hosted::ALL).ok();
        let Functions {
            tools,
            domains,
            files,
            images,
            computer,
            ..
        } = tools.unwrap_or_default();
        let included = set("include").and_then(Value::as_array);
        let lists_sources =
            included.is_some_and(|i| i.iter().any(|i| i == "web_search_call.action.sources"));
        let history = set("input").and_then(Value::as_array);
        let history = history.map_or(&[][..], Vec::as_slice);
        let has_computer = tools.values().any(|tool| tool.kind == ToolKind::Computer);
        let seen = if has_computer { history } else { &[] };
        Self {
            response,
            sequence: 0,
            is_started: false,
            is_finished: false,
            first_item: before.len(),
            before,
            output: Vec::new(),
            writing: None,
            calls: Vec::new(),
            tools,
            domains,
            lists_sources,
            sources: history.iter().flat_map(sources).collect(),
            unlinked: Vec::new(),
            container: String::new(),
            files: Arc::new(files),
            images,
            screen: Screen::after(seen, computer),
            pending: Vec::new(),
            finish_reason: None,
            usage: Tally::default(),
            timings: Tally::default(),
        }
    }

    /// Whether the terminal event was made. Nothing may follow it.
    pub const fn is_finished(&self) -> bool {
        self.is_finished
    }

    /// Whether the completion is over and there are calls to be run here.
    pub const fn is_waiting(&self) -> bool {
        !self.pending.is_empty()
    }

    pub fn has_hosted_tools(&self) -> bool {
        let mut tools = self.tools.values();
        tools.any(|tool| {
            matches!(
                tool.kind,
                ToolKind::WebSearch
                    | ToolKind::FileSearch
                    | ToolKind::Code
                    | ToolKind::Image
                    | ToolKind::Mcp { .. }
            )
        })
    }

    pub fn has_code(&self) -> bool {
        self.tools.values().any(|tool| tool.kind == ToolKind::Code)
    }

    /// Tells where code runs, and which files the model may link there.
    pub fn set_container(&mut self, container: String, files: &[Made]) {
        // Those of another one are gone.
        for sources in [&mut self.sources, &mut self.unlinked] {
            sources.retain(|source| {
                !matches!(source, Source::Made { container: other, .. } if *other != container)
            });
        }
        self.container = container;
        for file in files {
            let file = self.made(file);
            if !self.sources.contains(&file) {
                self.sources.push(file);
            }
        }
    }

    fn made(&self, file: &Made) -> Source {
        Source::Made {
            container: self.container.clone(),
            id: file.id.clone(),
            path: file.path.clone(),
        }
    }

    pub const fn files(&self) -> &Arc<file_search::Options> {
        &self.files
    }

    pub const fn images(&self) -> &Options {
        &self.images
    }

    pub fn domains(&self) -> &[String] {
        &self.domains
    }

    /// Takes an unstreamed completion; none if it is none.
    pub fn whole(&mut self, completion: &Value) -> Option<Vec<Value>> {
        let choice = &completion["choices"][0];
        if !choice["message"].is_object() {
            return None;
        }
        let mut chunk = completion.clone();
        chunk["choices"] = json!([{
            "delta": choice["message"],
            "logprobs": choice["logprobs"],
            "finish_reason": choice["finish_reason"],
        }]);
        self.chunk(&chunk);
        Some(self.end())
    }

    /// The events for a chunk of a stream.
    pub fn chunk(&mut self, chunk: &Value) -> Vec<Value> {
        let mut events = Vec::new();
        if self.is_finished || self.is_waiting() {
            return events;
        }
        if !chunk["error"].is_null() {
            let message = chunk["error"]["message"].as_str();
            return self.fail(message.unwrap_or("the backend returned an error"));
        }
        self.start(chunk, &mut events);
        for (name, kept) in [("usage", &mut self.usage), ("timings", &mut self.timings)] {
            if chunk[name].is_object() {
                kept.current.clone_from(&chunk[name]);
            }
        }
        let choice = &chunk["choices"][0];
        let delta = &choice["delta"];
        // Engines use either name, and some both.
        let reasoning = [&delta["reasoning_content"], &delta["reasoning"]];
        let reasoning = reasoning.into_iter().find_map(Value::as_str);
        self.write(Kind::Reasoning, reasoning, &Value::Null, &mut events);
        let logprobs = &choice["logprobs"]["content"];
        self.write(Kind::Text, delta["content"].as_str(), logprobs, &mut events);
        let refusal = delta["refusal"].as_str();
        self.write(Kind::Refusal, refusal, &Value::Null, &mut events);
        for (i, call) in delta["tool_calls"]
            .as_array()
            .into_iter()
            .flatten()
            .enumerate()
        {
            self.call(call, i as u64, &mut events);
        }
        if let Some(reason) = choice["finish_reason"].as_str() {
            self.finish_reason = Some(reason.to_owned());
        }
        events
    }

    /// The stream is over. Without a reason to finish, it was cut off.
    pub fn eof(&mut self) -> Vec<Value> {
        if self.finish_reason.is_some() {
            self.end()
        } else {
            self.fail("the upstream response ended without a finish reason")
        }
    }

    /// The completion is complete.
    pub fn end(&mut self) -> Vec<Value> {
        if self.is_finished || self.is_waiting() {
            return Vec::new();
        }
        if self.calls.iter().any(|call| call.name.is_empty()) {
            return self.fail("the backend returned a tool call without a name");
        }
        let mut events = Vec::new();
        self.start(&Value::Null, &mut events);
        let reason = match self.finish_reason.as_deref() {
            Some("length") => Some("max_output_tokens"),
            Some("content_filter") => Some("content_filter"),
            _ => None,
        };
        let status = if reason.is_some() {
            "incomplete"
        } else {
            "completed"
        };
        // Only the last item was cut off.
        let written = if self.calls.is_empty() {
            status
        } else {
            "completed"
        };
        let is_last = self.calls.is_empty();
        self.finish_writing(written, is_last, &mut events);
        let calls = std::mem::take(&mut self.calls);
        self.use_computer(&calls, reason.is_none(), &mut events);
        for (i, call) in calls.iter().enumerate() {
            let is_last = i + 1 == calls.len();
            if self.tool(&call.name).kind == ToolKind::Computer {
                continue;
            }
            if call.index.is_none() {
                self.ask_for_approval(call, reason.is_none(), &mut events);
                continue;
            }
            if reason.is_none()
                && let Some(index) = call.index
                && let Some(hosted) = self.hosted_call(call)
            {
                self.pending.push((index, hosted));
                continue;
            }
            self.finish_call(
                call,
                if is_last { status } else { "completed" },
                &mut events,
            );
        }
        self.response["incomplete_details"] =
            reason.map_or(Value::Null, |reason| json!({"reason": reason}));
        if !self.is_waiting() {
            events.push(self.terminal(status));
        }
        events
    }

    /// What the tool that runs here is to do, if it is one.
    fn hosted_call(&self, call: &Call) -> Option<HostedCall> {
        let tool = self.tool(&call.name);
        match tool.kind {
            ToolKind::WebSearch => Some(HostedCall::Search(tools::query(&call.arguments))),
            ToolKind::FileSearch => Some(HostedCall::FileSearch(tools::query(&call.arguments))),
            ToolKind::Code => Some(HostedCall::Code(code::written(&call.arguments))),
            ToolKind::Image => Some(HostedCall::Image(Wish::read(&call.arguments))),
            ToolKind::Mcp { .. } => Some(HostedCall::Mcp(call.for_server(tool))),
            ToolKind::Function | ToolKind::Custom | ToolKind::Computer => None,
        }
    }

    /// Adds what the client is to do on its computer. Nothing of a turn that was cut off is done.
    fn use_computer(&mut self, calls: &[Call], is_whole: bool, events: &mut Vec<Value>) {
        let calls = calls
            .iter()
            .filter(|call| self.tool(&call.name).kind == ToolKind::Computer);
        let id = |call: &Call| call.id.clone().unwrap_or_else(|| new_id("call_"));
        let calls: Vec<_> = calls
            .map(|call| (id(call), call.arguments.as_str()))
            .collect();
        let items = match calls.first() {
            Some((id, _)) if !is_whole => vec![self.screen.cut_off(id)],
            _ => self.screen.items(&calls),
        };
        for item in items {
            let index = self.add_item(&item, events);
            self.finish_item(index, &item, events);
        }
    }

    /// Adds the request for an approval. A call that was cut off cannot be approved.
    fn ask_for_approval(&mut self, call: &Call, is_whole: bool, events: &mut Vec<Value>) {
        let call = call.for_server(self.tool(&call.name));
        let item = if is_whole {
            mcp::approval_request(&call)
        } else {
            mcp::finished(&new_id("mcp_").into(), &call, None)
        };
        let index = self.add_item(&item, events);
        self.finish_item(index, &item, events);
    }

    /// The calls to be run, with their places in the output.
    pub fn pending(&self) -> &[(usize, HostedCall)] {
        &self.pending
    }

    /// Announces that a pending call is run.
    pub fn start_call(&mut self, index: usize) -> Vec<Value> {
        let mut calls = self.pending.iter();
        let Some((_, call)) = calls.find(|(place, _)| *place == index) else {
            return Vec::new();
        };
        let state = match call {
            HostedCall::Search(_) => "web_search_call.searching",
            HostedCall::FileSearch(_) => "file_search_call.searching",
            HostedCall::Code(code) => {
                let code = code.clone();
                let mut events = self.code_events(index, &code);
                events.push(self.hosted_event("code_interpreter_call.interpreting", index));
                return events;
            }
            HostedCall::Image(_) => "image_generation_call.generating",
            HostedCall::Mcp(call) => {
                let fields = json!({
                    "item_id": self.output[index]["id"], "output_index": index,
                    "arguments": call.arguments,
                });
                return vec![self.event("response.mcp_call_arguments.done", fields)];
            }
        };
        vec![self.hosted_event(state, index)]
    }

    /// The code is inside of the arguments, so it is only known at the end.
    fn code_events(&mut self, index: usize, code: &str) -> Vec<Value> {
        let id = self.output[index]["id"].clone();
        let mut events = Vec::new();
        for (kind, field) in [("delta", "delta"), ("done", "code")] {
            let fields = json!({"item_id": id, "output_index": index, field: code});
            events.push(self.event(
                &format!("response.code_interpreter_call_code.{kind}"),
                fields,
            ));
        }
        events
    }

    /// Takes what came out of a pending call.
    pub fn finish_hosted(&mut self, index: usize, outcome: Outcome) -> Vec<Value> {
        let mut events = Vec::new();
        let Some(place) = self.pending.iter().position(|(place, _)| *place == index) else {
            return events;
        };
        match self.pending.remove(place).1 {
            HostedCall::Search(query) => {
                let (status, results) = match outcome {
                    Outcome::Found(results) => ("completed", Some(results)),
                    Outcome::NotRun => ("incomplete", None),
                    _ => ("failed", None),
                };
                if results.is_some() {
                    events.push(self.hosted_event("web_search_call.completed", index));
                }
                self.finish_search(index, &query, status, results, &mut events);
            }
            HostedCall::FileSearch(query) => {
                self.finish_file_search(index, &query, outcome, &mut events);
            }
            HostedCall::Code(code) => self.finish_code(index, &code, outcome, &mut events),
            HostedCall::Image(wish) => self.finish_image(index, &wish, outcome, &mut events),
            HostedCall::Mcp(call) => self.finish_mcp(index, &call, outcome, &mut events),
        }
        events
    }

    /// All pending calls have their outcomes. The response is finished if the client has to answer
    /// calls, or if it is the `last` completion.
    pub fn finish_calls(&mut self, is_last: bool) -> Vec<Value> {
        let mut round = self.output[self.first_item..].iter();
        let is_for_client = round.any(|item| {
            matches!(
                item["type"].as_str(),
                Some(
                    "function_call" | "custom_tool_call" | "computer_call" | "mcp_approval_request"
                )
            )
        });
        if is_for_client || is_last {
            return vec![self.terminal("completed")];
        }
        self.finish_reason = None;
        self.usage.finish_round();
        self.finish_timings();
        Vec::new()
    }

    /// The items of the completion that is over. The next one builds on them.
    pub fn take_round(&mut self) -> Vec<Value> {
        let first = std::mem::replace(&mut self.first_item, self.output.len());
        self.output[first..].to_vec()
    }

    fn finish_timings(&mut self) {
        let latest = self.timings.current.clone();
        let is_first = !self.timings.before.is_object();
        self.timings.finish_round();
        // The engine's own numbers are better as long as there is nothing to add.
        if !is_first && latest.is_object() {
            correct_speeds(&mut self.timings.before, &latest);
        }
    }

    fn hosted_event(&mut self, state: &str, index: usize) -> Value {
        let fields = json!({"item_id": self.output[index]["id"], "output_index": index});
        self.event(&format!("response.{state}"), fields)
    }

    fn finish_file_search(
        &mut self,
        index: usize,
        query: &str,
        outcome: Outcome,
        events: &mut Vec<Value>,
    ) {
        let (status, results) = match outcome {
            Outcome::Found(results) => ("completed", Some(results)),
            Outcome::NotRun => ("incomplete", None),
            _ => ("failed", None),
        };
        if results.is_some() {
            events.push(self.hosted_event("file_search_call.completed", index));
        }
        let item = file_search::item(&self.output[index]["id"], status, query, results.as_deref());
        self.sources.extend(sources(&item));
        self.finish_item(index, &item, events);
    }

    fn finish_code(&mut self, index: usize, code: &str, outcome: Outcome, events: &mut Vec<Value>) {
        let output = if let Outcome::Ran(ran) = outcome {
            self.set_container(ran.container, &[]);
            Some(ran.output)
        } else {
            None
        };
        if let Some(Ok(output)) = &output {
            events.push(self.hosted_event("code_interpreter_call.completed", index));
            for file in &output.files {
                let file = self.made(file);
                for sources in [&mut self.sources, &mut self.unlinked] {
                    if !sources.contains(&file) {
                        sources.push(file.clone());
                    }
                }
            }
        }
        let id = &self.output[index]["id"];
        let item = code::finished(id, code, &self.container, output.as_ref());
        self.finish_item(index, &item, events);
    }

    fn finish_image(
        &mut self,
        index: usize,
        wish: &Wish,
        outcome: Outcome,
        events: &mut Vec<Value>,
    ) {
        let id = &self.output[index]["id"];
        let why = match outcome {
            Outcome::Drawn(drawn) => {
                let item = images::made(id, wish, &self.images, drawn);
                events.push(self.hosted_event("image_generation_call.completed", index));
                self.finish_item(index, &item, events);
                return;
            }
            Outcome::Failed(why) => why,
            Outcome::Found(_) | Outcome::Ran(_) | Outcome::Called(_) | Outcome::NotRun => {
                "the limit of this response is reached; answer without it".to_owned()
            }
        };
        let item = images::failed(id, wish, &self.images, &why);
        self.finish_item(index, &item, events);
    }

    fn finish_mcp(
        &mut self,
        index: usize,
        call: &McpCall,
        outcome: Outcome,
        events: &mut Vec<Value>,
    ) {
        let result = match outcome {
            Outcome::Called(result) => {
                let state = if result.is_ok() {
                    "completed"
                } else {
                    "failed"
                };
                events.push(self.hosted_event(&format!("mcp_call.{state}"), index));
                Some(result)
            }
            _ => None,
        };
        let item = mcp::finished(&self.output[index]["id"], call, result);
        self.finish_item(index, &item, events);
    }

    fn finish_search(
        &mut self,
        index: usize,
        query: &str,
        status: &str,
        results: Option<Vec<Value>>,
        events: &mut Vec<Value>,
    ) {
        let mut item = search_item(&self.output[index]["id"], status, query);
        if let Some(results) = results {
            if self.lists_sources {
                let sources = results
                    .iter()
                    .map(|r| json!({"type": "url", "url": r["url"]}));
                item["action"]["sources"] = sources.collect();
            }
            // Always, because the next request needs them, also from clients that keep the history
            // themselves.
            item["results"] = results.into();
        }
        self.sources.extend(sources(&item));
        self.finish_item(index, &item, events);
    }

    /// Ends the response with an error.
    pub fn fail(&mut self, message: &str) -> Vec<Value> {
        let mut events = Vec::new();
        if self.is_finished {
            return events;
        }
        self.start(&Value::Null, &mut events);
        for item in &mut self.output {
            if item["status"] != "in_progress" {
                continue;
            }
            if item["type"] == "image_generation_call" {
                *item = images::failed(&item["id"], &Wish::default(), &self.images, message);
            } else {
                item["status"] = "incomplete".into();
            }
        }
        self.response["error"] = json!({"code": "server_error", "message": message});
        events.push(self.terminal("failed"));
        events
    }

    fn event(&mut self, kind: &str, fields: Value) -> Value {
        let mut event = json!({"type": kind, "sequence_number": self.sequence});
        self.sequence += 1;
        if let (Some(event), Value::Object(fields)) = (event.as_object_mut(), fields) {
            event.extend(fields);
        }
        event
    }

    fn start(&mut self, chunk: &Value, events: &mut Vec<Value>) {
        if self.is_started {
            return;
        }
        self.is_started = true;
        if let Some(model) = chunk["model"].as_str().filter(|model| !model.is_empty()) {
            self.response["model"] = model.into();
        }
        for kind in ["response.created", "response.in_progress"] {
            let response = self.response.clone();
            events.push(self.event(kind, json!({"response": response})));
        }
        for item in std::mem::take(&mut self.before) {
            self.announce(&item, events);
        }
    }

    /// Makes the events of an item that was made before the first completion.
    fn announce(&mut self, item: &Value, events: &mut Vec<Value>) {
        let mut started = item.clone();
        let kind = if item["type"] == "mcp_list_tools" {
            started["tools"] = json!([]);
            "mcp_list_tools"
        } else {
            for (field, value) in [
                ("status", json!("in_progress")),
                ("output", Value::Null),
                ("error", Value::Null),
            ] {
                started[field] = value;
            }
            "mcp_call"
        };
        let index = self.add_item(&started, events);
        events.push(self.hosted_event(&format!("{kind}.in_progress"), index));
        let is_good = item["error"].is_null();
        let state = if is_good { "completed" } else { "failed" };
        events.push(self.hosted_event(&format!("{kind}.{state}"), index));
        self.finish_item(index, item, events);
    }

    fn terminal(&mut self, status: &str) -> Value {
        self.is_finished = true;
        self.response["status"] = status.into();
        self.response["output"] = std::mem::take(&mut self.output).into();
        self.response["usage"] = usage(&self.usage.total());
        let mut fields = json!({"response": self.response.take()});
        self.finish_timings();
        if self.timings.before.is_object() {
            fields["timings"] = self.timings.before.take();
        }
        self.event(&format!("response.{status}"), fields)
    }

    /// Announces an item and returns its place in the output.
    fn add_item(&mut self, item: &Value, events: &mut Vec<Value>) -> usize {
        let index = self.output.len();
        self.output.push(item.clone());
        let fields = json!({"output_index": index, "item": item});
        events.push(self.event("response.output_item.added", fields));
        index
    }

    fn finish_item(&mut self, index: usize, item: &Value, events: &mut Vec<Value>) {
        self.output[index] = item.clone();
        let fields = json!({"output_index": index, "item": item});
        events.push(self.event("response.output_item.done", fields));
    }

    /// The tool behind a function. Models sometimes make up others, which the client has to refuse.
    fn tool(&self, name: &str) -> Tool {
        self.tools.get(name).cloned().unwrap_or_else(|| Tool {
            namespace: None,
            name: name.to_owned(),
            kind: ToolKind::Function,
        })
    }

    fn write(&mut self, kind: Kind, text: Option<&str>, logprobs: &Value, events: &mut Vec<Value>) {
        let Some(text) = text.filter(|text| !text.is_empty()) else {
            return;
        };
        if self.writing.as_ref().is_some_and(|w| w.kind != kind) {
            self.finish_writing("completed", false, events);
        }
        if self.writing.is_none() {
            let prefix = if kind == Kind::Reasoning {
                "rs_"
            } else {
                "msg_"
            };
            let item = kind.item(&new_id(prefix).into(), "in_progress", None);
            let id = item["id"].clone();
            let index = self.add_item(&item, events);
            let fields = json!({
                "item_id": id, "output_index": index, "content_index": 0, "part": kind.part("", &[], &[]),
            });
            events.push(self.event("response.content_part.added", fields));
            self.writing = Some(Writing {
                kind,
                index,
                text: String::new(),
                logprobs: Vec::new(),
            });
        }
        let Some(writing) = &mut self.writing else {
            return;
        };
        writing.text.push_str(text);
        let index = writing.index;
        let mut fields = json!({
            "item_id": self.output[index]["id"], "output_index": index, "content_index": 0, "delta": text,
        });
        if kind == Kind::Text {
            let logprobs = logprobs.as_array().cloned().unwrap_or_default();
            writing.logprobs.extend_from_slice(&logprobs);
            fields["logprobs"] = logprobs.into();
        }
        events.push(self.event(&format!("{}.delta", kind.event()), fields));
    }

    /// `is_last` tells that nothing follows, so the text has to give what was not linked before.
    fn finish_writing(&mut self, status: &str, is_last: bool, events: &mut Vec<Value>) {
        let Some(writing) = self.writing.take() else {
            return;
        };
        let (kind, index) = (writing.kind, writing.index);
        let id = self.output[index]["id"].clone();
        let place = json!({"item_id": id, "output_index": index, "content_index": 0});
        let citations = if kind == Kind::Text {
            let given = if is_last { &self.unlinked[..] } else { &[] };
            let found = citations(&writing.text, &self.sources, given);
            self.unlinked.retain(|source| {
                let Source::Made { id, .. } = source else {
                    return true;
                };
                !found.iter().any(|citation| citation["file_id"] == *id)
            });
            found
        } else {
            Vec::new()
        };
        for (i, citation) in citations.iter().enumerate() {
            let mut fields = place.clone();
            fields["annotation_index"] = i.into();
            fields["annotation"] = citation.clone();
            events.push(self.event("response.output_text.annotation.added", fields));
        }
        let part = kind.part(&writing.text, &citations, &writing.logprobs);
        let mut fields = place.clone();
        let name = if kind == Kind::Refusal {
            "refusal"
        } else {
            "text"
        };
        fields[name] = writing.text.into();
        if kind == Kind::Text {
            fields["logprobs"] = writing.logprobs.into();
        }
        events.push(self.event(&format!("{}.done", kind.event()), fields));
        let mut fields = place;
        fields["part"] = part.clone();
        events.push(self.event("response.content_part.done", fields));
        self.finish_item(index, &kind.item(&id, status, Some(part)), events);
    }

    /// Takes a piece of a tool call, which is the `position`th in its chunk.
    fn call(&mut self, piece: &Value, position: u64, events: &mut Vec<Value>) {
        self.finish_writing("completed", false, events);
        let number = piece["index"].as_u64().unwrap_or(position);
        let place = self.calls.iter().position(|call| call.number == number);
        let place = place.unwrap_or_else(|| {
            self.calls.push(Call {
                number,
                index: None,
                id: None,
                name: String::new(),
                arguments: String::new(),
            });
            self.calls.len() - 1
        });
        let call = &mut self.calls[place];
        let function = &piece["function"];
        if let Some(id) = piece["id"].as_str().filter(|id| !id.is_empty()) {
            call.id.get_or_insert_with(|| id.to_owned());
        }
        if let Some(name) = function["name"].as_str().filter(|_| call.name.is_empty()) {
            name.clone_into(&mut call.name);
        }
        let mut delta = match &function["arguments"] {
            Value::String(arguments) => arguments.clone(),
            Value::Null => String::new(),
            // Some engines send the object itself.
            arguments => arguments.to_string(),
        };
        call.arguments.push_str(&delta);
        if call.name.is_empty() {
            return;
        }
        let name = call.name.clone();
        let tool = self.tool(&name);
        let call = &mut self.calls[place];
        if matches!(
            tool.kind,
            ToolKind::Computer
                | ToolKind::Mcp {
                    needs_approval: true,
                }
        ) {
            // These items are announced when they are complete.
            return;
        }
        let index = if let Some(index) = call.index {
            index
        } else {
            call.id.get_or_insert_with(|| new_id("call_"));
            // What came before the name has not been sent yet.
            delta.clone_from(&call.arguments);
            let id = |prefix| new_id(prefix).into();
            let item = match tool.kind {
                // The last one has no item yet.
                ToolKind::Function | ToolKind::Computer => {
                    call.item(&id("fc_"), "in_progress", &tool, "")
                }
                ToolKind::Custom => call.item(&id("ctc_"), "in_progress", &tool, ""),
                ToolKind::WebSearch => search_item(&id("ws_"), "in_progress", ""),
                ToolKind::FileSearch => file_search::item(&id("fs_"), "in_progress", "", None),
                ToolKind::Code => code::started(&id("ci_"), &self.container),
                ToolKind::Image => images::started(&id("ig_")),
                ToolKind::Mcp { .. } => {
                    let call = McpCall {
                        arguments: String::new(),
                        ..call.for_server(tool.clone())
                    };
                    mcp::started(&id("mcp_"), &call)
                }
            };
            let index = self.add_item(&item, events);
            self.calls[place].index = Some(index);
            let started = match tool.kind {
                ToolKind::WebSearch => Some("web_search_call.in_progress"),
                ToolKind::FileSearch => Some("file_search_call.in_progress"),
                ToolKind::Code => Some("code_interpreter_call.in_progress"),
                ToolKind::Image => Some("image_generation_call.in_progress"),
                ToolKind::Mcp { .. } => Some("mcp_call.in_progress"),
                ToolKind::Function | ToolKind::Custom | ToolKind::Computer => None,
            };
            events.extend(started.map(|state| self.hosted_event(state, index)));
            index
        };
        // The input of the others is inside of the arguments, so it is only known at the end.
        let kind = match tool.kind {
            ToolKind::Function => "function_call",
            ToolKind::Mcp { .. } => "mcp_call",
            _ => return,
        };
        if !delta.is_empty() {
            let fields = json!({
                "item_id": self.output[index]["id"], "output_index": index, "delta": delta,
            });
            events.push(self.event(&format!("response.{kind}_arguments.delta"), fields));
        }
    }

    fn finish_call(&mut self, call: &Call, status: &str, events: &mut Vec<Value>) {
        let Some(index) = call.index else { return };
        let id = self.output[index]["id"].clone();
        let tool = self.tool(&call.name);
        // The turn was cut off, so none of its calls is run here.
        match self.hosted_call(call) {
            Some(HostedCall::Search(query)) => {
                self.finish_search(index, &query, "incomplete", None, events);
                return;
            }
            Some(HostedCall::FileSearch(query)) => {
                self.finish_file_search(index, &query, Outcome::NotRun, events);
                return;
            }
            Some(HostedCall::Code(code)) => {
                self.finish_code(index, &code, Outcome::NotRun, events);
                return;
            }
            Some(HostedCall::Image(wish)) => {
                let why = Outcome::Failed("the turn of the model was cut off".to_owned());
                self.finish_image(index, &wish, why, events);
                return;
            }
            Some(HostedCall::Mcp(call)) => {
                self.finish_mcp(index, &call, Outcome::NotRun, events);
                return;
            }
            None => {}
        }
        if tool.kind == ToolKind::Custom {
            let input = tools::input(&call.arguments);
            for (kind, field) in [("delta", "delta"), ("done", "input")] {
                let fields = json!({"item_id": id, "output_index": index, field: input});
                events.push(self.event(&format!("response.custom_tool_call_input.{kind}"), fields));
            }
            self.finish_item(index, &call.item(&id, status, &tool, &input), events);
            return;
        }
        let fields = json!({
            "item_id": id, "output_index": index, "name": tool.name, "arguments": call.arguments,
        });
        events.push(self.event("response.function_call_arguments.done", fields));
        self.finish_item(
            index,
            &call.item(&id, status, &tool, &call.arguments),
            events,
        );
    }
}

fn search_item(id: &Value, status: &str, query: &str) -> Value {
    json!({
        "id": id, "type": "web_search_call", "status": status,
        "action": {"type": "search", "query": query},
    })
}

fn usage(usage: &Value) -> Value {
    if !usage.is_object() {
        return Value::Null;
    }
    let number = |value: &Value| value.as_u64().unwrap_or(0);
    let (input, output) = (
        number(&usage["prompt_tokens"]),
        number(&usage["completion_tokens"]),
    );
    json!({
        "input_tokens": input,
        "input_tokens_details": {
            "cached_tokens": number(&usage["prompt_tokens_details"]["cached_tokens"]),
        },
        "output_tokens": output,
        "output_tokens_details": {
            "reasoning_tokens": number(&usage["completion_tokens_details"]["reasoning_tokens"]),
        },
        "total_tokens": input + output,
    })
}
