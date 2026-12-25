//! Passes an answer on to the client while measuring it.

use std::collections::{BTreeMap, BTreeSet};

use axum::body::{Body, Bytes};
use futures::{Stream, StreamExt, stream};
use serde_json::Value;
use tokio::sync::{mpsc, oneshot};

use super::responses;
use crate::{
    metrics::{Recording, Splitter, data},
    router::SlotGuard,
};

/// Answers that are not streamed are only read for their token counts, not beyond this size.
const MAX_WHOLE: usize = 32 << 20;

/// The final response and an acknowledgement for its persistence task.
pub type TerminalUpdate = (Value, oneshot::Sender<()>);

/// How the answer is read on its way.
pub enum Format {
    Events {
        splitter: Splitter,
        /// Drop the usage event, which the client did not ask for.
        hide_usage: bool,
        /// Drop progress chunks, which the gateway asked for and the client did not.
        hide_progress: bool,
    },
    Responses {
        splitter: Splitter,
        capture: ResponsesCapture,
    },
    Whole {
        collected: Vec<u8>,
        /// The latest chunk, held back until the next one or the end arrives. The server stops
        /// reading an answer when its announced length is reached, so the end has to be noticed
        /// before the last chunk is passed on.
        held: Bytes,
    },
    /// Passed on unread: pictures are large and say nothing about speed.
    Opaque {
        /// As in `Whole`.
        held: Bytes,
    },
}

impl Format {
    pub const fn whole() -> Self {
        Self::Whole {
            collected: Vec::new(),
            held: Bytes::new(),
        }
    }

    pub const fn opaque() -> Self {
        Self::Opaque { held: Bytes::new() }
    }
}

/// The Responses-specific part of an SSE relay.
///
/// Snapshots are rewritten as they arrive. Output items are retained only as a
/// fallback for a terminal snapshot that omits its output array; the terminal
/// snapshot remains authoritative when it contains output. A terminal update is
/// acknowledged only after the database task has finished writing it.
pub struct ResponsesCapture {
    response_id: String,
    conversation_id: Option<String>,
    snapshot: Option<Value>,
    output: BTreeMap<usize, Value>,
    done_output: BTreeSet<usize>,
    terminal: mpsc::UnboundedSender<TerminalUpdate>,
    acknowledged: Option<oneshot::Receiver<()>>,
    finished: bool,
    invalid: bool,
}

impl ResponsesCapture {
    pub const fn new(
        response_id: String,
        conversation_id: Option<String>,
        terminal: mpsc::UnboundedSender<TerminalUpdate>,
    ) -> Self {
        Self {
            response_id,
            conversation_id,
            snapshot: None,
            output: BTreeMap::new(),
            done_output: BTreeSet::new(),
            terminal,
            acknowledged: None,
            finished: false,
            invalid: false,
        }
    }

    const fn malformed(&mut self) {
        self.invalid = true;
    }

    /// Inspects one JSON event, returning a replacement event when one is needed.
    ///
    /// This never waits for storage. The relay acknowledges a terminal update
    /// before reading another upstream chunk or ending the response, so deltas
    /// in the current chunk are not delayed by the database.
    fn inspect(&mut self, event: Value) -> Result<Option<Value>, responses::Error> {
        if self.finished || self.invalid {
            return Ok(None);
        }
        let result = self.transform(event);
        if result.is_err() {
            self.invalid = true;
        }
        result
    }

    async fn wait_terminal(&mut self) -> bool {
        if let Some(acknowledged) = self.acknowledged.take() {
            return acknowledged.await.is_ok();
        }
        true
    }

    fn acknowledge_failed(&mut self) {
        // The terminal was not acknowledged. Try to replace it with a failed
        // update before the relay is dropped; active-only persistence prevents
        // this from overwriting an already committed terminal row.
        self.finished = false;
        self.abort();
    }

    fn send_terminal(&mut self, response: Value) -> bool {
        let (acknowledge, acknowledged) = oneshot::channel();
        if self.terminal.send((response, acknowledge)).is_err() {
            return false;
        }
        self.acknowledged = Some(acknowledged);
        true
    }

    fn failure_response(&self, message: &str) -> Value {
        let mut response = self
            .snapshot
            .clone()
            .unwrap_or_else(|| serde_json::json!({"id": self.response_id, "output": []}));
        if !response.is_object() {
            response = serde_json::json!({});
        }
        response["id"] = self.response_id.clone().into();
        response["status"] = "failed".into();
        response["error"] = serde_json::json!({
            "code": "server_error",
            "message": message
        });
        if let Some(object) = response.as_object_mut() {
            object.remove("last_error");
        }
        if !self.output.is_empty()
            && response
                .get("output")
                .and_then(Value::as_array)
                .is_none_or(Vec::is_empty)
        {
            response["output"] = Value::Array(self.output.values().cloned().collect());
        }
        response
    }

    /// Produces the single terminal event allowed after a malformed stream.
    fn fail(&mut self, message: &str) -> Option<Value> {
        if self.finished {
            return None;
        }
        let response = self.failure_response(message);
        let event = self.event_with_response(
            &serde_json::json!({"type": "response.failed"}),
            response.clone(),
        );
        self.finished = true;
        self.send_terminal(response);
        Some(event)
    }

    fn abort(&mut self) {
        if self.finished {
            return;
        }
        let response = self.failure_response("the upstream response was interrupted");
        self.finished = true;
        self.send_terminal(response);
    }

    #[allow(clippy::too_many_lines)]
    fn transform(&mut self, event: Value) -> Result<Option<Value>, responses::Error> {
        if !event.is_object() {
            self.invalid = true;
            return Ok(None);
        }
        let kind = event.get("type").and_then(Value::as_str);
        if kind.is_none() {
            self.invalid = true;
            return Ok(None);
        }
        if matches!(
            kind,
            Some("response.output_item.added" | "response.output_item.done")
        ) {
            let index = event
                .get("output_index")
                .and_then(Value::as_u64)
                .and_then(|index| usize::try_from(index).ok());
            let item = event.get("item").filter(|item| item.is_object());
            let (Some(index), Some(item)) = (index, item) else {
                self.invalid = true;
                return Ok(None);
            };
            self.output.insert(index, item.clone());
            if kind == Some("response.output_item.done") {
                self.done_output.insert(index);
            }
        }

        if let Some(terminal) = terminal_event(&event) {
            let response = if responses::TerminalEvent::of(&event).is_some() {
                responses::terminal_response(&event)?
                    .ok_or(responses::Error::MissingTerminalResponse)?
            } else {
                event
                    .get("response")
                    .filter(|response| response.is_object())
                    .ok_or(responses::Error::MissingTerminalResponse)?
            }
            .clone();
            let reported_status = response.get("status").cloned();
            let response = self.merge_snapshot(response);
            let mut response = responses::rewrite_response(
                &response,
                &self.response_id,
                self.conversation_id.as_deref(),
            )?;
            let expected = terminal_status(terminal);
            match reported_status {
                None | Some(Value::Null) => {
                    response["status"] = expected.into();
                }
                Some(Value::String(status)) if status == expected => {}
                Some(_) => return Err(responses::Error::InvalidResponse),
            }
            response["status"] = expected.into();
            if expected != "completed" && response.get("output").is_none() {
                response["output"] = serde_json::json!([]);
            }
            if expected == "failed" {
                if response.get("error").is_none() {
                    if let Some(error) = response.get("last_error").cloned() {
                        response["error"] = error;
                    } else if kind == Some("response.error") {
                        response["error"] = serde_json::json!({
                            "code": "server_error",
                            "message": "the backend returned a response error"
                        });
                    }
                }
                if let Some(object) = response.as_object_mut() {
                    object.remove("last_error");
                }
            }
            self.terminal_output(&mut response)?;
            let event = if kind == Some("response.error") {
                let mut event = event;
                event["type"] = "response.failed".into();
                event
            } else {
                event
            };
            let rewritten = self.event_with_response(&event, response.clone());
            if !self.send_terminal(response) {
                return Err(responses::Error::InvalidResponse);
            }
            self.finished = true;
            return Ok(Some(rewritten));
        }

        if kind.is_some_and(|kind| matches!(kind, "response.created" | "response.in_progress"))
            || event.get("response").is_some()
        {
            let response = event
                .get("response")
                .filter(|response| response.is_object())
                .ok_or(responses::Error::InvalidResponse)?;
            if matches!(kind, Some("response.created" | "response.in_progress")) {
                self.snapshot = Some(response.clone());
            }
            let response = responses::rewrite_response(
                response,
                &self.response_id,
                self.conversation_id.as_deref(),
            )?;
            return Ok(Some(self.event_with_response(&event, response)));
        }

        // Some Responses events carry identifiers beside, rather than inside,
        // a response snapshot. Rewrite those without changing the event shape.
        let mut rewritten = event;
        if self.rewrite_event_ids(&mut rewritten) {
            Ok(Some(rewritten))
        } else {
            Ok(None)
        }
    }

    fn merge_snapshot(&self, terminal: Value) -> Value {
        let Some(snapshot) = self.snapshot.as_ref() else {
            return terminal;
        };
        let mut merged = snapshot.clone();
        if let (Some(base), Some(terminal)) = (merged.as_object_mut(), terminal.as_object()) {
            for (key, value) in terminal {
                base.insert(key.clone(), value.clone());
            }
        }
        merged
    }

    fn terminal_output(&self, response: &mut Value) -> Result<(), responses::Error> {
        let completed = response.get("status").and_then(Value::as_str) == Some("completed");
        let captured = self
            .output
            .iter()
            .filter(|(index, _)| !completed || self.done_output.contains(index))
            .map(|(_, item)| item.clone())
            .collect::<Vec<_>>();
        let captured = (!captured.is_empty()).then(|| Value::Array(captured));
        match response.get("output") {
            None => {
                response["output"] = captured.ok_or(responses::Error::MissingOutput)?;
            }
            Some(Value::Array(items)) => {
                let empty = items.is_empty();
                if empty && !self.output.is_empty() {
                    if let Some(output) = captured {
                        response["output"] = output;
                    } else if completed {
                        return Err(responses::Error::MissingOutput);
                    }
                }
            }
            Some(_) => return Err(responses::Error::MissingOutput),
        }
        Ok(())
    }

    fn event_with_response(&self, event: &Value, response: Value) -> Value {
        let mut event = event.clone();
        if let Some(object) = event.as_object_mut() {
            object.insert("response".to_owned(), response);
        }
        self.rewrite_event_ids(&mut event);
        event
    }

    /// Rewrites identifiers that are siblings of a response snapshot.
    fn rewrite_event_ids(&self, event: &mut Value) -> bool {
        let Some(object) = event.as_object_mut() else {
            return false;
        };
        let response_id_changed = if object.contains_key("response_id") {
            object.insert("response_id".to_owned(), self.response_id.clone().into());
            true
        } else {
            false
        };
        let conversation_id_changed = if let Some(conversation_id) = self.conversation_id.as_deref()
            && object.contains_key("conversation_id")
        {
            object.insert("conversation_id".to_owned(), conversation_id.into());
            true
        } else {
            false
        };
        response_id_changed || conversation_id_changed
    }
}

