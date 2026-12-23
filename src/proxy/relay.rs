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
}

impl Format {
    pub const fn whole() -> Self {
        Self::Whole {
            collected: Vec::new(),
            held: Bytes::new(),
        }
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
    recording: Recording,
    slot: Option<SlotGuard>,
) -> Body
where
    S: Stream<Item = Result<Bytes, E>> + Send + Unpin + 'static,
    E: std::error::Error + Send + Sync + 'static,
{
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
            Format::Events {
                splitter,
                hide_usage,
            } => {
                let mut out = Vec::new();
                for event in splitter.push(&chunk) {
                    let value = data(&event).and_then(|d| serde_json::from_str::<Value>(&d).ok());
                    if let Some(value) = value {
                        self.recording.meter.event(&value);
                        if *hide_usage && is_usage_event(&value) {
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
                    self.recording.meter.whole(&answer);
                }
                std::mem::take(held)
            }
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
        recording.meter.event(&value);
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

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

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
}
