//! Answers: from `/v1/chat/completions` to `/v1/responses`.

use std::collections::HashMap;

use serde_json::{Map, Value, json};

use super::tools::{self, Tool};
use crate::{db::now_ms, proxy::forward::new_id};

/// Builds a response from the pieces of a chat completion. An unstreamed one is a single piece.
pub struct Answer {
    /// The response without what is only known at the end.
    response: Value,
    /// Number of the next event.
    sequence: u64,
    is_started: bool,
    is_finished: bool,
    /// Finished items, and running ones as they were announced.
    output: Vec<Value>,
    /// The text that is being written.
    writing: Option<Writing>,
    /// Calls can take turns, so they are all open until the end.
    calls: Vec<Call>,
    /// What the functions of the chat stand for.
    tools: HashMap<String, Tool>,
    finish_reason: Option<String>,
    usage: Value,
    /// The engine's own measurements, for the metrics.
    timings: Value,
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

    fn part(self, text: &str, logprobs: &[Value]) -> Value {
        match self {
            Self::Reasoning => json!({"type": "reasoning_text", "text": text}),
            Self::Text => {
                json!({"type": "output_text", "text": text, "annotations": [], "logprobs": logprobs})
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
    /// `written` is the arguments, or the input of a custom tool.
    fn item(&self, id: &Value, status: &str, tool: &Tool, written: &str) -> Value {
        let (kind, field) = if tool.is_custom {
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
    pub fn new(request: &Map<String, Value>) -> Self {
        let set = |name: &str| request.get(name).filter(|value| !value.is_null());
        let or = |name: &str, default: Value| set(name).cloned().unwrap_or(default);
        let reasoning = |name: &str| set("reasoning").map(|reasoning| reasoning[name].clone());
        let format = set("text").map(|text| &text["format"]);
        let format = format.filter(|format| !format.is_null());
        let response = json!({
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
        let tools = set("tools").and_then(Value::as_array);
        // A request with others was not translated.
        let tools = tools.and_then(|tools| tools::functions(tools).ok());
        let tools = tools.map(|(_, tools)| tools).unwrap_or_default();
        Self {
            response,
            sequence: 0,
            is_started: false,
            is_finished: false,
            output: Vec::new(),
            writing: None,
            calls: Vec::new(),
            tools,
            finish_reason: None,
            usage: Value::Null,
            timings: Value::Null,
        }
    }

    /// Whether the terminal event was made. Nothing may follow it.
    pub const fn is_finished(&self) -> bool {
        self.is_finished
    }

    /// The response to an unstreamed completion; none if it is no completion.
    pub fn whole(mut self, completion: &Value) -> Option<Value> {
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
        let mut last = self.end().pop()?;
        if last["type"] == "response.failed" {
            return None;
        }
        let mut response = last["response"].take();
        if last["timings"].is_object() {
            response["timings"] = last["timings"].take();
        }
        Some(response)
    }

    /// The events for a chunk of a stream.
    pub fn chunk(&mut self, chunk: &Value) -> Vec<Value> {
        let mut events = Vec::new();
        if self.is_finished {
            return events;
        }
        if !chunk["error"].is_null() {
            let message = chunk["error"]["message"].as_str();
            return self.fail(message.unwrap_or("the backend returned an error"));
        }
        self.start(chunk, &mut events);
        for (name, kept) in [("usage", &mut self.usage), ("timings", &mut self.timings)] {
            if chunk[name].is_object() {
                kept.clone_from(&chunk[name]);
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
        if self.is_finished {
            return Vec::new();
        }
        if self.calls.iter().any(|call| call.index.is_none()) {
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
        self.finish_writing(written, &mut events);
        let calls = std::mem::take(&mut self.calls);
        for (i, call) in calls.iter().enumerate() {
            let is_last = i + 1 == calls.len();
            self.finish_call(
                call,
                if is_last { status } else { "completed" },
                &mut events,
            );
        }
        self.response["incomplete_details"] =
            reason.map_or(Value::Null, |reason| json!({"reason": reason}));
        events.push(self.terminal(status));
        events
    }

    /// Ends the response with an error.
    pub fn fail(&mut self, message: &str) -> Vec<Value> {
        let mut events = Vec::new();
        if self.is_finished {
            return events;
        }
        self.start(&Value::Null, &mut events);
        for item in &mut self.output {
            if item["status"] == "in_progress" {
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
    }

    fn terminal(&mut self, status: &str) -> Value {
        self.is_finished = true;
        self.response["status"] = status.into();
        self.response["output"] = std::mem::take(&mut self.output).into();
        self.response["usage"] = usage(&self.usage);
        let mut fields = json!({"response": self.response.take()});
        if self.timings.is_object() {
            fields["timings"] = self.timings.take();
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
            is_custom: false,
        })
    }

    fn write(&mut self, kind: Kind, text: Option<&str>, logprobs: &Value, events: &mut Vec<Value>) {
        let Some(text) = text.filter(|text| !text.is_empty()) else {
            return;
        };
        if self.writing.as_ref().is_some_and(|w| w.kind != kind) {
            self.finish_writing("completed", events);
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
                "item_id": id, "output_index": index, "content_index": 0, "part": kind.part("", &[]),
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

    fn finish_writing(&mut self, status: &str, events: &mut Vec<Value>) {
        let Some(writing) = self.writing.take() else {
            return;
        };
        let (kind, index) = (writing.kind, writing.index);
        let id = self.output[index]["id"].clone();
        let part = kind.part(&writing.text, &writing.logprobs);
        let place = json!({"item_id": id, "output_index": index, "content_index": 0});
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
        self.finish_writing("completed", events);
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
        let index = if let Some(index) = call.index {
            index
        } else {
            call.id.get_or_insert_with(|| new_id("call_"));
            // What came before the name has not been sent yet.
            delta.clone_from(&call.arguments);
            let prefix = if tool.is_custom { "ctc_" } else { "fc_" };
            let item = call.item(&new_id(prefix).into(), "in_progress", &tool, "");
            let index = self.add_item(&item, events);
            self.calls[place].index = Some(index);
            index
        };
        // The input of a custom tool is inside of the arguments, so it is only known at the end.
        if !delta.is_empty() && !tool.is_custom {
            let fields = json!({
                "item_id": self.output[index]["id"], "output_index": index, "delta": delta,
            });
            events.push(self.event("response.function_call_arguments.delta", fields));
        }
    }

    fn finish_call(&mut self, call: &Call, status: &str, events: &mut Vec<Value>) {
        let Some(index) = call.index else { return };
        let id = self.output[index]["id"].clone();
        let tool = self.tool(&call.name);
        if tool.is_custom {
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