impl Drop for ResponsesCapture {
    fn drop(&mut self) {
        // If the client goes away, notify the persistence task rather than
        // leaving its active row in `in_progress` forever.
        self.abort();
    }
}

fn terminal_event(event: &Value) -> Option<responses::TerminalEvent> {
    responses::TerminalEvent::of(event).or_else(|| {
        (event.get("type").and_then(Value::as_str) == Some("response.error"))
            .then_some(responses::TerminalEvent::Failed)
    })
}

const fn terminal_status(event: responses::TerminalEvent) -> &'static str {
    match event {
        responses::TerminalEvent::Completed => "completed",
        responses::TerminalEvent::Failed => "failed",
        responses::TerminalEvent::Incomplete => "incomplete",
        responses::TerminalEvent::Cancelled => "cancelled",
    }
}

fn encode_event(event: &Value) -> Vec<u8> {
    let kind = responses::TerminalEvent::of(event).map_or_else(
        || {
            event
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or("message")
        },
        |terminal| terminal.as_str(),
    );
    format!("event: {kind}\ndata: {event}\n\n").into_bytes()
}

fn safe_event_kind(kind: &str) -> bool {
    !kind.is_empty() && !kind.contains(['\r', '\n'])
}

fn has_bare_cr(raw: &[u8]) -> bool {
    raw.iter()
        .enumerate()
        .any(|(index, byte)| *byte == b'\r' && raw.get(index + 1) != Some(&b'\n'))
}

fn metadata_only_event(raw: &[u8]) -> bool {
    let Ok(text) = std::str::from_utf8(raw) else {
        return false;
    };
    text.lines().all(|line| {
        if line.is_empty() || line.starts_with(':') {
            return true;
        }
        let (field, _) = line
            .split_once(':')
            .map_or((line, ""), |(field, value)| (field, value));
        field != "data" && !field.is_empty() && !field.chars().any(char::is_whitespace)
    })
}

fn sse_line_parts(line: &str) -> (&str, &str) {
    line.strip_suffix("\r\n").map_or_else(
        || {
            line.strip_suffix('\n')
                .map_or((line, ""), |body| (body, "\n"))
        },
        |body| (body, "\r\n"),
    )
}

/// Canonicalizes the event name while retaining unrelated SSE metadata.
fn reencode_event(raw: &[u8], event: &Value) -> Option<Vec<u8>> {
    let kind = event.get("type").and_then(Value::as_str)?;
    if !safe_event_kind(kind) || has_bare_cr(raw) {
        return None;
    }
    let text = std::str::from_utf8(raw).ok()?;
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    let serialized = event.to_string();
    let mut output = String::with_capacity(raw.len() + serialized.len() + 32);
    let mut data_written = false;
    let mut event_written = false;
    for line in lines {
        let (body, ending) = sse_line_parts(line);
        if body == "data" || body.starts_with("data:") {
            if !data_written {
                if !event_written {
                    output.push_str("event: ");
                    output.push_str(kind);
                    output.push_str(if ending.is_empty() { "\n" } else { ending });
                    event_written = true;
                }
                output.push_str("data: ");
                output.push_str(&serialized);
                output.push_str(ending);
                data_written = true;
            }
            continue;
        }
        if body.starts_with("event:") {
            if !event_written {
                output.push_str("event: ");
                output.push_str(kind);
                output.push_str(ending);
                event_written = true;
            }
            continue;
        }
        output.push_str(line);
    }
    data_written.then_some(output.into_bytes())
}

/// Holds the slot until the answer is complete or the client is gone.
struct Relay<S> {
    upstream: S,
    format: Format,
    recording: Recording,
    _slot: Option<SlotGuard>,
}

pub fn body<S, E>(
    upstream: S,
    format: Format,
    mut recording: Recording,
    slot: Option<SlotGuard>,
) -> Body
where
    S: Stream<Item = Result<Bytes, E>> + Send + Unpin + 'static,
    E: std::error::Error + Send + Sync + 'static,
{
    if let Some(slot) = &slot {
        recording.track_slot(slot);
    }
    let relay = Relay {
        upstream,
        format,
        recording,
        _slot: slot,
    };
    Body::from_stream(stream::unfold(Some(relay), async |relay| {
        let mut relay = relay?;
        loop {
            if matches!(
                &relay.format,
                Format::Responses { capture, .. } if capture.finished
            ) {
                if !relay.wait_terminal().await {
                    relay.acknowledge_failed();
                    return Some((
                        Err(std::io::Error::other(
                            "Responses persistence was not acknowledged",
                        )),
                        None,
                    ));
                }
                return None;
            }
            match relay.upstream.next().await {
                Some(Ok(chunk)) => {
                    let out = relay.read(chunk);
                    let finished = matches!(
                        &relay.format,
                        Format::Responses { capture, .. } if capture.finished
                    );
                    if finished {
                        // Do not expose a terminal until its persistence update
                        // has been acknowledged.
                        if !relay.wait_terminal().await {
                            relay.acknowledge_failed();
                            return Some((
                                Err(std::io::Error::other(
                                    "Responses persistence was not acknowledged",
                                )),
                                None,
                            ));
                        }
                        if !out.is_empty() {
                            return Some((Ok(out), Some(relay)));
                        }
                        return None;
                    }
                    // Part of an event: there is nothing to pass on yet.
                    if !out.is_empty() {
                        return Some((Ok(out), Some(relay)));
                    }
                }
                Some(Err(error)) => {
                    let reason = format!("{:#}", anyhow::Error::from(error));
                    tracing::warn!("answer cut off: {reason}");
                    relay.abort().await;
                    relay.recording.finish(Some(format!("cut off: {reason}")));
                    // The error closes the connection, so the client can tell.
                    return Some((Err(std::io::Error::other(reason)), None));
                }
                None => match relay.end().await {
                    Ok(rest) => {
                        relay.recording.finish(None);
                        return (!rest.is_empty()).then_some((Ok(rest), None));
                    }
                    Err(error) => {
                        relay.recording.finish(Some(error.to_string()));
                        return Some((Err(error), None));
                    }
                },
            }
        }
    }))
}

impl<S> Relay<S> {
    async fn wait_terminal(&mut self) -> bool {
        if let Format::Responses { capture, .. } = &mut self.format {
            return capture.wait_terminal().await;
        }
        true
    }

    fn acknowledge_failed(&mut self) {
        if let Format::Responses { capture, .. } = &mut self.format {
            capture.acknowledge_failed();
        }
    }

    async fn abort(&mut self) {
        if let Format::Responses { capture, .. } = &mut self.format {
            capture.abort();
            let _ = capture.wait_terminal().await;
        }
    }

    fn read(&mut self, chunk: Bytes) -> Bytes {
        match &mut self.format {
            Format::Whole { collected, held } => {
                if collected.len() + chunk.len() <= MAX_WHOLE {
                    collected.extend_from_slice(&chunk);
                }
                std::mem::replace(held, chunk)
            }
            Format::Opaque { held } => std::mem::replace(held, chunk),
            Format::Events {
                splitter,
                hide_usage,
                hide_progress,
            } => {
                let mut out = Vec::new();
                for event in splitter.push(&chunk) {
                    let value = data(&event).and_then(|d| serde_json::from_str::<Value>(&d).ok());
                    if let Some(value) = value {
                        self.recording.event(&value);
                        if *hide_usage && is_usage_event(&value) {
                            continue;
                        }
                        if *hide_progress && is_progress_event(&value) {
                            continue;
                        }
                    }
                    out.extend(event);
                }
                out.into()
            }
            Format::Responses { splitter, capture } => {
                let mut out = Vec::new();
                for event in splitter.push(&chunk) {
                    out.extend(read_response_event(&mut self.recording, capture, event));
                }
                out.into()
            }
        }
    }

    async fn end(&mut self) -> Result<Bytes, std::io::Error> {
        if !self.wait_terminal().await {
            self.acknowledge_failed();
            return Err(std::io::Error::other(
                "Responses persistence was not acknowledged",
            ));
        }
        let out = match &mut self.format {
            Format::Whole { collected, held } => {
                if let Ok(answer) = serde_json::from_slice(collected) {
                    self.recording.whole(&answer);
                }
                std::mem::take(held)
            }
            Format::Opaque { held } => std::mem::take(held),
            Format::Events { splitter, .. } => splitter.finish().into(),
            Format::Responses { splitter, capture } => {
                let rest = splitter.finish();
                let mut out = if rest.is_empty() {
                    Vec::new()
                } else {
                    read_response_event(&mut self.recording, capture, rest)
                };
                if !capture.finished {
                    if !out.is_empty()
                        && !out.ends_with(b"\n\n")
                        && !out.ends_with(b"\r\n\r\n")
                        && !out.ends_with(b"\n\r\n")
                        && !out.ends_with(b"\r\n\n")
                    {
                        out.extend_from_slice(b"\n\n");
                    }
                    if let Some(failed) =
                        capture.fail("the upstream response ended without a terminal event")
                    {
                        out.extend(encode_event(&failed));
                    }
                }
                out.into()
            }
        };
        // An EOF remainder can itself contain the terminal event.
        if !self.wait_terminal().await {
            self.acknowledge_failed();
            return Err(std::io::Error::other(
                "Responses persistence was not acknowledged",
            ));
        }
        Ok(out)
    }
}

fn fail_malformed_event(capture: &mut ResponsesCapture) -> Vec<u8> {
    capture.malformed();
    capture
        .fail("the backend returned a malformed Responses event")
        .map_or_else(Vec::new, |failed| encode_event(&failed))
}

/// Parses one complete (or EOF-terminated) Responses event. Malformed input
/// produces a gateway failure event and suppresses every later event.
fn read_response_event(
    recording: &mut Recording,
    capture: &mut ResponsesCapture,
    event: Vec<u8>,
) -> Vec<u8> {
    if capture.finished {
        return Vec::new();
    }
    if has_bare_cr(&event) {
        return fail_malformed_event(capture);
    }
    let payload = data(&event);
    if payload.as_deref().is_some_and(str::is_empty)
        || (payload.is_none() && metadata_only_event(&event))
    {
        // SSE metadata and empty data are not Responses JSON events. Keep the
        // frame intact and leave terminal/EOF handling to the capture.
        return event;
    }
    let value = payload
        .as_deref()
        .and_then(|data| serde_json::from_str::<Value>(data).ok());
    if let Some(value) = value {
        recording.event(&value);
        if !value
            .get("type")
            .and_then(Value::as_str)
            .is_some_and(safe_event_kind)
        {
            return fail_malformed_event(capture);
        }
        return match capture.inspect(value.clone()) {
            Ok(Some(rewritten)) => {
                reencode_event(&event, &rewritten).unwrap_or_else(|| fail_malformed_event(capture))
            }
            Ok(None) if capture.invalid => fail_malformed_event(capture),
            Ok(None) => {
                reencode_event(&event, &value).unwrap_or_else(|| fail_malformed_event(capture))
            }
            Err(error) => {
                tracing::warn!("invalid Responses event: {error}");
                fail_malformed_event(capture)
            }
        };
    }
    // A non-empty data field which was not valid JSON, or a malformed frame,
    // is not safe to pass through a stateful Responses relay.
    fail_malformed_event(capture)
}

/// The extra event of `include_usage`: it has token counts and no choices.
fn is_usage_event(event: &Value) -> bool {
    event["usage"].is_object() && event["choices"].as_array().is_some_and(Vec::is_empty)
}

/// A text field carrying no answer: missing, `null`, or an empty string.
/// Anything else — a non-empty string, or a non-string value such as an
/// array of content parts — counts as content.
fn no_text(value: &Value) -> bool {
    value.is_null() || value.as_str().is_some_and(str::is_empty)
}

/// Whether one choice carries no answer content, tool calls, or a finish.
/// `role` is checked too: a chunk announcing the role is the first real
/// chunk of an answer, not a progress report, even when it carries no text
/// yet. `tool_calls` and `function_call` are checked by presence rather
/// than by shape, so an empty array still counts as a tool call.
fn choice_is_content_free(choice: &Value) -> bool {
    let delta = &choice["delta"];
    no_text(&choice["text"])
        && no_text(&delta["content"])
        && no_text(&delta["reasoning_content"])
        && no_text(&delta["reasoning"])
        && no_text(&delta["refusal"])
        && no_text(&delta["role"])
        && delta["tool_calls"].is_null()
        && delta["function_call"].is_null()
        && no_text(&choice["finish_reason"])
}

/// A prompt-progress chunk of `return_progress`: it carries `prompt_progress` and no
/// content. A chunk that also carries content or tool calls is not dropped, so a
/// progress report merged into a real chunk cannot lose the answer. A missing
/// or empty `choices` array carries no content either, so a bare progress
/// frame is a progress chunk too.
fn is_progress_event(event: &Value) -> bool {
    if !event["prompt_progress"].is_object() {
        return false;
    }
    event.get("choices").is_none_or(|choices| {
        choices
            .as_array()
            .is_some_and(|choices| choices.iter().all(choice_is_content_free))
    })
}

/// Whether an event carries no answer yet: only progress, a role
/// announcement, empty deltas, or no choices at all. Unlike
/// [`is_progress_event`], a `role` does not count as content here — it is a
/// preamble sent before generation starts — so a stream that is still in
/// prefill can be held for failover until the first answer-bearing chunk.
/// A usage report or a `finish_reason` is not pre-generation: it ends or
/// closes the stream.
pub fn is_pre_generation_event(event: &Value) -> bool {
    if event["usage"].is_object() {
        return false;
    }
    event.get("choices").map_or_else(
        || event["prompt_progress"].is_object(),
        |choices| {
            choices.as_array().is_some_and(|choices| {
                choices.iter().all(|choice| {
                    let delta = &choice["delta"];
                    no_text(&choice["text"])
                        && no_text(&delta["content"])
                        && no_text(&delta["reasoning_content"])
                        && no_text(&delta["reasoning"])
                        && no_text(&delta["refusal"])
                        && delta["tool_calls"].is_null()
                        && delta["function_call"].is_null()
                        && no_text(&choice["finish_reason"])
                })
            })
        },
    )
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn test_recording(api: crate::config::Api) -> Recording {
        let (metrics, _records) = crate::metrics::Metrics::new();
        Recording::new(&metrics, "test", api)
    }

    fn test_capture(
        conversation_id: Option<&str>,
    ) -> (ResponsesCapture, mpsc::UnboundedReceiver<TerminalUpdate>) {
        let (sender, receiver) = mpsc::unbounded_channel();
        (
            ResponsesCapture::new(
                "resp_gateway".to_owned(),
                conversation_id.map(str::to_owned),
                sender,
            ),
            receiver,
        )
    }

    fn event_data(bytes: &[u8]) -> Value {
        serde_json::from_str(&data(bytes).expect("event carries data")).unwrap()
    }

    fn acknowledge_next(
        mut receiver: mpsc::UnboundedReceiver<TerminalUpdate>,
    ) -> tokio::task::JoinHandle<Value> {
        tokio::spawn(async move {
            let (response, acknowledge) = receiver.recv().await.unwrap();
            acknowledge.send(()).unwrap();
            response
        })
    }

    #[test]
    fn metadata_and_empty_data_frames_are_not_malformed() {
        let (metrics, _records) = crate::metrics::Metrics::new();
        let mut recording = Recording::new(&metrics, "test", crate::config::Api::Responses);
        let (sender, mut receiver) = mpsc::unbounded_channel();
        let mut capture = ResponsesCapture::new("resp_gateway".to_owned(), None, sender);
        for raw in [
            b"id: keep\r\nretry: 100\n\r\n".to_vec(),
            b"data:\n\r\n".to_vec(),
            b"data\n\n".to_vec(),
            b"data: \r\n\n".to_vec(),
        ] {
            assert_eq!(
                read_response_event(&mut recording, &mut capture, raw.clone()),
                raw
            );
        }
        assert!(!capture.invalid);
        assert!(receiver.try_recv().is_err());
        // Do not let Drop manufacture an interruption update in this test.
        capture.finished = true;
    }

    #[test]
    fn progress_events_are_content_free_chunks() {
        for event in [
            json!({"choices": [{"delta": {"content": null}}], "prompt_progress": {"total": 10}}),
            json!({"choices": [{"delta": {}}], "prompt_progress": {"total": 10}}),
            json!({"choices": [{"text": "", "finish_reason": null}], "prompt_progress": {"total": 10}}),
            // A missing or empty `choices` array carries no content.
            json!({"choices": [], "prompt_progress": {"total": 10}}),
            json!({"prompt_progress": {"total": 10}}),
        ] {
            assert!(is_progress_event(&event), "{event}");
        }
        // Content, reasoning, tool calls, a role announcement, a refusal, a
        // function call, or a finish next to a progress report are real.
        // Structured (non-string) content counts as content too.
        for event in [
            json!({"choices": [{"delta": {"role": "assistant", "content": null}}], "prompt_progress": {"total": 10}}),
            json!({"choices": [{"delta": {"content": "x"}}], "prompt_progress": {"total": 10}}),
            json!({"choices": [{"delta": {"content": [{"type": "text", "text": "x"}]}}], "prompt_progress": {"total": 10}}),
            json!({"choices": [{"delta": {"reasoning_content": "x"}}], "prompt_progress": {"total": 10}}),
            json!({"choices": [{"delta": {"reasoning": "x"}}], "prompt_progress": {"total": 10}}),
            json!({"choices": [{"delta": {"refusal": "no"}}], "prompt_progress": {"total": 10}}),
            json!({"choices": [{"delta": {"function_call": {"name": "f"}}}] , "prompt_progress": {"total": 10}}),
            json!({"choices": [{"delta": {"tool_calls": []}}], "prompt_progress": {"total": 10}}),
            json!({"choices": [{"delta": {}, "finish_reason": "stop"}], "prompt_progress": {"total": 10}}),
            json!({"choices": [{"delta": {"content": "x"}}]}),
            json!({"choices": [{"delta": {}}]}),
        ] {
            assert!(!is_progress_event(&event), "{event}");
        }
    }

    #[test]
    fn pre_generation_events_are_progress_or_preamble_only() {
        for event in [
            // A role announcement is a preamble, unlike a progress chunk.
            json!({"choices": [{"delta": {"role": "assistant", "content": null}}], "prompt_progress": {"total": 10}}),
            json!({"choices": [{"delta": {"role": "assistant"}}]}),
            json!({"choices": [{"delta": {}}], "prompt_progress": {"total": 10}}),
            json!({"choices": [{"delta": {}}]}),
            json!({"prompt_progress": {"total": 10}}),
        ] {
            assert!(is_pre_generation_event(&event), "{event}");
        }
        for event in [
            json!({"choices": [{"delta": {"content": "x"}}], "prompt_progress": {"total": 10}}),
            json!({"choices": [{"delta": {"content": [{"type": "text"}]}}]}),
            json!({"choices": [{"delta": {"tool_calls": []}}]}),
            json!({"choices": [{"delta": {"function_call": {"name": "f"}}}] }),
            json!({"choices": [{"delta": {}, "finish_reason": "stop"}]}),
            json!({"choices": [], "usage": {"prompt_tokens": 10}}),
        ] {
            assert!(!is_pre_generation_event(&event), "{event}");
        }
    }

    #[test]
    fn hidden_progress_is_measured_but_not_forwarded() {
        let (metrics, _log) = crate::metrics::Metrics::new();
        let mut relay = Relay {
            upstream: stream::empty::<Result<Bytes, std::io::Error>>(),
            format: Format::Events {
                splitter: Splitter::default(),
                hide_usage: false,
                hide_progress: true,
            },
            recording: Recording::new(&metrics, "test", crate::config::Api::OpenAi),
            _slot: None,
        };
        let out = relay.read(Bytes::from(
            "data: {\"choices\":[{\"delta\":{\"content\":null}}],\"prompt_progress\":{\"total\":1000,\"cache\":0,\"processed\":10,\"time_ms\":1}}\n\n\
             data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\n",
        ));
        let text = String::from_utf8(out.to_vec()).unwrap();
        assert!(!text.contains("prompt_progress"), "{text}");
        assert!(text.contains("hi"), "{text}");
        // The progress chunk still reported its prompt size to the meter.
        assert_eq!(relay.recording.meter.sample().prompt_tokens, Some(1000));
    }

    #[tokio::test]
    async fn rewrites_snapshots_and_uses_captured_output_for_a_terminal() {
        let (sender, mut receiver) = mpsc::unbounded_channel();
        let mut capture = ResponsesCapture::new(
            "resp_gateway".to_owned(),
            Some("conv_gateway".to_owned()),
            sender,
        );
        let created = json!({
            "type": "response.created",
            "response_id": "resp_upstream",
            "response": {
                "id": "resp_upstream",
                "conversation": {"id": "conv_upstream"},
                "model": "mock",
                "status": "in_progress",
                "output": []
            }
        });
        let rewritten = capture.inspect(created).unwrap().unwrap();
        assert_eq!(rewritten["response"]["id"], "resp_gateway");
        assert_eq!(rewritten["response_id"], "resp_gateway");
        assert_eq!(rewritten["response"]["conversation"]["id"], "conv_gateway");

        assert!(
            capture
                .inspect(json!({
                    "type": "response.output_item.done",
                    "output_index": 0,
                    "item": {"id": "msg_1", "type": "message", "content": []}
                }))
                .unwrap()
                .is_none()
        );
        let task = tokio::spawn(async move {
            let (response, acknowledge) = receiver.recv().await.unwrap();
            assert_eq!(response["id"], "resp_gateway");
            assert_eq!(response["status"], "completed");
            assert_eq!(response["output"][0]["id"], "msg_1");
            acknowledge.send(()).unwrap();
        });
        let terminal = capture
            .inspect(json!({
                "type": "response.completed",
                "response": {
                    "id": "resp_upstream",
                    "output": []
                }
            }))
            .unwrap()
            .unwrap();
        assert_eq!(terminal["response"]["id"], "resp_gateway");
        assert_eq!(terminal["response"]["model"], "mock");
        assert_eq!(terminal["response"]["output"][0]["id"], "msg_1");
        capture.wait_terminal().await;
        task.await.unwrap();
    }

    #[tokio::test]
    async fn added_only_output_cannot_complete() {
        let (sender, mut receiver) = mpsc::unbounded_channel();
        let mut capture = ResponsesCapture::new("resp_gateway".to_owned(), None, sender);
        capture
            .inspect(json!({
                "type": "response.output_item.added",
                "output_index": 0,
                "item": {
                    "id": "msg_partial",
                    "type": "message",
                    "status": "in_progress",
                    "role": "assistant",
                    "content": []
                }
            }))
            .unwrap();
        assert!(
            capture
                .inspect(json!({
                    "type": "response.completed",
                    "response": {"output": []}
                }))
                .is_err()
        );
        assert!(capture.invalid);
        assert!(receiver.try_recv().is_err());
    }

    #[tokio::test]
    async fn malformed_terminal_events_do_not_produce_a_persistence_update() {
        let (sender, mut receiver) = mpsc::unbounded_channel();
        let mut capture = ResponsesCapture::new("resp_gateway".to_owned(), None, sender);
        assert!(
            capture
                .inspect(json!({"type": "response.completed"}))
                .is_err()
        );
        assert!(capture.invalid);
        assert!(receiver.try_recv().is_err());

        let (sender, mut receiver) = mpsc::unbounded_channel();
        let mut capture = ResponsesCapture::new("resp_gateway".to_owned(), None, sender);
        capture.malformed();
        assert!(
            capture
                .inspect(json!({
                    "type": "response.completed",
                    "response": {"id": "resp_upstream", "output": []}
                }))
                .unwrap()
                .is_none()
        );
        assert!(receiver.try_recv().is_err());
    }

    #[tokio::test]
    async fn terminal_send_failure_is_not_exposed_as_completed() {
        let (sender, receiver) = mpsc::unbounded_channel();
        drop(receiver);
        let mut capture = ResponsesCapture::new("resp_gateway".to_owned(), None, sender);
        assert!(
            capture
                .inspect(json!({
                    "type": "response.completed",
                    "response": {"id": "resp_upstream", "output": []}
                }))
                .is_err()
        );
        let failed = capture.fail("persistence is unavailable").unwrap();
        assert_eq!(failed["type"], "response.failed");
        assert_eq!(failed["response"]["status"], "failed");
    }

    #[tokio::test]
    async fn cancelled_terminal_acknowledgement_is_not_success() {
        let (sender, mut receiver) = mpsc::unbounded_channel();
        let mut capture = ResponsesCapture::new("resp_gateway".to_owned(), None, sender);
        capture
            .inspect(json!({
                "type": "response.completed",
                "response": {"id": "resp_upstream", "output": []}
            }))
            .unwrap();
        let (_, acknowledge) = receiver.recv().await.unwrap();
        drop(acknowledge);
        assert!(!capture.wait_terminal().await);
        capture.acknowledge_failed();
        let (failed, acknowledge) = receiver.recv().await.unwrap();
        assert_eq!(failed["status"], "failed");
        assert!(failed.get("error").is_some());
        acknowledge.send(()).unwrap();
        assert!(capture.wait_terminal().await);
    }

    #[test]
    fn usage_events_need_object_usage_and_empty_choices() {
        assert!(is_usage_event(&json!({
            "usage": {"prompt_tokens": 1},
            "choices": []
        })));
        for event in [
            json!({"usage": {"prompt_tokens": 1}, "choices": [{}]}),
            json!({"usage": {"prompt_tokens": 1}}),
            json!({"usage": {"prompt_tokens": 1}, "choices": {}}),
            json!({"usage": null, "choices": []}),
            json!({"usage": "x", "choices": []}),
            json!({"choices": []}),
            json!(null),
        ] {
            assert!(!is_usage_event(&event), "{event}");
        }
    }

    #[test]
    fn text_and_cr_helpers_treat_non_strings_as_content() {
        assert!(no_text(&Value::Null));
        assert!(no_text(&json!("")));
        for value in [json!("x"), json!([]), json!(0), json!({}), json!(false)] {
            assert!(!no_text(&value), "{value}");
        }
        assert!(!has_bare_cr(b"a\r\nb"));
        assert!(!has_bare_cr(b"a\nb"));
        assert!(!has_bare_cr(b""));
        assert!(has_bare_cr(b"a\rb"));
        assert!(has_bare_cr(b"a\r"));
        assert!(has_bare_cr(b"\r"));
        assert!(safe_event_kind("response.created"));
        assert!(!safe_event_kind(""));
        assert!(!safe_event_kind("a\nb"));
        assert!(!safe_event_kind("a\rb"));
    }

    #[test]
    fn metadata_only_event_rejects_data_and_whitespace_fields() {
        for raw in [
            b"id: keep\n\n".as_slice(),
            b": comment\n\n",
            b"\n",
            b"retry: 100\n",
            b"event: response.created\n\n",
            b"ping\n\n",
            b"".as_slice(),
        ] {
            assert!(metadata_only_event(raw), "{raw:?}");
        }
        for raw in [
            b"data: {}\n\n".as_slice(),
            b"data\n\n",
            b"bad field: x\n\n",
            b"data : x\n\n",
            b" : x\n\n",
            [0xff].as_slice(),
        ] {
            assert!(!metadata_only_event(raw), "{raw:?}");
        }
    }

    #[test]
    fn sse_line_parts_keeps_the_original_ending() {
        assert_eq!(sse_line_parts("abc\r\n"), ("abc", "\r\n"));
        assert_eq!(sse_line_parts("abc\n"), ("abc", "\n"));
        assert_eq!(sse_line_parts("abc"), ("abc", ""));
        assert_eq!(sse_line_parts(""), ("", ""));
        assert_eq!(sse_line_parts("\r\n"), ("", "\r\n"));
        assert_eq!(sse_line_parts("\n"), ("", "\n"));
        assert_eq!(sse_line_parts("a\rb"), ("a\rb", ""));
    }

    #[test]
    fn terminal_event_and_status_cover_response_error() {
        for (event, expected) in [
            (
                json!({"type": "response.completed"}),
                responses::TerminalEvent::Completed,
            ),
            (
                json!({"type": "response.failed"}),
                responses::TerminalEvent::Failed,
            ),
            (
                json!({"type": "response.incomplete"}),
                responses::TerminalEvent::Incomplete,
            ),
            (
                json!({"type": "response.cancelled"}),
                responses::TerminalEvent::Cancelled,
            ),
            (
                json!({"type": "response.error"}),
                responses::TerminalEvent::Failed,
            ),
        ] {
            assert_eq!(terminal_event(&event), Some(expected));
        }
        assert_eq!(terminal_event(&json!({"type": "response.created"})), None);
        assert_eq!(terminal_event(&json!({"type": 1})), None);
        assert_eq!(terminal_event(&json!(null)), None);
        assert_eq!(
            terminal_status(responses::TerminalEvent::Completed),
            "completed"
        );
        assert_eq!(terminal_status(responses::TerminalEvent::Failed), "failed");
        assert_eq!(
            terminal_status(responses::TerminalEvent::Incomplete),
            "incomplete"
        );
        assert_eq!(
            terminal_status(responses::TerminalEvent::Cancelled),
            "cancelled"
        );
    }

    #[test]
    fn encode_event_uses_the_event_type_or_message() {
        let completed = encode_event(&json!({"type": "response.completed", "response": {}}));
        assert!(completed.starts_with(b"event: response.completed\ndata: "));
        assert!(completed.ends_with(b"\n\n"));
        assert_eq!(
            event_data(&completed),
            json!({"type": "response.completed", "response": {}})
        );
        assert!(encode_event(&json!({"delta": "x"})).starts_with(b"event: message\ndata: "));
        assert!(encode_event(&json!({"type": 1})).starts_with(b"event: message\n"));
        assert!(encode_event(&json!(null)).starts_with(b"event: message\ndata: null\n\n"));
    }

    #[test]
    fn reencode_event_canonicalises_the_kind_and_keeps_metadata() {
        let rewritten = json!({"type": "response.output_text.delta", "delta": "hi"});
        let out = reencode_event(
            b"id: keep\r\nevent: wrong\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"hi\"}\nretry: 5\n\n",
            &rewritten,
        )
        .unwrap();
        assert_eq!(
            out,
            b"id: keep\r\nevent: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"hi\"}\nretry: 5\n\n".to_vec()
        );
        // A data line first inserts the event line; later duplicate data and
        // event lines are dropped.
        let out = reencode_event(
            b"data: {\"type\":\"response.output_text.delta\",\"delta\":\"hi\"}\ndata: {\"type\":\"other\"}\nevent: wrong\n: note\n\n",
            &rewritten,
        )
        .unwrap();
        assert_eq!(
            out,
            b"event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"hi\"}\n: note\n\n".to_vec()
        );
        let out = reencode_event(
            b"event: wrong\r\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"hi\"}\r\n\r\n",
            &rewritten,
        )
        .unwrap();
        assert_eq!(
            out,
            b"event: response.output_text.delta\r\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"hi\"}\r\n\r\n".to_vec()
        );
        // An unterminated data line gets an inserted event line but keeps
        // its missing ending.
        let out = reencode_event(
            b"data: {\"type\":\"response.output_text.delta\",\"delta\":\"hi\"}",
            &rewritten,
        )
        .unwrap();
        assert_eq!(
            out,
            b"event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"hi\"}".to_vec()
        );
        let out = reencode_event(b"data\n\n", &rewritten).unwrap();
        assert_eq!(
            out,
            b"event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"hi\"}\n\n".to_vec()
        );
    }

    #[test]
    fn reencode_event_rejects_unsafe_or_unusable_frames() {
        let event = json!({"type": "response.output_text.delta", "delta": "hi"});
        assert_eq!(
            reencode_event(b"data: {}\n\n", &json!({"delta": "hi"})),
            None
        );
        assert_eq!(reencode_event(b"data: {}\n\n", &json!({"type": ""})), None);
        assert_eq!(
            reencode_event(b"data: {}\n\n", &json!({"type": "bad\nkind"})),
            None
        );
        assert_eq!(
            reencode_event(b"data: {}\n\n", &json!({"type": "bad\rkind"})),
            None
        );
        assert_eq!(reencode_event(b"data: {}\rX\n\n", &event), None);
        assert_eq!(
            reencode_event(
                &[b'd', b'a', b't', b'a', b':', b' ', 0xff, b'\n', b'\n'],
                &event
            ),
            None
        );
        assert_eq!(reencode_event(b"id: 1\n\n", &event), None);
        assert_eq!(
            reencode_event(b"event: response.output_text.delta\n\n", &event),
            None
        );
    }

    #[test]
    fn progress_and_pre_generation_require_array_choices_when_present() {
        assert!(!is_progress_event(
            &json!({"prompt_progress": {}, "choices": "x"})
        ));
        assert!(!is_progress_event(
            &json!({"prompt_progress": {}, "choices": {}})
        ));
        assert!(!is_progress_event(
            &json!({"prompt_progress": [], "choices": []})
        ));
        assert!(!is_pre_generation_event(&json!({"choices": "x"})));
        assert!(!is_pre_generation_event(&json!({"choices": {}})));
        assert!(!is_pre_generation_event(&json!({"prompt_progress": "x"})));
        // A non-object usage field is not a usage report.
        assert!(is_pre_generation_event(
            &json!({"usage": "x", "choices": []})
        ));
        // One content-bearing choice makes the whole event real.
        assert!(!is_progress_event(&json!({
            "prompt_progress": {},
            "choices": [{"delta": {}}, {"delta": {"content": "x"}}]
        })));
        assert!(!is_pre_generation_event(&json!({
            "choices": [{"delta": {}}, {"delta": {"content": "x"}}]
        })));
        // Top-level choice text counts as content too.
        assert!(!is_progress_event(
            &json!({"prompt_progress": {}, "choices": [{"text": "x"}]})
        ));
        assert!(!is_pre_generation_event(
            &json!({"choices": [{"text": "x"}]})
        ));
    }

    #[test]
    fn transform_rejects_non_objects_and_missing_types() {
        for event in [
            json!("x"),
            json!(42),
            json!(null),
            json!({"response": {}}),
            json!({"type": 42}),
        ] {
            let (mut capture, mut receiver) = test_capture(None);
            assert!(capture.inspect(event).unwrap().is_none());
            assert!(capture.invalid);
            assert!(receiver.try_recv().is_err());
            capture.finished = true;
        }
    }

    #[test]
    fn output_item_events_need_an_index_and_object_item() {
        for event in [
            json!({"type": "response.output_item.added", "item": {}}),
            json!({"type": "response.output_item.added", "output_index": "0", "item": {}}),
            json!({"type": "response.output_item.added", "output_index": 0, "item": []}),
            json!({"type": "response.output_item.done", "output_index": 0}),
            json!({"type": "response.output_item.done", "output_index": -1, "item": {}}),
        ] {
            let (mut capture, mut receiver) = test_capture(None);
            assert!(capture.inspect(event.clone()).unwrap().is_none(), "{event}");
            assert!(capture.invalid, "{event}");
            assert!(receiver.try_recv().is_err());
            capture.finished = true;
        }
        let (mut capture, mut receiver) = test_capture(None);
        assert!(
            capture
                .inspect(json!({
                    "type": "response.output_item.added",
                    "output_index": 0,
                    "item": {"id": "msg_1"}
                }))
                .unwrap()
                .is_none()
        );
        assert!(!capture.invalid);
        assert!(capture.output.contains_key(&0));
        assert!(receiver.try_recv().is_err());
        capture.finished = true;
    }

    #[test]
    fn response_events_need_an_object_response() {
        for event in [
            json!({"type": "response.created", "response": "x"}),
            json!({"type": "response.in_progress"}),
            json!({"type": "response.output_text.done", "response": []}),
        ] {
            let (mut capture, mut receiver) = test_capture(None);
            assert!(capture.inspect(event.clone()).is_err(), "{event}");
            assert!(capture.invalid);
            assert!(receiver.try_recv().is_err());
            capture.finished = true;
        }
    }

    #[tokio::test]
    async fn incomplete_terminal_uses_added_output() {
        let (mut capture, receiver) = test_capture(None);
        capture
            .inspect(json!({
                "type": "response.output_item.added",
                "output_index": 0,
                "item": {"id": "msg_partial", "type": "message", "status": "in_progress"}
            }))
            .unwrap();
        let task = acknowledge_next(receiver);
        let terminal = capture
            .inspect(json!({
                "type": "response.incomplete",
                "response": {"id": "resp_upstream", "output": []}
            }))
            .unwrap()
            .unwrap();
        assert_eq!(terminal["response"]["status"], "incomplete");
        assert_eq!(terminal["response"]["output"][0]["id"], "msg_partial");
        assert_eq!(task.await.unwrap()["output"][0]["id"], "msg_partial");
        assert!(capture.wait_terminal().await);
    }

    #[tokio::test]
    async fn in_progress_snapshot_survives_other_response_events() {
        let (mut capture, receiver) = test_capture(Some("conv_gateway"));
        let in_progress = capture
            .inspect(json!({
                "type": "response.in_progress",
                "response": {
                    "id": "resp_upstream",
                    "model": "mock",
                    "status": "in_progress",
                    "output": []
                }
            }))
            .unwrap()
            .unwrap();
        assert_eq!(in_progress["response"]["id"], "resp_gateway");
        // A later event carrying a response is rewritten but does not
        // replace the snapshot.
        let other = capture
            .inspect(json!({
                "type": "response.output_text.done",
                "response": {"id": "resp_upstream", "model": "other", "output": []}
            }))
            .unwrap()
            .unwrap();
        assert_eq!(other["response"]["id"], "resp_gateway");
        assert_eq!(other["response"]["model"], "other");
        let task = acknowledge_next(receiver);
        let terminal = capture
            .inspect(json!({
                "type": "response.completed",
                "response": {"id": "resp_upstream", "output": []}
            }))
            .unwrap()
            .unwrap();
        assert_eq!(terminal["response"]["model"], "mock");
        assert_eq!(terminal["response"]["status"], "completed");
        task.await.unwrap();
    }

    #[test]
    fn terminal_status_must_match_the_event_type() {
        for event in [
            json!({"type": "response.completed", "response": {"status": "failed", "output": []}}),
            json!({"type": "response.completed", "response": {"status": 42, "output": []}}),
            json!({"type": "response.failed", "response": {"status": "completed", "output": []}}),
        ] {
            let (mut capture, mut receiver) = test_capture(None);
            assert!(capture.inspect(event.clone()).is_err(), "{event}");
            assert!(capture.invalid);
            assert!(receiver.try_recv().is_err());
            capture.finished = true;
        }
        // Missing, null, or matching status is filled in or kept.
        for event in [
            json!({"type": "response.completed", "response": {"output": []}}),
            json!({"type": "response.completed", "response": {"status": null, "output": []}}),
            json!({"type": "response.completed", "response": {"status": "completed", "output": []}}),
        ] {
            let (mut capture, mut receiver) = test_capture(None);
            let rewritten = capture.inspect(event).unwrap().unwrap();
            assert_eq!(rewritten["response"]["status"], "completed");
            let (persisted, acknowledge) = receiver.try_recv().unwrap();
            assert_eq!(persisted["status"], "completed");
            acknowledge.send(()).unwrap();
        }
    }

    #[tokio::test]
    async fn failed_terminals_carry_the_last_error_and_response_error_is_rewritten() {
        let (mut capture, receiver) = test_capture(None);
        let task = acknowledge_next(receiver);
        let terminal = capture
            .inspect(json!({
                "type": "response.failed",
                "response": {
                    "id": "resp_upstream",
                    "status": "failed",
                    "output": [],
                    "last_error": {"code": "upstream", "message": "bad"}
                }
            }))
            .unwrap()
            .unwrap();
        assert_eq!(
            terminal["response"]["error"],
            json!({"code": "upstream", "message": "bad"})
        );
        assert!(terminal["response"].get("last_error").is_none());
        assert_eq!(task.await.unwrap()["error"]["code"], "upstream");

        // An existing error wins over last_error, which is still removed.
        let (mut capture, mut receiver) = test_capture(None);
        let terminal = capture
            .inspect(json!({
                "type": "response.failed",
                "response": {
                    "status": "failed",
                    "output": [],
                    "error": {"code": "kept", "message": "keep"},
                    "last_error": {"code": "dropped", "message": "drop"}
                }
            }))
            .unwrap()
            .unwrap();
        assert_eq!(terminal["response"]["error"]["code"], "kept");
        assert!(terminal["response"].get("last_error").is_none());
        let (_, acknowledge) = receiver.try_recv().unwrap();
        acknowledge.send(()).unwrap();

        // response.error becomes response.failed with a synthetic error.
        let (mut capture, receiver) = test_capture(None);
        let task = acknowledge_next(receiver);
        let terminal = capture
            .inspect(json!({
                "type": "response.error",
                "response": {"status": "failed", "output": []}
            }))
            .unwrap()
            .unwrap();
        assert_eq!(terminal["type"], "response.failed");
        assert_eq!(terminal["response"]["status"], "failed");
        assert_eq!(
            terminal["response"]["error"],
            json!({"code": "server_error", "message": "the backend returned a response error"})
        );
        task.await.unwrap();

        // A response.error with a last_error carries it as the error.
        let (mut capture, mut receiver) = test_capture(None);
        let terminal = capture
            .inspect(json!({
                "type": "response.error",
                "response": {
                    "status": "failed",
                    "output": [],
                    "last_error": {"code": "upstream", "message": "bad"}
                }
            }))
            .unwrap()
            .unwrap();
        assert_eq!(terminal["type"], "response.failed");
        assert_eq!(terminal["response"]["error"]["code"], "upstream");
        assert!(terminal["response"].get("last_error").is_none());
        let (_, acknowledge) = receiver.try_recv().unwrap();
        acknowledge.send(()).unwrap();

        let (mut capture, mut receiver) = test_capture(None);
        assert!(capture.inspect(json!({"type": "response.error"})).is_err());
        assert!(capture.invalid);
        assert!(receiver.try_recv().is_err());
    }

    #[test]
    fn terminal_output_is_authoritative_when_non_empty_and_fills_when_missing() {
        // A non-empty terminal output wins over captured output.
        let (mut capture, mut receiver) = test_capture(None);
        capture
            .inspect(json!({
                "type": "response.output_item.done",
                "output_index": 0,
                "item": {"id": "captured"}
            }))
            .unwrap();
        let terminal = capture
            .inspect(json!({
                "type": "response.completed",
                "response": {"output": [{"id": "upstream_item"}]}
            }))
            .unwrap()
            .unwrap();
        assert_eq!(terminal["response"]["output"][0]["id"], "upstream_item");
        let (_, acknowledge) = receiver.try_recv().unwrap();
        acknowledge.send(()).unwrap();

        // A missing terminal output is filled from done items.
        let (mut capture, mut receiver) = test_capture(None);
        capture
            .inspect(json!({
                "type": "response.output_item.done",
                "output_index": 0,
                "item": {"id": "captured"}
            }))
            .unwrap();
        let terminal = capture
            .inspect(json!({"type": "response.completed", "response": {"id": "resp_upstream"}}))
            .unwrap()
            .unwrap();
        assert_eq!(terminal["response"]["output"][0]["id"], "captured");
        let (_, acknowledge) = receiver.try_recv().unwrap();
        acknowledge.send(()).unwrap();

        // Non-completed terminals use every captured item, even added-only
        // ones, and a missing output starts as an empty array.
        for (kind, status) in [
            ("response.incomplete", "incomplete"),
            ("response.failed", "failed"),
        ] {
            let (mut capture, mut receiver) = test_capture(None);
            capture
                .inspect(json!({
                    "type": "response.output_item.added",
                    "output_index": 0,
                    "item": {"id": "added_only"}
                }))
                .unwrap();
            let terminal = capture
                .inspect(json!({"type": kind, "response": {"id": "resp_upstream"}}))
                .unwrap()
                .unwrap();
            assert_eq!(terminal["response"]["status"], status);
            assert_eq!(terminal["response"]["output"][0]["id"], "added_only");
            let (_, acknowledge) = receiver.try_recv().unwrap();
            acknowledge.send(()).unwrap();
        }
        // A non-completed terminal with no captured output gets an empty array.
        let (mut capture, mut receiver) = test_capture(None);
        let terminal = capture
            .inspect(json!({"type": "response.incomplete", "response": {}}))
            .unwrap()
            .unwrap();
        assert_eq!(terminal["response"]["output"], json!([]));
        let (_, acknowledge) = receiver.try_recv().unwrap();
        acknowledge.send(()).unwrap();
    }

    #[test]
    fn terminal_output_rejects_missing_and_non_array_output() {
        for event in [
            // Completed with no output and nothing captured.
            json!({"type": "response.completed", "response": {}}),
            json!({"type": "response.completed", "response": {"output": "x"}}),
            json!({"type": "response.completed", "response": {"output": {}}}),
            json!({"type": "response.failed", "response": {"output": 42}}),
        ] {
            let (mut capture, mut receiver) = test_capture(None);
            assert!(capture.inspect(event.clone()).is_err(), "{event}");
            assert!(capture.invalid);
            assert!(receiver.try_recv().is_err());
            capture.finished = true;
        }
    }

    #[test]
    fn failure_response_defaults_and_reuses_snapshot_and_captured_output() {
        let (mut capture, mut receiver) = test_capture(None);
        let failure = capture.failure_response("boom");
        assert_eq!(failure["id"], "resp_gateway");
        assert_eq!(failure["status"], "failed");
        assert_eq!(failure["output"], json!([]));
        assert_eq!(
            failure["error"],
            json!({"code": "server_error", "message": "boom"})
        );

        // A non-object snapshot is replaced rather than patched.
        capture.snapshot = Some(json!("weird"));
        let failure = capture.failure_response("boom");
        assert_eq!(failure["id"], "resp_gateway");
        assert!(failure.get("output").is_none());

        // A snapshot keeps its fields and non-empty output, minus last_error.
        capture.snapshot = Some(json!({
            "id": "resp_upstream",
            "model": "mock",
            "output": [{"id": "kept"}],
            "last_error": {"code": "x"}
        }));
        let failure = capture.failure_response("boom");
        assert_eq!(failure["model"], "mock");
        assert_eq!(failure["output"][0]["id"], "kept");
        assert!(failure.get("last_error").is_none());

        // Captured output fills an empty or non-array snapshot output.
        capture
            .inspect(json!({
                "type": "response.output_item.done",
                "output_index": 0,
                "item": {"id": "captured"}
            }))
            .unwrap();
        capture.snapshot = Some(json!({"id": "resp_upstream", "output": []}));
        assert_eq!(
            capture.failure_response("boom")["output"][0]["id"],
            "captured"
        );
        capture.snapshot = Some(json!({"output": "not an array"}));
        assert_eq!(
            capture.failure_response("boom")["output"][0]["id"],
            "captured"
        );
        assert!(receiver.try_recv().is_err());
        capture.finished = true;
    }

    #[test]
    fn fail_is_single_shot_and_abort_and_drop_send_one_failure() {
        let (mut capture, mut receiver) = test_capture(None);
        let failed = capture.fail("first").unwrap();
        assert_eq!(failed["type"], "response.failed");
        assert_eq!(failed["response"]["status"], "failed");
        assert_eq!(failed["response"]["error"]["message"], "first");
        assert!(capture.fail("second").is_none());
        capture.abort();
        let (persisted, acknowledge) = receiver.try_recv().unwrap();
        assert_eq!(persisted["error"]["message"], "first");
        acknowledge.send(()).unwrap();
        assert!(receiver.try_recv().is_err());

        let (mut capture, mut receiver) = test_capture(None);
        capture.abort();
        capture.abort();
        let (persisted, acknowledge) = receiver.try_recv().unwrap();
        assert_eq!(
            persisted["error"]["message"],
            "the upstream response was interrupted"
        );
        acknowledge.send(()).unwrap();
        assert!(receiver.try_recv().is_err());

        let (mut capture, mut receiver) = test_capture(None);
        capture.acknowledge_failed();
        let (persisted, acknowledge) = receiver.try_recv().unwrap();
        assert_eq!(persisted["status"], "failed");
        acknowledge.send(()).unwrap();

        let (sender, mut receiver) = mpsc::unbounded_channel();
        {
            let _capture = ResponsesCapture::new("resp_gateway".to_owned(), None, sender);
        }
        // The acknowledgement receiver was dropped with the capture, so
        // there is nobody left to acknowledge to.
        let (persisted, _acknowledge) = receiver.try_recv().unwrap();
        assert_eq!(persisted["status"], "failed");
    }

    #[tokio::test]
    async fn wait_terminal_without_an_acknowledgement_is_success() {
        let (mut capture, _receiver) = test_capture(None);
        assert!(capture.wait_terminal().await);

        let (sender, receiver) = mpsc::unbounded_channel();
        drop(receiver);
        let mut capture = ResponsesCapture::new("resp_gateway".to_owned(), None, sender);
        assert!(!capture.send_terminal(json!({})));
        assert!(capture.wait_terminal().await);
        capture.finished = true;

        let (mut capture, mut receiver) = test_capture(None);
        capture
            .inspect(json!({
                "type": "response.completed",
                "response": {"output": []}
            }))
            .unwrap();
        let (_, acknowledge) = receiver.recv().await.unwrap();
        acknowledge.send(()).unwrap();
        assert!(capture.wait_terminal().await);
        // The acknowledgement is taken once.
        assert!(capture.wait_terminal().await);
    }

    #[test]
    fn inspect_ignores_events_after_a_terminal() {
        let (mut capture, mut receiver) = test_capture(None);
        capture
            .inspect(json!({
                "type": "response.completed",
                "response": {"output": []}
            }))
            .unwrap();
        assert!(capture.finished);
        assert!(
            capture
                .inspect(json!({
                    "type": "response.completed",
                    "response": {"output": []}
                }))
                .unwrap()
                .is_none()
        );
        let (_, acknowledge) = receiver.try_recv().unwrap();
        acknowledge.send(()).unwrap();
        assert!(receiver.try_recv().is_err());
    }

    #[test]
    fn rewrite_event_ids_only_changes_present_fields() {
        let (capture, _receiver) = test_capture(Some("conv_gateway"));
        let mut event = json!({
            "response_id": "resp_upstream",
            "conversation_id": "conv_upstream",
            "other": 1
        });
        assert!(capture.rewrite_event_ids(&mut event));
        assert_eq!(event["response_id"], "resp_gateway");
        assert_eq!(event["conversation_id"], "conv_gateway");
        assert_eq!(event["other"], 1);

        let mut event = json!({"response_id": "resp_upstream"});
        assert!(capture.rewrite_event_ids(&mut event));
        assert!(!event.as_object().unwrap().contains_key("conversation_id"));

        // Without a gateway conversation id, a sibling conversation_id is
        // left alone.
        let (capture, _receiver) = test_capture(None);
        let mut event = json!({"conversation_id": "conv_upstream"});
        assert!(!capture.rewrite_event_ids(&mut event));
        assert_eq!(event["conversation_id"], "conv_upstream");
        let mut event = json!([]);
        assert!(!capture.rewrite_event_ids(&mut event));

        // event_with_response inserts the response and rewrites only
        // sibling identifiers, not the response itself.
        let event = capture.event_with_response(
            &json!({"type": "response.created", "response_id": "resp_upstream"}),
            json!({"id": "resp_upstream"}),
        );
        assert_eq!(event["response_id"], "resp_gateway");
        assert_eq!(event["response"]["id"], "resp_upstream");
    }

    #[test]
    fn merge_snapshot_overlays_terminal_fields_on_the_snapshot() {
        let (mut capture, _receiver) = test_capture(None);
        assert_eq!(
            capture.merge_snapshot(json!({"id": "resp_upstream", "output": []})),
            json!({"id": "resp_upstream", "output": []})
        );
        capture.snapshot = Some(json!({
            "id": "resp_upstream",
            "model": "mock",
            "output": [],
            "extra": 1
        }));
        assert_eq!(
            capture.merge_snapshot(json!({
                "id": "resp_upstream",
                "status": "completed",
                "output": [{"id": "msg"}]
            })),
            json!({
                "id": "resp_upstream",
                "model": "mock",
                "output": [{"id": "msg"}],
                "extra": 1,
                "status": "completed"
            })
        );
        capture.snapshot = Some(json!("weird"));
        assert_eq!(
            capture.merge_snapshot(json!({"id": "resp_upstream"})),
            json!("weird")
        );
        capture.snapshot = Some(json!({"id": "resp_upstream"}));
        assert_eq!(
            capture.merge_snapshot(json!("weird")),
            json!({"id": "resp_upstream"})
        );
        capture.finished = true;
    }

    #[tokio::test]
    async fn read_response_event_rejects_malformed_frames_with_a_failure() {
        let mut recording = test_recording(crate::config::Api::Responses);
        for raw in [
            b"data: {\"type\":\"response.created\",\"response\":{}}\rX\n\n".to_vec(),
            b"data: {not json}\n\n".to_vec(),
            b"data: 42\n\n".to_vec(),
            b"data: {\"response\": {}}\n\n".to_vec(),
            b"data: {\"type\": 42}\n\n".to_vec(),
            b"data: {\"type\": \"bad\\nkind\"}\n\n".to_vec(),
            b"bad field: x\n\n".to_vec(),
            vec![b'd', b'a', b't', b'a', b':', b' ', 0xff, b'\n', b'\n'],
        ] {
            let (mut capture, mut receiver) = test_capture(None);
            let out = read_response_event(&mut recording, &mut capture, raw);
            assert!(
                out.starts_with(b"event: response.failed\ndata: "),
                "{out:?}"
            );
            assert_eq!(
                event_data(&out)["response"]["error"]["message"],
                "the backend returned a malformed Responses event"
            );
            assert!(capture.invalid && capture.finished);
            let (persisted, acknowledge) = receiver.try_recv().unwrap();
            assert_eq!(persisted["status"], "failed");
            acknowledge.send(()).unwrap();
            // Later events are suppressed once the capture has failed.
            assert_eq!(
                read_response_event(
                    &mut recording,
                    &mut capture,
                    b"data: {\"type\":\"response.output_text.delta\",\"delta\":\"hi\"}\n\n"
                        .to_vec()
                ),
                Vec::<u8>::new()
            );
        }
    }

    #[test]
    fn read_response_event_turns_invalid_terminal_and_output_item_events_into_failures() {
        let mut recording = test_recording(crate::config::Api::Responses);
        for raw in [
            // inspect returns an error for a terminal without a response.
            b"data: {\"type\":\"response.completed\"}\n\n".to_vec(),
            // inspect returns Ok(None) but marks the capture invalid.
            b"data: {\"type\":\"response.output_item.done\",\"output_index\":0}\n\n".to_vec(),
        ] {
            let (mut capture, mut receiver) = test_capture(None);
            let out = read_response_event(&mut recording, &mut capture, raw);
            assert!(out.starts_with(b"event: response.failed\n"), "{out:?}");
            assert!(capture.invalid && capture.finished);
            let (_, acknowledge) = receiver.try_recv().unwrap();
            acknowledge.send(()).unwrap();
        }
    }

    #[tokio::test]
    async fn read_response_event_rewrites_and_passes_through_valid_events() {
        let mut recording = test_recording(crate::config::Api::Responses);
        let (mut capture, mut receiver) = test_capture(Some("conv_gateway"));
        let out = read_response_event(
            &mut recording,
            &mut capture,
            b"event: response.created\ndata: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_upstream\",\"conversation\":{\"id\":\"conv_upstream\"},\"model\":\"mock\",\"output\":[]}}\n\n".to_vec(),
        );
        assert_eq!(event_data(&out)["response"]["id"], "resp_gateway");
        assert_eq!(
            event_data(&out)["response"]["conversation"]["id"],
            "conv_gateway"
        );
        let out = read_response_event(
            &mut recording,
            &mut capture,
            b"data: {\"type\":\"response.output_text.delta\",\"response_id\":\"resp_upstream\",\"delta\":\"hi\"}\n\n".to_vec(),
        );
        assert!(out.starts_with(b"event: response.output_text.delta\n"));
        assert_eq!(event_data(&out)["response_id"], "resp_gateway");
        let out = read_response_event(
            &mut recording,
            &mut capture,
            b"event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"hi\"}\n\n".to_vec(),
        );
        assert_eq!(
            out,
            b"event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"hi\"}\n\n".to_vec()
        );
        assert!(!capture.invalid && !capture.finished);
        assert!(receiver.try_recv().is_err());

        let task = acknowledge_next(receiver);
        let out = read_response_event(
            &mut recording,
            &mut capture,
            b"data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_upstream\",\"output\":[{\"id\":\"msg_1\"}]}}\n\n".to_vec(),
        );
        assert_eq!(event_data(&out)["response"]["id"], "resp_gateway");
        assert_eq!(event_data(&out)["response"]["output"][0]["id"], "msg_1");
        assert!(capture.finished);
        assert_eq!(task.await.unwrap()["output"][0]["id"], "msg_1");
        assert!(capture.wait_terminal().await);
    }

    #[tokio::test]
    async fn whole_relay_holds_each_chunk_until_the_next_or_end() {
        let mut relay = Relay {
            upstream: stream::empty::<Result<Bytes, std::io::Error>>(),
            format: Format::whole(),
            recording: test_recording(crate::config::Api::OpenAi),
            _slot: None,
        };
        assert!(relay.read(Bytes::from("{\"usage\":")).is_empty());
        assert_eq!(
            relay.read(Bytes::from(
                "{\"prompt_tokens\":100,\"completion_tokens\":3}}"
            )),
            Bytes::from("{\"usage\":")
        );
        let rest = relay.end().await.unwrap();
        assert_eq!(
            rest,
            Bytes::from("{\"prompt_tokens\":100,\"completion_tokens\":3}}")
        );
        assert_eq!(relay.recording.meter.sample().prompt_tokens, Some(100));
        assert_eq!(relay.recording.meter.sample().completion_tokens, Some(3));
    }

    #[tokio::test]
    async fn whole_relay_end_tolerates_non_json_answers() {
        let mut relay = Relay {
            upstream: stream::empty::<Result<Bytes, std::io::Error>>(),
            format: Format::whole(),
            recording: test_recording(crate::config::Api::OpenAi),
            _slot: None,
        };
        assert!(relay.read(Bytes::from("not json")).is_empty());
        assert_eq!(relay.end().await.unwrap(), Bytes::from("not json"));
        assert_eq!(relay.recording.meter.sample().prompt_tokens, None);
    }

    #[test]
    fn whole_relay_stops_collecting_past_the_limit_but_still_holds_chunks() {
        let mut relay = Relay {
            upstream: stream::empty::<Result<Bytes, std::io::Error>>(),
            format: Format::whole(),
            recording: test_recording(crate::config::Api::OpenAi),
            _slot: None,
        };
        let first = Bytes::from(vec![b'a'; MAX_WHOLE]);
        assert!(relay.read(first.clone()).is_empty());
        assert_eq!(relay.read(Bytes::from("b")), first);
        match &relay.format {
            Format::Whole { collected, held } => {
                assert_eq!(collected.len(), MAX_WHOLE);
                assert_eq!(held.as_ref(), b"b");
            }
            _ => panic!("expected a Whole format"),
        }
    }

    #[test]
    fn hidden_usage_is_measured_but_not_forwarded() {
        let mut relay = Relay {
            upstream: stream::empty::<Result<Bytes, std::io::Error>>(),
            format: Format::Events {
                splitter: Splitter::default(),
                hide_usage: true,
                hide_progress: false,
            },
            recording: test_recording(crate::config::Api::OpenAi),
            _slot: None,
        };
        let out = relay.read(Bytes::from(
            "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":42,\"completion_tokens\":2}}\n\n\
             data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\n",
        ));
        let text = String::from_utf8(out.to_vec()).unwrap();
        assert!(!text.contains("usage"), "{text}");
        assert!(text.contains("hi"), "{text}");
        assert_eq!(relay.recording.meter.sample().prompt_tokens, Some(42));
        assert_eq!(relay.recording.meter.sample().completion_tokens, Some(2));
    }

    #[test]
    fn events_relay_forwards_non_json_and_partial_events() {
        let mut relay = Relay {
            upstream: stream::empty::<Result<Bytes, std::io::Error>>(),
            format: Format::Events {
                splitter: Splitter::default(),
                hide_usage: false,
                hide_progress: false,
            },
            recording: test_recording(crate::config::Api::OpenAi),
            _slot: None,
        };
        assert!(
            relay
                .read(Bytes::from(
                    "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n"
                ))
                .is_empty()
        );
        assert_eq!(
            relay.read(Bytes::from("\n")),
            Bytes::from("data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\n")
        );
        assert_eq!(
            relay.read(Bytes::from("data: not json\n\n")),
            Bytes::from("data: not json\n\n")
        );
        assert_eq!(
            relay.read(Bytes::from("data: [DONE]\n\n")),
            Bytes::from("data: [DONE]\n\n")
        );
    }

    #[test]
    fn responses_relay_rewrites_created_and_rejects_malformed_events() {
        let (capture, mut receiver) = test_capture(Some("conv_gateway"));
        let mut relay = Relay {
            upstream: stream::empty::<Result<Bytes, std::io::Error>>(),
            format: Format::Responses {
                splitter: Splitter::default(),
                capture,
            },
            recording: test_recording(crate::config::Api::Responses),
            _slot: None,
        };
        assert!(
            relay
                .read(Bytes::from(
                    "data: {\"type\":\"response.output_text.delta\",\"delta\":\"hi\"}"
                ))
                .is_empty()
        );
        let out = relay.read(Bytes::from("\n\n"));
        assert!(String::from_utf8(out.to_vec()).unwrap().contains("hi"));
        let out = relay.read(Bytes::from(
            "event: response.created\ndata: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_upstream\",\"conversation\":{\"id\":\"conv_upstream\"},\"output\":[]}}\n\n",
        ));
        let text = String::from_utf8(out.to_vec()).unwrap();
        assert!(text.contains("resp_gateway"), "{text}");
        assert!(text.contains("conv_gateway"), "{text}");
        assert!(!text.contains("resp_upstream"), "{text}");
        let out = relay.read(Bytes::from("data: {not json}\n\n"));
        assert!(out.starts_with(b"event: response.failed\n"), "{out:?}");
        match &relay.format {
            Format::Responses { capture, .. } => {
                assert!(capture.invalid && capture.finished);
            }
            _ => panic!("expected a Responses format"),
        }
        let (_, acknowledge) = receiver.try_recv().unwrap();
        acknowledge.send(()).unwrap();
    }

    #[tokio::test]
    async fn events_end_returns_the_unfinished_tail() {
        let mut relay = Relay {
            upstream: stream::empty::<Result<Bytes, std::io::Error>>(),
            format: Format::Events {
                splitter: Splitter::default(),
                hide_usage: false,
                hide_progress: false,
            },
            recording: test_recording(crate::config::Api::OpenAi),
            _slot: None,
        };
        assert!(relay.read(Bytes::from("data: {\"choices\":[]}")).is_empty());
        assert_eq!(
            relay.end().await.unwrap(),
            Bytes::from("data: {\"choices\":[]}")
        );
    }

    #[tokio::test]
    async fn responses_end_without_a_terminal_fails_the_response() {
        let (capture, receiver) = test_capture(None);
        let mut relay = Relay {
            upstream: stream::empty::<Result<Bytes, std::io::Error>>(),
            format: Format::Responses {
                splitter: Splitter::default(),
                capture,
            },
            recording: test_recording(crate::config::Api::Responses),
            _slot: None,
        };
        let task = acknowledge_next(receiver);
        let out = relay.end().await.unwrap();
        assert!(
            out.starts_with(b"event: response.failed\ndata: "),
            "{out:?}"
        );
        assert_eq!(
            event_data(&out)["response"]["error"]["message"],
            "the upstream response ended without a terminal event"
        );
        assert_eq!(task.await.unwrap()["status"], "failed");
    }

    #[tokio::test]
    async fn responses_end_terminates_a_partial_event_before_failing() {
        let (capture, receiver) = test_capture(None);
        let mut relay = Relay {
            upstream: stream::empty::<Result<Bytes, std::io::Error>>(),
            format: Format::Responses {
                splitter: Splitter::default(),
                capture,
            },
            recording: test_recording(crate::config::Api::Responses),
            _slot: None,
        };
        assert!(
            relay
                .read(Bytes::from(
                    "data: {\"type\":\"response.output_text.delta\",\"delta\":\"hi\"}"
                ))
                .is_empty()
        );
        let task = acknowledge_next(receiver);
        let out = relay.end().await.unwrap();
        let text = String::from_utf8(out.to_vec()).unwrap();
        assert!(text.contains("response.output_text.delta"), "{text}");
        assert!(text.contains("event: response.failed"), "{text}");
        assert!(
            text.find("response.output_text.delta").unwrap()
                < text.find("event: response.failed").unwrap()
        );
        task.await.unwrap();
    }

    #[tokio::test]
    async fn responses_end_processes_a_terminal_in_the_eof_tail() {
        let (capture, receiver) = test_capture(None);
        let mut relay = Relay {
            upstream: stream::empty::<Result<Bytes, std::io::Error>>(),
            format: Format::Responses {
                splitter: Splitter::default(),
                capture,
            },
            recording: test_recording(crate::config::Api::Responses),
            _slot: None,
        };
        assert!(
            relay
                .read(Bytes::from(
                    "data: {\"type\":\"response.completed\",\"response\":{\"output\":[{\"id\":\"msg_1\"}]}}"
                ))
                .is_empty()
        );
        let task = acknowledge_next(receiver);
        let out = relay.end().await.unwrap();
        assert!(out.starts_with(b"event: response.completed\n"), "{out:?}");
        assert_eq!(event_data(&out)["response"]["output"][0]["id"], "msg_1");
        assert_eq!(task.await.unwrap()["output"][0]["id"], "msg_1");
        // A second end has nothing left to send.
        assert!(relay.end().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn responses_end_drops_a_tail_arriving_after_a_terminal() {
        let (capture, receiver) = test_capture(None);
        let mut relay = Relay {
            upstream: stream::empty::<Result<Bytes, std::io::Error>>(),
            format: Format::Responses {
                splitter: Splitter::default(),
                capture,
            },
            recording: test_recording(crate::config::Api::Responses),
            _slot: None,
        };
        let task = acknowledge_next(receiver);
        let out = relay.read(Bytes::from(
            "data: {\"type\":\"response.completed\",\"response\":{\"output\":[]}}\n\n",
        ));
        assert!(out.starts_with(b"event: response.completed\n"), "{out:?}");
        assert!(
            relay
                .read(Bytes::from(
                    "data: {\"type\":\"response.output_text.delta\",\"delta\":\"late\"}"
                ))
                .is_empty()
        );
        assert!(relay.end().await.unwrap().is_empty());
        assert_eq!(task.await.unwrap()["status"], "completed");
    }

    #[tokio::test]
    async fn responses_end_reports_an_unacknowledged_terminal() {
        let (capture, mut receiver) = test_capture(None);
        let mut relay = Relay {
            upstream: stream::empty::<Result<Bytes, std::io::Error>>(),
            format: Format::Responses {
                splitter: Splitter::default(),
                capture,
            },
            recording: test_recording(crate::config::Api::Responses),
            _slot: None,
        };
        let out = relay.read(Bytes::from(
            "data: {\"type\":\"response.completed\",\"response\":{\"output\":[]}}\n\n",
        ));
        assert!(out.starts_with(b"event: response.completed\n"), "{out:?}");
        let (_, acknowledge) = receiver.recv().await.unwrap();
        drop(acknowledge);
        let error = relay.end().await.unwrap_err();
        assert_eq!(
            error.to_string(),
            "Responses persistence was not acknowledged"
        );
        let (failed, acknowledge) = receiver.recv().await.unwrap();
        assert_eq!(failed["status"], "failed");
        acknowledge.send(()).unwrap();
        assert!(relay.wait_terminal().await);
    }

    #[tokio::test]
    async fn relay_abort_sends_an_interruption_only_for_responses() {
        let mut relay = Relay {
            upstream: stream::empty::<Result<Bytes, std::io::Error>>(),
            format: Format::Events {
                splitter: Splitter::default(),
                hide_usage: false,
                hide_progress: false,
            },
            recording: test_recording(crate::config::Api::OpenAi),
            _slot: None,
        };
        assert!(relay.wait_terminal().await);
        relay.abort().await;
        relay.acknowledge_failed();

        let (capture, receiver) = test_capture(None);
        let mut relay = Relay {
            upstream: stream::empty::<Result<Bytes, std::io::Error>>(),
            format: Format::Responses {
                splitter: Splitter::default(),
                capture,
            },
            recording: test_recording(crate::config::Api::Responses),
            _slot: None,
        };
        let task = acknowledge_next(receiver);
        relay.abort().await;
        assert_eq!(task.await.unwrap()["status"], "failed");
        assert!(relay.wait_terminal().await);
    }

    #[tokio::test]
    async fn body_forwards_whole_answers_in_chunks() {
        let upstream = stream::iter(vec![
            Ok::<Bytes, std::io::Error>(Bytes::from("{\"id\": \"chat")),
            Ok(Bytes::from("\", \"usage\": {\"prompt_tokens\": 1}}")),
        ]);
        let bytes = axum::body::to_bytes(
            body(
                upstream,
                Format::whole(),
                test_recording(crate::config::Api::OpenAi),
                None,
            ),
            usize::MAX,
        )
        .await
        .unwrap();
        assert_eq!(
            &bytes[..],
            b"{\"id\": \"chat\", \"usage\": {\"prompt_tokens\": 1}}"
        );
    }

    #[tokio::test]
    async fn body_hides_usage_and_ends_cleanly() {
        let upstream = stream::iter(vec![
            Ok::<Bytes, std::io::Error>(Bytes::from(
                "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":9}}\n",
            )),
            Ok(Bytes::from(
                "\ndata: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\n",
            )),
        ]);
        let bytes = axum::body::to_bytes(
            body(
                upstream,
                Format::Events {
                    splitter: Splitter::default(),
                    hide_usage: true,
                    hide_progress: false,
                },
                test_recording(crate::config::Api::OpenAi),
                None,
            ),
            usize::MAX,
        )
        .await
        .unwrap();
        let text = String::from_utf8(bytes.to_vec()).unwrap();
        assert!(!text.contains("usage"), "{text}");
        assert!(text.contains("hi"), "{text}");

        let bytes = axum::body::to_bytes(
            body(
                stream::empty::<Result<Bytes, std::io::Error>>(),
                Format::Events {
                    splitter: Splitter::default(),
                    hide_usage: false,
                    hide_progress: false,
                },
                test_recording(crate::config::Api::OpenAi),
                None,
            ),
            usize::MAX,
        )
        .await
        .unwrap();
        assert!(bytes.is_empty());
    }

    #[tokio::test]
    async fn body_reports_an_upstream_error() {
        let upstream = stream::iter(vec![
            Ok(Bytes::from("data: {\"choices\":[]}\n\n")),
            Err(std::io::Error::other("boom")),
        ]);
        let error = axum::body::to_bytes(
            body(
                upstream,
                Format::Events {
                    splitter: Splitter::default(),
                    hide_usage: false,
                    hide_progress: false,
                },
                test_recording(crate::config::Api::OpenAi),
                None,
            ),
            usize::MAX,
        )
        .await
        .unwrap_err();
        assert!(format!("{error:?}").contains("boom"), "{error:?}");
    }

    #[tokio::test]
    async fn body_waits_for_terminal_acknowledgement_and_ignores_later_chunks() {
        let (capture, receiver) = test_capture(Some("conv_gateway"));
        let task = acknowledge_next(receiver);
        let upstream = stream::iter(vec![
            Ok::<Bytes, std::io::Error>(Bytes::from(
                "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_upstream\",\"conversation\":{\"id\":\"conv_upstream\"},\"output\":[]}}\n\n",
            )),
            Ok(Bytes::from(
                "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_upstream\",\"output\":[{\"id\":\"msg_1\"}]}}\n\n",
            )),
            Ok(Bytes::from(
                "data: {\"type\":\"response.output_text.delta\",\"delta\":\"late\"}\n\n",
            )),
        ]);
        let bytes = axum::body::to_bytes(
            body(
                upstream,
                Format::Responses {
                    splitter: Splitter::default(),
                    capture,
                },
                test_recording(crate::config::Api::Responses),
                None,
            ),
            usize::MAX,
        )
        .await
        .unwrap();
        let text = String::from_utf8(bytes.to_vec()).unwrap();
        assert!(text.contains("resp_gateway"), "{text}");
        assert!(text.contains("conv_gateway"), "{text}");
        assert!(text.contains("response.completed"), "{text}");
        assert!(text.contains("msg_1"), "{text}");
        assert!(!text.contains("late"), "{text}");
        assert!(!text.contains("resp_upstream"), "{text}");
        let persisted = task.await.unwrap();
        assert_eq!(persisted["status"], "completed");
        assert_eq!(persisted["output"][0]["id"], "msg_1");
    }

    #[tokio::test]
    async fn body_fails_a_responses_stream_without_a_terminal() {
        let (capture, receiver) = test_capture(None);
        let task = acknowledge_next(receiver);
        let upstream = stream::iter(vec![Ok::<Bytes, std::io::Error>(Bytes::from(
            "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_upstream\",\"output\":[]}}\n\n",
        ))]);
        let bytes = axum::body::to_bytes(
            body(
                upstream,
                Format::Responses {
                    splitter: Splitter::default(),
                    capture,
                },
                test_recording(crate::config::Api::Responses),
                None,
            ),
            usize::MAX,
        )
        .await
        .unwrap();
        let text = String::from_utf8(bytes.to_vec()).unwrap();
        assert!(text.contains("resp_gateway"), "{text}");
        assert!(text.contains("event: response.failed"), "{text}");
        assert!(
            text.contains("the upstream response ended without a terminal event"),
            "{text}"
        );
        assert_eq!(task.await.unwrap()["status"], "failed");
    }

    #[tokio::test]
    async fn body_processes_a_responses_terminal_without_a_trailing_blank_line() {
        let (capture, receiver) = test_capture(None);
        let task = acknowledge_next(receiver);
        let upstream = stream::iter(vec![Ok::<Bytes, std::io::Error>(Bytes::from(
            "data: {\"type\":\"response.completed\",\"response\":{\"output\":[]}}",
        ))]);
        let bytes = axum::body::to_bytes(
            body(
                upstream,
                Format::Responses {
                    splitter: Splitter::default(),
                    capture,
                },
                test_recording(crate::config::Api::Responses),
                None,
            ),
            usize::MAX,
        )
        .await
        .unwrap();
        assert!(
            String::from_utf8(bytes.to_vec())
                .unwrap()
                .contains("response.completed")
        );
        assert_eq!(task.await.unwrap()["status"], "completed");
    }

    #[tokio::test]
    async fn body_aborts_a_responses_stream_when_upstream_fails() {
        let (capture, mut receiver) = test_capture(None);
        let task = tokio::spawn(async move {
            let (response, acknowledge) = receiver.recv().await.unwrap();
            assert_eq!(response["status"], "failed");
            assert_eq!(
                response["error"]["message"],
                "the upstream response was interrupted"
            );
            acknowledge.send(()).unwrap();
            response
        });
        let upstream = stream::iter(vec![
            Ok(Bytes::from(
                "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_upstream\",\"output\":[]}}\n\n",
            )),
            Err(std::io::Error::other("boom")),
        ]);
        let error = axum::body::to_bytes(
            body(
                upstream,
                Format::Responses {
                    splitter: Splitter::default(),
                    capture,
                },
                test_recording(crate::config::Api::Responses),
                None,
            ),
            usize::MAX,
        )
        .await
        .unwrap_err();
        assert!(format!("{error:?}").contains("boom"), "{error:?}");
        assert_eq!(task.await.unwrap()["status"], "failed");
    }

    #[tokio::test]
    async fn body_replaces_a_terminal_whose_acknowledgement_was_dropped() {
        let (capture, mut receiver) = test_capture(None);
        let task = tokio::spawn(async move {
            let (_, acknowledge) = receiver.recv().await.unwrap();
            drop(acknowledge);
            let (failed, acknowledge) = receiver.recv().await.unwrap();
            assert_eq!(failed["status"], "failed");
            // The body does not wait for this acknowledgement, so the
            // capture may already be dropped by the time it is sent.
            let _ = acknowledge.send(());
            failed
        });
        let upstream = stream::iter(vec![Ok::<Bytes, std::io::Error>(Bytes::from(
            "data: {\"type\":\"response.completed\",\"response\":{\"output\":[]}}\n\n",
        ))]);
        let error = axum::body::to_bytes(
            body(
                upstream,
                Format::Responses {
                    splitter: Splitter::default(),
                    capture,
                },
                test_recording(crate::config::Api::Responses),
                None,
            ),
            usize::MAX,
        )
        .await
        .unwrap_err();
        assert!(
            format!("{error:?}").contains("Responses persistence was not acknowledged"),
            "{error:?}"
        );
        assert_eq!(task.await.unwrap()["status"], "failed");
    }
}
