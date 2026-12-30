use std::{
    collections::VecDeque,
    convert::Infallible,
    future::ready,
    sync::{Arc, Mutex},
};

mod code;
mod computer;
mod file_search;
mod mcp;

use super::*;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde_json::json;

fn object(value: &Value) -> Map<String, Value> {
    value.as_object().unwrap().clone()
}

fn chat(request: &Value) -> Value {
    to_chat(request.as_object().unwrap(), &Hosted::ALL)
        .unwrap()
        .into()
}

fn refusal(request: &Value) -> String {
    let hosted = Hosted {
        search: Err(NO_SEARCH_ENGINE.to_owned()),
        image: Err("no image model".to_owned()),
        mcp: Err("no MCP server".to_owned()),
        files: Err("no such store".to_owned()),
        code: Err("no sandbox".to_owned()),
    };
    to_chat(request.as_object().unwrap(), &hosted)
        .unwrap_err()
        .to_string()
}

fn messages(input: &Value) -> Value {
    chat(&json!({"input": input}))["messages"].take()
}

fn chunk(delta: &Value) -> Value {
    json!({"model": "engine", "choices": [{"index": 0, "delta": delta, "finish_reason": null}]})
}

fn finish(reason: &str) -> Value {
    json!({"choices": [{"index": 0, "delta": {}, "finish_reason": reason}]})
}

/// Encodes chunks as an engine does.
fn stream_of(chunks: &[Value]) -> Vec<u8> {
    let events = chunks.iter().map(|chunk| format!("data: {chunk}\n\n"));
    events.collect::<String>().into_bytes()
}

/// The events of a stream that arrives in pieces of a size.
async fn translated(bytes: &[u8], size: usize) -> Vec<Value> {
    let request = object(&json!({"model": "model-a", "input": "hi"}));
    translated_for(&request, bytes, size).await
}

async fn translated_for(request: &Map<String, Value>, bytes: &[u8], size: usize) -> Vec<Value> {
    let gateway = Scripted::default();
    events_of(request, stream_response(bytes, size), gateway).await
}

/// The answer of an engine that arrives in pieces of a size.
fn stream_response(bytes: &[u8], size: usize) -> reqwest::Response {
    let pieces: Vec<_> = bytes
        .chunks(size)
        .map(|piece| Ok::<_, Infallible>(Bytes::copy_from_slice(piece)))
        .collect();
    let body = reqwest::Body::wrap_stream(stream::iter(pieces));
    let response = axum::http::Response::builder().header("content-type", "text/event-stream");
    response.body(body).unwrap().into()
}

fn whole_response(status: u16, answer: &Value) -> reqwest::Response {
    let response = axum::http::Response::builder().status(status);
    response.body(answer.to_string()).unwrap().into()
}

/// A query and its domains.
type Search = (String, Vec<String>);

/// Plays the engine after the first answer, and the search engine.
#[derive(Clone, Default)]
struct Scripted {
    answers: Arc<Mutex<VecDeque<reqwest::Response>>>,
    /// The chats it was asked.
    asked: Arc<Mutex<Vec<Value>>>,
    searched: Arc<Mutex<Vec<Search>>>,
    file_searches: Arc<Mutex<Vec<(String, FileSearch)>>>,
    ordered: Arc<Mutex<Vec<Order>>>,
    called: Arc<Mutex<Vec<McpCall>>>,
    codes: Arc<Mutex<Vec<String>>>,
}

impl Scripted {
    fn new(answers: impl IntoIterator<Item = reqwest::Response>) -> Self {
        Self {
            answers: Arc::new(Mutex::new(answers.into_iter().collect())),
            ..Self::default()
        }
    }

    fn asked(&self) -> Vec<Value> {
        self.asked.lock().unwrap().clone()
    }

    fn queries(&self) -> Vec<String> {
        let searched = self.searched.lock().unwrap();
        searched.iter().map(|(query, _)| query.clone()).collect()
    }
}

impl Gateway for Scripted {
    /// Repeats the arguments.
    fn call(
        &self,
        call: &McpCall,
    ) -> impl Future<Output = Result<String, mcp_client::Error>> + Send {
        self.called.lock().unwrap().push(call.clone());
        ready(match call.tool.as_str() {
            "broken" => Err(mcp_client::Error::Tool("out of order".to_owned())),
            "gone" => Err(mcp_client::Error::TimedOut(60)),
            _ => Ok(call.arguments.clone()),
        })
    }

    fn ask(
        &self,
        chat: Map<String, Value>,
    ) -> impl Future<Output = Result<reqwest::Response, SendError>> + Send {
        self.asked.lock().unwrap().push(chat.into());
        let answer = self.answers.lock().unwrap().pop_front();
        ready(answer.ok_or(SendError::TimedOut))
    }

    fn search(
        &self,
        query: &str,
        domains: &[String],
    ) -> impl Future<Output = Option<Vec<Value>>> + Send {
        let search = (query.to_owned(), domains.to_vec());
        self.searched.lock().unwrap().push(search);
        ready((query != "broken").then(|| vec![page(query)]))
    }

    fn max_searches(&self) -> usize {
        3
    }

    fn search_files(
        &self,
        query: &str,
        options: &FileSearch,
    ) -> impl Future<Output = Option<Vec<Value>>> + Send {
        let search = (query.to_owned(), options.clone());
        self.file_searches.lock().unwrap().push(search);
        ready(match query {
            "broken" => None,
            "nothing" => Some(Vec::new()),
            _ => Some(vec![json!({
                "file_id": "file-1", "filename": "report.pdf", "score": 0.9, "attributes": {},
                "text": format!("All about {query}"),
            })]),
        })
    }

    fn max_file_searches(&self) -> usize {
        2
    }

    fn container(&self) -> String {
        "cntr_1".to_owned()
    }

    fn made(&self) -> Vec<Made> {
        vec![Made {
            id: "cfile_old".to_owned(),
            path: "old.csv".to_owned(),
        }]
    }

    /// Prints the code and writes what comes after `write `.
    fn run(&self, code: &str) -> impl Future<Output = Executed> + Send {
        self.codes.lock().unwrap().push(code.to_owned());
        let container = if code == "expired" {
            "cntr_2"
        } else {
            "cntr_1"
        };
        let made = code.strip_prefix("write ").map(|path| Made {
            id: format!("cfile_{path}"),
            path: path.to_owned(),
        });
        let image = match code {
            "plot" => Some("data:image/png;base64,AAAA".to_owned()),
            "huge" => Some("A".repeat(MAX_PICTURE_BYTES + 1)),
            _ => None,
        };
        let output = Output {
            logs: code.to_owned(),
            images: image.into_iter().collect(),
            files: made.into_iter().collect(),
        };
        ready(Executed {
            container: container.to_owned(),
            output: if code == "broken" {
                Err("it took too much memory".to_owned())
            } else {
                Ok(output)
            },
        })
    }

    fn max_runs(&self) -> usize {
        3
    }

    /// Takes 40 seconds for each picture, whose content is the prompt.
    async fn draw(&self, order: Order) -> Result<Drawn, String> {
        tokio::time::sleep(Duration::from_secs(40)).await;
        let prompt = order.prompt.clone();
        self.ordered.lock().unwrap().push(order);
        match prompt.as_str() {
            "broken" => Err("the paint is dry".to_owned()),
            "huge" => Ok(Drawn {
                data: "A".repeat(MAX_PICTURE_BYTES + 1),
                format: None,
            }),
            _ => Ok(Drawn {
                data: STANDARD.encode(prompt),
                format: Some("webp"),
            }),
        }
    }
}

fn page(query: &str) -> Value {
    json!({
        "type": "text_result", "url": format!("https://{query}.example/"),
        "title": format!("About {query}"), "snippet": "Text",
    })
}

async fn events_of(
    request: &Map<String, Value>,
    upstream: reqwest::Response,
    gateway: Scripted,
) -> Vec<Value> {
    let rounds = Rounds::new(request, Vec::new(), gateway);
    let out: Vec<_> = events(upstream, rounds).collect().await;
    let mut splitter = Splitter::default();
    let mut events = Vec::new();
    for bytes in out {
        for event in splitter.push(&bytes.unwrap()) {
            let Some(data) = data(&event) else { continue };
            let value: Value = serde_json::from_str(&data).unwrap();
            let name = format!("event: {}\n", value["type"].as_str().unwrap());
            assert!(event.starts_with(name.as_bytes()));
            events.push(value);
        }
    }
    assert_eq!(splitter.finish(), b"");
    for (i, event) in events.iter().enumerate() {
        assert_eq!(event["sequence_number"], i, "{event}");
    }
    events
}

async fn of_chunks(chunks: &[Value]) -> Vec<Value> {
    let mut bytes = stream_of(chunks);
    bytes.extend_from_slice(b"data: [DONE]\n\n");
    translated(&bytes, bytes.len()).await
}

fn kinds(events: &[Value]) -> Vec<&str> {
    let kinds = events.iter().map(|event| event["type"].as_str().unwrap());
    kinds
        .map(|kind| kind.strip_prefix("response.").unwrap())
        .collect()
}

/// Leaves out the generated ids, after a check that they are there.
fn without_ids(mut output: Value) -> Value {
    for item in output.as_array_mut().unwrap() {
        let id = item.as_object_mut().unwrap().remove("id").unwrap();
        assert!(id.as_str().unwrap().len() > 10);
    }
    output
}

#[test]
fn translates_the_fields_of_a_request() {
    let request = json!({
        "model": "model-a", "input": "hi", "instructions": "Be brief.", "stream": true,
        "max_output_tokens": 9, "temperature": 0.5, "top_k": 3, "top_logprobs": 2,
        "reasoning": {"effort": "low", "summary": "auto"},
        "text": {
            "verbosity": "low",
            "format": {"type": "json_schema", "name": "x", "schema": {"type": "object"}, "strict": true},
        },
        "tools": [{"type": "function", "name": "read", "description": null, "parameters": {"type": "object"}, "strict": false}],
        "tool_choice": {"type": "function", "name": "read"}, "parallel_tool_calls": false,
        "store": false, "background": false, "metadata": {"a": "b"}, "truncation": "auto",
        "include": ["reasoning.encrypted_content"], "stream_options": {"include_obfuscation": false},
    });
    assert_eq!(
        chat(&request),
        json!({
            "model": "model-a", "stream": true, "temperature": 0.5, "top_k": 3,
            "messages": [
                {"role": "system", "content": "Be brief."},
                {"role": "user", "content": "hi"},
            ],
            "stream_options": {"include_usage": true}, "max_tokens": 9, "reasoning_effort": "low",
            "response_format": {
                "type": "json_schema",
                "json_schema": {"name": "x", "schema": {"type": "object"}, "strict": true},
            },
            "logprobs": true, "top_logprobs": 2,
            "tools": [{"type": "function", "function": {"name": "read", "parameters": {"type": "object"}, "strict": false}}],
            "tool_choice": {"type": "function", "function": {"name": "read"}},
            "parallel_tool_calls": false,
        })
    );
}

#[test]
fn leaves_out_defaults_that_engines_refuse() {
    let request = json!({
        "model": "model-a", "input": "hi", "stream": false, "tools": [], "tool_choice": "auto",
        "parallel_tool_calls": true, "text": {"format": {"type": "text"}}, "reasoning": null,
        "max_output_tokens": null, "context_management": null,
    });
    let messages = json!([{"role": "user", "content": "hi"}]);
    let expected = json!({"model": "model-a", "stream": false, "messages": messages});
    assert_eq!(chat(&request), expected);
}

#[test]
fn offers_only_the_allowed_tools() {
    let tool = |name| json!({"type": "function", "name": name});
    let chat = chat(&json!({
        "input": "hi", "tools": [tool("a"), tool("b")],
        "tool_choice": {"type": "allowed_tools", "mode": "required", "tools": [tool("b")]},
    }));
    assert_eq!(
        chat["tools"],
        json!([{"type": "function", "function": {"name": "b"}}])
    );
    assert_eq!(chat["tool_choice"], "required");
}

#[test]
fn joins_the_items_of_a_turn() {
    let call =
        |id| json!({"type": "function_call", "call_id": id, "name": "read", "arguments": "{}"});
    let result = |id| json!({"type": "function_call_output", "call_id": id, "output": "ok"});
    let made =
        |id| json!({"id": id, "type": "function", "function": {"name": "read", "arguments": "{}"}});
    let told = |id| json!({"role": "tool", "tool_call_id": id, "content": "ok", "name": "read"});
    let input = json!([
        {"role": "developer", "content": "One."},
        {"type": "message", "role": "system", "content": [{"type": "input_text", "text": "Two."}]},
        {"role": "user", "content": "hi"},
        {"type": "reasoning", "id": "rs_1", "summary": [], "content": [{"type": "reasoning_text", "text": "Hm."}]},
        {"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "Wait."}]},
        call("1"), call("2"), result("1"), result("2"),
        {"type": "reasoning", "id": "rs_2", "summary": [], "encrypted_content": "secret"},
        call("3"), result("3"),
        {"role": "developer", "content": "Three."},
        {"type": "message", "role": "assistant", "content": [{"type": "refusal", "refusal": "No."}]},
        {"type": "message", "role": "assistant", "content": "Never."},
        {"type": "reasoning", "id": "rs_3", "summary": [{"type": "summary_text", "text": "cut off"}]},
    ]);
    let request = json!({"instructions": "Zero.", "input": input});
    assert_eq!(
        chat(&request)["messages"],
        json!([
            {"role": "system", "content": "Zero.\n\nOne.\n\nTwo."},
            {"role": "user", "content": "hi"},
            {"role": "assistant", "content": "Wait.", "reasoning_content": "Hm.", "tool_calls": [made("1"), made("2")]},
            told("1"), told("2"),
            {"role": "assistant", "content": null, "tool_calls": [made("3")]},
            told("3"),
            {"role": "system", "content": "Three."},
            {"role": "assistant", "content": "No."},
            {"role": "assistant", "content": "Never."},
        ])
    );
}

#[test]
fn text_after_a_call_stays_before_its_result() {
    let messages = messages(&json!([
        {"role": "user", "content": "hi"},
        {"type": "function_call", "call_id": "1", "name": "read", "arguments": "{}"},
        {"role": "assistant", "content": "Reading."},
        {"type": "function_call_output", "call_id": "1", "output": "ok"},
    ]));
    assert_eq!(messages[1]["content"], "Reading.");
    assert_eq!(messages[1]["tool_calls"][0]["id"], "1");
    assert_eq!(messages[2]["role"], "tool");
}

#[test]
fn translates_media() {
    let picture = json!({"type": "input_image", "image_url": "data:,", "detail": "low"});
    let shown = json!({"type": "image_url", "image_url": {"url": "data:,", "detail": "low"}});
    let sound = json!({"type": "input_audio", "input_audio": {"data": "", "format": "wav"}});
    let messages = messages(&json!([
        {"role": "user", "content": [{"type": "input_text", "text": "Look"}, picture, sound]},
        {"type": "function_call_output", "call_id": "1", "output": [picture]},
    ]));
    assert_eq!(
        messages[0]["content"],
        json!([{"type": "text", "text": "Look"}, shown, sound])
    );
    assert_eq!(messages[1]["content"], json!([shown]));
}

#[test]
fn refuses_what_would_get_lost() {
    let input = |item: Value| json!({"input": [item]});
    let user = |part: Value| json!({"input": [{"role": "user", "content": [part]}]});
    for (request, expected) in [
        (
            json!({"input": "hi", "tools": [{"type": "web_search"}]}),
            "tools[0]",
        ),
        (
            json!({"input": "hi", "tool_choice": {"type": "mcp"}}),
            "tool_choice",
        ),
        (
            json!({"input": "hi", "context_management": []}),
            "context_management",
        ),
        (
            json!({"input": "hi", "text": {"format": {"type": "grammar"}}}),
            "text.format",
        ),
        (json!({}), "input"),
        (json!({"input": 1}), "input"),
        (
            input(json!({"type": "compaction", "encrypted_content": "x"})),
            "compaction",
        ),
        (
            input(json!({"type": "function_call", "name": "x", "arguments": ""})),
            "input[0].call_id",
        ),
        (
            input(json!({"role": "robot", "content": ""})),
            "input[0].role",
        ),
        (
            user(json!({"type": "input_image", "file_id": "file_1"})),
            "content[0].file_id",
        ),
        (
            user(json!({"type": "input_file", "file_data": "x"})),
            "input_file",
        ),
    ] {
        let message = refusal(&request);
        assert!(message.contains(expected), "{message}");
    }
}

#[tokio::test]
async fn streams_every_kind_of_item() {
    let call = |call: Value| chunk(&json!({"tool_calls": [call]}));
    let chunks = [
        chunk(&json!({"role": "assistant", "content": null})),
        json!({"choices": [], "prompt_progress": {"total": 9, "processed": 3}}),
        chunk(&json!({"reasoning_content": "Hm"})),
        chunk(&json!({"reasoning_content": "."})),
        chunk(&json!({"content": "Let me "})),
        chunk(&json!({"content": "see."})),
        call(
            json!({"index": 0, "id": "c1", "type": "function", "function": {"name": "read", "arguments": ""}}),
        ),
        call(json!({"index": 0, "function": {"arguments": "{\"a\""}})),
        call(json!({"index": 1, "id": "c2", "function": {"name": "list", "arguments": "{}"}})),
        call(json!({"index": 0, "function": {"arguments": ":1}"}})),
        finish("tool_calls"),
        json!({
            "choices": [],
            "usage": {"prompt_tokens": 9, "completion_tokens": 7, "prompt_tokens_details": {"cached_tokens": 4}},
            "timings": {"prompt_n": 5},
        }),
    ];
    let mut bytes = b": waiting\n\n".to_vec();
    bytes.extend(stream_of(&chunks));
    bytes.extend_from_slice(b"data: [DONE]\n\n");
    let events = translated(&bytes, bytes.len()).await;
    assert_eq!(
        kinds(&events),
        [
            "created",
            "in_progress",
            "output_item.added",
            "content_part.added",
            "reasoning_text.delta",
            "reasoning_text.delta",
            "reasoning_text.done",
            "content_part.done",
            "output_item.done",
            "output_item.added",
            "content_part.added",
            "output_text.delta",
            "output_text.delta",
            "output_text.done",
            "content_part.done",
            "output_item.done",
            "output_item.added",
            "function_call_arguments.delta",
            "output_item.added",
            "function_call_arguments.delta",
            "function_call_arguments.delta",
            "function_call_arguments.done",
            "output_item.done",
            "function_call_arguments.done",
            "output_item.done",
            "completed",
        ]
    );
    let last = events.last().unwrap();
    assert_eq!(last["timings"], json!({"prompt_n": 5}));
    let response = &last["response"];
    assert_eq!(response["id"], events[0]["response"]["id"]);
    assert_eq!(response["model"], "engine");
    assert_eq!(
        response["usage"],
        json!({
            "input_tokens": 9, "input_tokens_details": {"cached_tokens": 4},
            "output_tokens": 7, "output_tokens_details": {"reasoning_tokens": 0}, "total_tokens": 16,
        })
    );
    // The items are announced and finished under the same id and place.
    for (index, item) in response["output"].as_array().unwrap().iter().enumerate() {
        let of_item = events.iter().filter(|event| event["output_index"] == index);
        for event in of_item {
            let id = event.get("item_id").unwrap_or_else(|| &event["item"]["id"]);
            assert_eq!(*id, item["id"], "{event}");
        }
    }
    assert_eq!(
        without_ids(response["output"].clone()),
        json!([
            {"type": "reasoning", "status": "completed", "summary": [], "content": [{"type": "reasoning_text", "text": "Hm."}]},
            {"type": "message", "status": "completed", "role": "assistant", "content": [
                {"type": "output_text", "text": "Let me see.", "annotations": [], "logprobs": []},
            ]},
            {"type": "function_call", "status": "completed", "call_id": "c1", "name": "read", "arguments": "{\"a\":1}"},
            {"type": "function_call", "status": "completed", "call_id": "c2", "name": "list", "arguments": "{}"},
        ])
    );
    // It does not matter how the bytes are cut.
    for size in 1..80 {
        let others = translated(&bytes, size).await;
        assert_eq!(kinds(&others), kinds(&events), "{size}");
    }
}

#[tokio::test]
async fn ends_with_the_reason() {
    for (reason, kind, details) in [
        ("stop", "completed", Value::Null),
        (
            "length",
            "incomplete",
            json!({"reason": "max_output_tokens"}),
        ),
        (
            "content_filter",
            "incomplete",
            json!({"reason": "content_filter"}),
        ),
    ] {
        let events = of_chunks(&[chunk(&json!({"content": "Hi"})), finish(reason)]).await;
        let last = events.last().unwrap();
        assert_eq!(last["type"], format!("response.{kind}"));
        assert_eq!(last["response"]["status"], kind);
        assert_eq!(last["response"]["incomplete_details"], details);
        assert_eq!(last["response"]["output"][0]["status"], kind);
    }
}

#[tokio::test]
async fn failures_end_the_stream_once() {
    let hello = chunk(&json!({"content": "Hi"}));
    let error = json!({"error": {"message": "out of memory"}});
    let nameless = chunk(&json!({"tool_calls": [{"index": 0, "function": {"arguments": "{}"}}]}));
    let mut broken = stream_of(std::slice::from_ref(&hello));
    broken.extend_from_slice(b"data: {\n\n");
    broken.extend(stream_of(&[finish("stop")]));
    for (bytes, expected) in [
        (
            stream_of(&[hello.clone(), error, finish("stop")]),
            "out of memory",
        ),
        (stream_of(&[hello]), "without a finish reason"),
        (
            stream_of(&[nameless, finish("tool_calls")]),
            "without a name",
        ),
        (broken, "malformed"),
        (Vec::new(), "without a finish reason"),
    ] {
        let events = translated(&bytes, 7).await;
        let ends = events
            .iter()
            .filter(|event| event["type"] == "response.failed");
        assert_eq!(ends.count(), 1);
        let response = &events.last().unwrap()["response"];
        assert_eq!(response["status"], "failed");
        let message = response["error"]["message"].as_str().unwrap();
        assert!(message.contains(expected), "{message}");
        for item in response["output"].as_array().unwrap() {
            assert_eq!(item["status"], "incomplete");
        }
    }
}

#[tokio::test]
async fn a_stream_without_done_is_complete_after_its_reason() {
    let bytes = stream_of(&[chunk(&json!({"content": "Hi"})), finish("stop")]);
    let events = translated(&bytes, 5).await;
    assert_eq!(events.last().unwrap()["type"], "response.completed");
}

#[test]
fn translates_whole_answers() {
    let answer = || {
        let request = json!({"model": "model-a", "input": "hi", "temperature": 0});
        Answer::new(&object(&request), Vec::new())
    };
    let completion = json!({
        "model": "engine",
        "choices": [{"finish_reason": "tool_calls", "message": {
            "role": "assistant", "content": "", "reasoning": "Hm.",
            "tool_calls": [
                {"id": "c1", "type": "function", "function": {"name": "a", "arguments": "{}"}},
                {"type": "function", "function": {"name": "b", "arguments": {"x": 1}}},
            ],
        }}],
        "usage": {"prompt_tokens": 1, "completion_tokens": 2},
        "timings": {"prompt_n": 1},
    });
    let mut events = answer().whole(&completion).unwrap();
    let last = events.pop().unwrap();
    assert_eq!(last["timings"]["prompt_n"], 1);
    let response = &last["response"];
    assert_eq!(response["object"], "response");
    assert_eq!(response["status"], "completed");
    assert_eq!(response["temperature"], 0);
    let output = response["output"].as_array().unwrap();
    let kinds: Vec<_> = output
        .iter()
        .map(|item| item["type"].as_str().unwrap())
        .collect();
    assert_eq!(kinds, ["reasoning", "function_call", "function_call"]);
    assert_eq!(output[1]["call_id"], "c1");
    assert_eq!(output[2]["arguments"], "{\"x\":1}");
    assert!(output[2]["call_id"].as_str().unwrap().starts_with("call_"));
    // llama-lb can replay all of it.
    crate::proxy::responses::output_to_response_input_items(output).unwrap();

    assert!(answer().whole(&json!({"object": "list"})).is_none());
}

/// A custom tool with a grammar, and a function and a custom tool in a namespace.
fn special_tools() -> Value {
    json!([
        {
            "type": "custom", "name": "apply_patch", "description": "Edits files.",
            "format": {"type": "grammar", "syntax": "lark", "definition": "start: /.+/"},
        },
        {"type": "namespace", "name": "files", "description": "Files", "tools": [
            {"type": "function", "name": "read", "parameters": {"type": "object"}},
            {"type": "custom", "name": "note"},
        ]},
    ])
}

#[test]
fn turns_custom_and_namespaced_tools_into_functions() {
    let parameters = json!({
        "type": "object", "properties": {"input": {"type": "string"}}, "required": ["input"],
        "additionalProperties": false,
    });
    let chat = chat(&json!({
        "tools": special_tools(), "tool_choice": {"type": "custom", "name": "apply_patch"},
        "input": [
            {"role": "user", "content": "hi"},
            {"type": "custom_tool_call", "call_id": "1", "name": "apply_patch", "input": "a\n\"b\""},
            {"type": "function_call", "call_id": "2", "namespace": "files", "name": "read", "arguments": "{}"},
            {"type": "custom_tool_call_output", "call_id": "1", "output": "done"},
            {"type": "function_call_output", "call_id": "2", "output": "text"},
        ],
    }));
    assert_eq!(
        chat["tools"],
        json!([
            {"type": "function", "function": {
                "name": "apply_patch",
                "description": "Edits files.\n\nThe input must match this lark grammar:\nstart: /.+/",
                "parameters": parameters,
            }},
            {"type": "function", "function": {"name": "files__read", "parameters": {"type": "object"}}},
            {"type": "function", "function": {"name": "files__note", "description": "", "parameters": parameters}},
        ])
    );
    assert_eq!(chat["tool_choice"]["function"]["name"], "apply_patch");
    let calls = &chat["messages"][1]["tool_calls"];
    assert_eq!(
        calls[0]["function"],
        json!({"name": "apply_patch", "arguments": "{\"input\":\"a\\n\\\"b\\\"\"}"})
    );
    assert_eq!(calls[1]["function"]["name"], "files__read");
    assert_eq!(chat["messages"][2]["content"], "done");
    assert_eq!(chat["messages"][3]["name"], "files__read");
}

#[test]
fn refuses_tools_that_would_be_mixed_up() {
    let read = json!({"type": "function", "name": "files__read"});
    let mut tools = special_tools();
    tools.as_array_mut().unwrap().push(read);
    let nested = json!([{"type": "namespace", "name": "a", "tools": [{"type": "web_search"}]}]);
    let choice = json!({"type": "allowed_tools", "mode": "auto", "tools": [{"type": "function", "name": "read"}]});
    for (request, expected) in [
        (json!({"input": "hi", "tools": tools}), "tools[2].name"),
        (json!({"input": "hi", "tools": nested}), "tools[0].tools[0]"),
        (
            json!({"input": "hi", "tools": special_tools(), "tool_choice": choice}),
            "tool_choice.tools",
        ),
    ] {
        let message = refusal(&request);
        assert!(message.contains(expected), "{message}");
    }
}

#[tokio::test]
async fn recognises_the_tools_in_the_answer() {
    let call = |call: Value| chunk(&json!({"tool_calls": [call]}));
    let mut bytes = stream_of(&[
        call(
            json!({"index": 0, "id": "1", "function": {"name": "apply_patch", "arguments": "{\"input\":"}}),
        ),
        call(json!({"index": 0, "function": {"arguments": "\"a\\nb\"}"}})),
        call(
            json!({"index": 1, "id": "2", "function": {"name": "files__read", "arguments": "{}"}}),
        ),
        // Not what it was asked for, but clear enough.
        call(
            json!({"index": 2, "id": "3", "function": {"name": "files__note", "arguments": "plain"}}),
        ),
        call(json!({"index": 3, "id": "4", "function": {"name": "unknown", "arguments": "{}"}})),
        finish("tool_calls"),
    ]);
    bytes.extend_from_slice(b"data: [DONE]\n\n");
    let request = object(&json!({"model": "model-a", "input": "hi", "tools": special_tools()}));
    let events = translated_for(&request, &bytes, 9).await;
    let output = &events.last().unwrap()["response"]["output"];
    crate::proxy::responses::output_to_response_input_items(output.as_array().unwrap()).unwrap();
    assert_eq!(
        without_ids(output.clone()),
        json!([
            {"type": "custom_tool_call", "status": "completed", "call_id": "1", "name": "apply_patch", "input": "a\nb"},
            {"type": "function_call", "status": "completed", "call_id": "2", "name": "read", "arguments": "{}", "namespace": "files"},
            {"type": "custom_tool_call", "status": "completed", "call_id": "3", "name": "note", "input": "plain", "namespace": "files"},
            {"type": "function_call", "status": "completed", "call_id": "4", "name": "unknown", "arguments": "{}"},
        ])
    );
    let of_first = events.iter().filter(|event| event["output_index"] == 0);
    let of_first: Vec<_> = of_first.cloned().collect();
    assert_eq!(
        kinds(&of_first),
        [
            "output_item.added",
            "custom_tool_call_input.delta",
            "custom_tool_call_input.done",
            "output_item.done",
        ]
    );
    assert_eq!(of_first[1]["delta"], "a\nb");
    assert_eq!(of_first[2]["input"], "a\nb");
}

/// The chunks of a round in which the model searches, after some reasoning.
fn searching(queries: &[&str]) -> Vec<u8> {
    let calls = queries.iter().enumerate().map(|(i, query)| {
        let arguments = json!({"query": query}).to_string();
        json!({"index": i, "id": format!("c{i}"), "function": {"name": "web_search", "arguments": arguments}})
    });
    let calls: Vec<_> = calls.collect();
    rounded(&[
        chunk(&json!({"reasoning_content": "Hm."})),
        chunk(&json!({"tool_calls": calls})),
        finish("tool_calls"),
    ])
}

fn answering(text: &str) -> Vec<u8> {
    rounded(&[chunk(&json!({"content": text})), finish("stop")])
}

/// Adds the numbers and the end that every completion has.
fn rounded(chunks: &[Value]) -> Vec<u8> {
    let last = json!({
        "choices": [],
        "usage": {"prompt_tokens": 100, "completion_tokens": 10, "prompt_tokens_details": {"cached_tokens": 5}},
        "timings": {
            "prompt_n": 95, "prompt_ms": 50.0, "prompt_per_second": 1900.0,
            "predicted_n": 10, "predicted_ms": 100.0, "predicted_per_second": 100.0,
        },
    });
    let mut bytes = stream_of(&[chunks, &[last]].concat());
    bytes.extend_from_slice(b"data: [DONE]\n\n");
    bytes
}

fn streams(rounds: &[Vec<u8>]) -> Scripted {
    Scripted::new(rounds.iter().map(|bytes| stream_response(bytes, 11)))
}

fn search_request(more: &Value) -> Map<String, Value> {
    let mut request = object(
        &json!({"model": "model-a", "input": "hi", "stream": true, "tools": [{"type": "web_search"}]}),
    );
    request.extend(object(more));
    request
}

/// Runs a streamed response whose first round is the first of `rounds`.
async fn searched(request: &Map<String, Value>, rounds: &[Vec<u8>]) -> (Vec<Value>, Scripted) {
    let gateway = streams(&rounds[1..]);
    let first = stream_response(&rounds[0], 11);
    let events = events_of(request, first, gateway.clone()).await;
    (events, gateway)
}

fn statuses(output: &Value) -> Vec<(&str, &str)> {
    let items = output.as_array().unwrap().iter();
    items
        .map(|item| {
            (
                item["type"].as_str().unwrap(),
                item["status"].as_str().unwrap(),
            )
        })
        .collect()
}

#[test]
fn offers_the_web_search_as_a_function() {
    let chat = chat(&json!({
        "input": "hi",
        "tools": [{
            "type": "web_search_preview", "search_context_size": "low", "filters": null,
            "user_location": {"type": "approximate", "city": "Bratislava", "country": "SK", "region": null},
        }],
        "tool_choice": {"type": "web_search_preview"},
    }));
    let function = &chat["tools"][0]["function"];
    assert_eq!(function["name"], "web_search");
    assert_eq!(function["parameters"]["required"], json!(["query"]));
    let description = function["description"].as_str().unwrap();
    assert!(description.ends_with("The user is in Bratislava, SK."));
    assert_eq!(chat["tool_choice"]["function"]["name"], "web_search");
}

#[test]
fn refuses_searches_that_would_do_something_else() {
    let filtered = |filters: Value| json!({"input": "hi", "tools": [{"type": "web_search", "filters": filters}]});
    let function = json!({"type": "function", "name": "web_search"});
    for (request, expected) in [
        (
            filtered(json!({"blocked_domains": ["a.org"]})),
            "filters.blocked_domains",
        ),
        (
            filtered(json!({"allowed_domains": ["a.org secret"]})),
            "is no domain",
        ),
        (filtered(json!({"allowed_domains": [""]})), "is no domain"),
        (
            json!({"input": "hi", "tools": [{"type": "web_search"}, function]}),
            "two tools",
        ),
        (
            json!({"input": "hi", "tool_choice": {"type": "web_search"}}),
            "there is no tool",
        ),
    ] {
        let error = to_chat(request.as_object().unwrap(), &Hosted::ALL).unwrap_err();
        assert!(error.to_string().contains(expected), "{error}");
    }
}

#[test]
fn tells_the_model_what_earlier_searches_found() {
    let search = |id: &str, more: Value| {
        let mut item = json!({"type": "web_search_call", "id": id, "status": "completed", "action": {"type": "search", "query": id}});
        item.as_object_mut().unwrap().extend(object(&more));
        item
    };
    let messages = messages(&json!([
        {"role": "user", "content": "hi"},
        search("a", json!({"results": [page("x"), page("y")]})),
        search("b", json!({"results": []})),
        search("c", json!({})),
        search("d", json!({"status": "failed"})),
        search("e", json!({"status": "incomplete"})),
        {"type": "reasoning", "content": [{"type": "reasoning_text", "text": "Hm."}]},
        {"role": "assistant", "content": "Yes."},
        // Not from here: it has no id, and another action.
        {"type": "web_search_call", "status": "completed", "action": {"type": "open_page", "url": "https://z.example"}},
        {"type": "function_call", "call_id": "f", "name": "read", "arguments": "{}"},
        {"type": "function_call_output", "call_id": "f", "output": "text"},
    ]));
    let messages = messages.as_array().unwrap();
    let roles: Vec<_> = messages
        .iter()
        .map(|message| message["role"].as_str().unwrap())
        .collect();
    assert_eq!(
        roles,
        [
            "user",
            "assistant",
            "tool",
            "tool",
            "tool",
            "tool",
            "tool",
            "assistant",
            "tool",
            "tool"
        ]
    );
    assert_eq!(messages[1]["tool_calls"].as_array().unwrap().len(), 5);
    assert_eq!(
        messages[1]["tool_calls"][0]["function"],
        json!({"name": "web_search", "arguments": "{\"query\":\"a\"}"})
    );
    let contents: Vec<_> = messages[2..7]
        .iter()
        .map(|message| message["content"].as_str().unwrap())
        .collect();
    assert_eq!(
        contents,
        [
            "1. About x\nhttps://x.example/\nText\n\n2. About y\nhttps://y.example/\nText",
            "Nothing was found.",
            "The results are no longer available.",
            "The search failed.",
            "This search was not run. Answer with what is known.",
        ]
    );
    assert_eq!(messages[7]["reasoning_content"], "Hm.");
    assert_eq!(messages[7]["content"], "Yes.");
    let calls = messages[7]["tool_calls"].as_array().unwrap();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0]["id"], messages[8]["tool_call_id"]);
    assert_eq!(messages[9]["tool_call_id"], "f");
}

#[tokio::test]
async fn searches_until_the_model_answers() {
    let request = search_request(&json!({
        "tool_choice": "required", "include": ["web_search_call.action.sources"],
        "tools": [{"type": "web_search", "filters": {"allowed_domains": ["Example"]}}],
    }));
    let text = "Žltá: [here](https://a.example), not https://a.example/b.";
    let (events, gateway) = searched(
        &request,
        &[searching(&["a"]), searching(&["b"]), answering(text)],
    )
    .await;
    let of_search: Vec<_> = events
        .iter()
        .filter(|event| event["output_index"] == 1)
        .cloned()
        .collect();
    assert_eq!(
        kinds(&of_search),
        [
            "output_item.added",
            "web_search_call.in_progress",
            "web_search_call.searching",
            "web_search_call.completed",
            "output_item.done",
        ]
    );
    let created = events.iter().filter(|e| e["type"] == "response.created");
    assert_eq!(created.count(), 1);

    let last = events.last().unwrap();
    assert_eq!(last["type"], "response.completed");
    let response = &last["response"];
    let output = &response["output"];
    assert_eq!(
        statuses(output),
        [
            ("reasoning", "completed"),
            ("web_search_call", "completed"),
            ("reasoning", "completed"),
            ("web_search_call", "completed"),
            ("message", "completed"),
        ]
    );
    assert_eq!(output[1]["results"], json!([page("a")]));
    assert_eq!(
        output[1]["action"],
        json!({"type": "search", "query": "a", "sources": [{"type": "url", "url": "https://a.example/"}]})
    );
    let citation = json!({
        "type": "url_citation", "start_index": 6, "end_index": 31,
        "url": "https://a.example/", "title": "About a",
    });
    assert_eq!(output[4]["content"][0]["annotations"], json!([citation]));
    let added = events
        .iter()
        .find(|e| e["type"] == "response.output_text.annotation.added");
    assert_eq!(added.unwrap()["annotation"], citation);
    crate::proxy::responses::output_to_response_input_items(output.as_array().unwrap()).unwrap();

    assert_eq!(response["usage"]["input_tokens"], 300);
    assert_eq!(response["usage"]["output_tokens"], 30);
    assert_eq!(
        response["usage"]["input_tokens_details"]["cached_tokens"],
        15
    );
    assert_eq!(last["timings"]["predicted_n"], 30);
    assert_eq!(last["timings"]["predicted_per_second"], 100.0);

    let domains = vec!["example".to_owned()];
    assert_eq!(
        *gateway.searched.lock().unwrap(),
        [("a".to_owned(), domains.clone()), ("b".to_owned(), domains)]
    );
    let asked = gateway.asked();
    assert_eq!(asked.len(), 2);
    // It was forced to search once, but not for ever.
    assert_eq!(asked[0]["tool_choice"], "auto");
    assert_eq!(asked[0]["messages"][0]["content"], "hi");
    assert_eq!(asked[0]["messages"][1]["reasoning_content"], "Hm.");
    assert_eq!(
        asked[0]["messages"][2]["tool_call_id"],
        asked[0]["messages"][1]["tool_calls"][0]["id"]
    );
    assert_eq!(asked[1]["messages"].as_array().unwrap().len(), 5);
}

#[tokio::test]
async fn stops_searching_at_the_limit() {
    let request = search_request(&json!({"max_tool_calls": 1}));
    let rounds = [searching(&["a", "b"]), searching(&["c"])];
    let (events, gateway) = searched(&request, &rounds).await;
    assert_eq!(gateway.queries(), ["a"]);
    // The model is told, but does not listen.
    let asked = gateway.asked();
    assert_eq!(asked.len(), 1);
    assert_eq!(asked[0]["tool_choice"], "none");
    let last = events.last().unwrap();
    assert_eq!(last["type"], "response.completed");
    assert_eq!(
        statuses(&last["response"]["output"]),
        [
            ("reasoning", "completed"),
            ("web_search_call", "completed"),
            ("web_search_call", "incomplete"),
            ("reasoning", "completed"),
            ("web_search_call", "incomplete"),
        ]
    );
}

#[tokio::test]
async fn the_limit_of_the_gateway_applies_too() {
    let request = search_request(&json!({"max_tool_calls": 100}));
    let rounds = [searching(&["a", "b", "c", "d"]), answering("Yes.")];
    let (_, gateway) = searched(&request, &rounds).await;
    assert_eq!(gateway.queries(), ["a", "b", "c"]);
}

#[tokio::test]
async fn a_failed_search_is_told_to_the_model() {
    let rounds = [searching(&["broken"]), answering("No idea.")];
    let (events, gateway) = searched(&search_request(&json!({})), &rounds).await;
    assert_eq!(
        gateway.asked()[0]["messages"][2]["content"],
        "The search failed."
    );
    let last = events.last().unwrap();
    assert_eq!(last["type"], "response.completed");
    assert_eq!(last["response"]["output"][1]["status"], "failed");
}

#[tokio::test]
async fn calls_of_the_client_end_the_response_after_the_search() {
    let request = search_request(
        &json!({"tools": [{"type": "web_search"}, {"type": "function", "name": "read"}]}),
    );
    let call = |i: u64, name: &str, arguments: &str| json!({"index": i, "id": format!("c{i}"), "function": {"name": name, "arguments": arguments}});
    let round = rounded(&[
        chunk(
            &json!({"tool_calls": [call(0, "read", "{}"), call(1, "web_search", "{\"query\":\"a\"}")]}),
        ),
        finish("tool_calls"),
    ]);
    let (events, gateway) = searched(&request, &[round]).await;
    assert_eq!(gateway.queries(), ["a"]);
    assert_eq!(gateway.asked(), Vec::<Value>::new());
    let last = events.last().unwrap();
    assert_eq!(last["type"], "response.completed");
    let output = last["response"]["output"].as_array().unwrap();
    assert_eq!(output[0]["call_id"], "c0");
    assert_eq!(output[1]["results"], json!([page("a")]));
    assert_eq!(last["response"]["usage"]["input_tokens"], 100);

    // The model gets both results in the next request.
    let mut input = output.clone();
    input.push(json!({"type": "function_call_output", "call_id": "c0", "output": "text"}));
    let messages = messages(&input.into());
    assert_eq!(messages[0]["tool_calls"].as_array().unwrap().len(), 2);
    assert_eq!(messages[1]["tool_call_id"], output[1]["id"]);
    assert_eq!(messages[2]["content"], "text");
}

#[tokio::test]
async fn searches_of_a_turn_that_was_cut_off_are_not_run() {
    let call = |i: u64, arguments: &str| json!({"index": i, "function": {"name": "web_search", "arguments": arguments}});
    let calls = [call(0, "{\"query\":\"a\"}"), call(1, "{\"que")];
    let round = rounded(&[chunk(&json!({"tool_calls": calls})), finish("length")]);
    let (events, gateway) = searched(&search_request(&json!({})), &[round]).await;
    assert_eq!(gateway.queries(), Vec::<String>::new());
    let last = events.last().unwrap();
    assert_eq!(last["type"], "response.incomplete");
    let output = &last["response"]["output"];
    for (i, query) in ["a", ""].into_iter().enumerate() {
        assert_eq!(output[i]["status"], "incomplete");
        assert_eq!(output[i]["action"]["query"], query);
    }
}

#[tokio::test]
async fn a_backend_that_fails_after_the_search_ends_the_stream() {
    let first = || stream_response(&searching(&["a"]), 11);
    let refusal = json!({"error": {"message": "the context is too small"}});
    for (gateway, expected) in [
        (Scripted::default(), "the backend failed after a tool call"),
        (
            Scripted::new([whole_response(400, &refusal)]),
            "the context is too small",
        ),
        (
            Scripted::new([whole_response(500, &json!("?"))]),
            "the backend answered 500 Internal Server Error after a tool call",
        ),
    ] {
        let events = events_of(&search_request(&json!({})), first(), gateway).await;
        let last = events.last().unwrap();
        assert_eq!(last["type"], "response.failed");
        assert_eq!(last["response"]["error"]["message"], expected);
        assert_eq!(last["response"]["output"][1]["status"], "completed");
    }
}

#[tokio::test]
async fn searches_for_whole_answers() {
    let completion = |message: Value| {
        json!({
            "choices": [{"finish_reason": "stop", "message": message}],
            "usage": {"prompt_tokens": 100, "completion_tokens": 10},
        })
    };
    let call = json!({"id": "c", "function": {"name": "web_search", "arguments": "a"}});
    let first = || {
        whole_response(
            200,
            &completion(json!({"content": null, "tool_calls": [call]})),
        )
    };
    let request = search_request(&json!({"stream": false}));

    let second = whole_response(200, &completion(json!({"content": "Yes."})));
    let gateway = Scripted::new([second]);
    let response = from_chat(first(), &request, Vec::new(), gateway.clone())
        .await
        .unwrap();
    let response: Value = response.json().await.unwrap();
    assert_eq!(gateway.queries(), ["a"]);
    assert_eq!(
        statuses(&response["output"]),
        [("web_search_call", "completed"), ("message", "completed")]
    );
    assert_eq!(response["usage"]["total_tokens"], 220);

    // Nothing has reached the client, so it can get the error, and another backend can be tried.
    let refusal = Scripted::new([whole_response(400, &json!({"error": {}}))]);
    let response = from_chat(first(), &request, Vec::new(), refusal)
        .await
        .unwrap();
    assert_eq!(response.status(), 400);
    let error = from_chat(first(), &request, Vec::new(), Scripted::default()).await;
    assert!(matches!(error, Err(SendError::TimedOut)));
}

/// The chunks of a round in which the model calls hosted tools.
fn calling(calls: &[(&str, Value)]) -> Vec<u8> {
    let calls = calls.iter().enumerate().map(|(i, (name, arguments))| {
        let function = json!({"name": name, "arguments": arguments.to_string()});
        json!({"index": i, "id": format!("c{i}"), "function": function})
    });
    let calls: Vec<_> = calls.collect();
    rounded(&[chunk(&json!({"tool_calls": calls})), finish("tool_calls")])
}

fn drawing(prompts: &[&str]) -> Vec<u8> {
    let calls = prompts.iter();
    let calls = calls.map(|prompt| ("image_generation", json!({"prompt": prompt})));
    calling(&calls.collect::<Vec<_>>())
}

fn image_request(tool: &Value, more: &Value) -> Map<String, Value> {
    let mut tool = object(tool);
    tool.insert("type".to_owned(), "image_generation".into());
    let mut request = search_request(&json!({"tools": [tool]}));
    request.extend(object(more));
    request
}

/// The outputs of the response that the events end with.
fn output(events: &[Value]) -> &Value {
    let last = events.last().unwrap();
    assert_eq!(last["type"], "response.completed", "{last}");
    let output = &last["response"]["output"];
    crate::proxy::responses::output_to_response_input_items(output.as_array().unwrap()).unwrap();
    output
}

fn data_url(content: &str) -> String {
    format!("data:image/png;base64,{}", STANDARD.encode(content))
}

#[test]
fn offers_the_image_generation_as_a_function() {
    for (action, has_images, required) in [
        (json!(null), true, json!(["prompt"])),
        (json!("auto"), true, json!(["prompt"])),
        (json!("generate"), false, json!(["prompt"])),
        (json!("edit"), true, json!(["prompt", "images"])),
    ] {
        let choice = json!({"tool_choice": {"type": "image_generation"}});
        let request = image_request(&json!({"action": action, "partial_images": 2}), &choice);
        let chat = chat(&request.into());
        let function = &chat["tools"][0]["function"];
        assert_eq!(function["name"], "image_generation");
        let parameters = &function["parameters"];
        assert_eq!(parameters["required"], required);
        assert_eq!(parameters["properties"]["images"].is_object(), has_images);
        assert_eq!(chat["tool_choice"]["function"]["name"], "image_generation");
    }
}

#[test]
fn refuses_image_options_that_would_get_lost() {
    for (tool, expected) in [
        (json!({"model": 1}), "tools[0].model"),
        (json!({"action": "erase"}), "tools[0].action"),
        (json!({"output_format": "gif"}), "tools[0].output_format"),
        (json!({"n": 2}), "tools[0].n"),
        (
            json!({"input_image_mask": {"file_id": "file_1"}}),
            "tools[0].input_image_mask",
        ),
        (
            json!({"input_image_mask": {"image_url": "https://a.example/mask.png"}}),
            "tools[0].input_image_mask",
        ),
    ] {
        let request = image_request(&tool, &json!({}));
        let error = to_chat(&request, &Hosted::ALL).unwrap_err().to_string();
        assert!(error.contains(expected), "{error}");
    }
    let request = image_request(&json!({}), &json!({}));
    assert!(refusal(&request.into()).contains("no image model"));
    let function = json!({"type": "function", "name": "image_generation"});
    let request = json!({"input": "hi", "tools": [{"type": "image_generation"}, function]});
    let error = to_chat(request.as_object().unwrap(), &Hosted::ALL).unwrap_err();
    assert!(error.to_string().contains("two tools"), "{error}");
}

#[tokio::test(start_paused = true)]
async fn makes_a_picture_and_goes_on() {
    let tool = json!({
        "model": "painter", "size": "64x32", "quality": "auto", "output_format": "png",
        "partial_images": 1, "seed": 7, "background": null,
        "input_image_mask": {"image_url": data_url("mask")},
    });
    let request = image_request(&tool, &json!({"tool_choice": "required"}));
    let rounds = [drawing(&["a cat"]), answering("Here it is.")];
    let (events, gateway) = searched(&request, &rounds).await;
    let of_picture: Vec<_> = events
        .iter()
        .filter(|event| event["output_index"] == 0)
        .cloned()
        .collect();
    assert_eq!(
        kinds(&of_picture),
        [
            "output_item.added",
            "image_generation_call.in_progress",
            "image_generation_call.generating",
            "image_generation_call.completed",
            "output_item.done",
        ]
    );
    let data = STANDARD.encode("a cat");
    let output = output(&events);
    assert_eq!(
        without_ids(output.clone())[0],
        json!({
            "type": "image_generation_call", "status": "completed", "action": "generate",
            "revised_prompt": "a cat", "size": "64x32", "output_format": "webp", "result": data,
        })
    );
    assert_eq!(output[1]["type"], "message");
    // There is no picture to which the mask could belong.
    let order = Order {
        model: Some("painter".to_owned()),
        prompt: "a cat".to_owned(),
        fields: object(&json!({"size": "64x32", "output_format": "png", "seed": 7})),
        pictures: Vec::new(),
        mask: None,
    };
    assert_eq!(*gateway.ordered.lock().unwrap(), [order]);
    let asked = gateway.asked().remove(0);
    assert_eq!(asked["tool_choice"], "auto");
    let told = asked["messages"][2]["content"].as_str().unwrap();
    assert!(told.contains("Its name is image_1."), "{told}");
    assert!(!asked.to_string().contains(&data));
}

#[test]
fn a_transparent_picture_is_no_jpeg() {
    let format = |tool: Value| {
        let options = images::Options::read(&tool, "tool").unwrap();
        let wish = images::Wish::read("{\"prompt\":\"a cat\"}");
        options.order(&Map::new(), &wish).unwrap().fields["output_format"].take()
    };
    assert_eq!(format(json!({})), "jpeg");
    assert_eq!(format(json!({"output_format": "auto"})), "jpeg");
    assert_eq!(format(json!({"background": "transparent"})), "png");
}

#[tokio::test(start_paused = true)]
async fn edits_the_pictures_of_the_conversation() {
    let made = |status: &str, result: Value| {
        json!({
            "type": "image_generation_call", "id": "ig", "status": status, "result": result,
            "revised_prompt": "a cat",
        })
    };
    let picture = |url: &str| json!({"type": "input_image", "image_url": url});
    let input = json!([
        {"role": "user", "content": [picture(&data_url("one")), picture("https://a.example/2.png")]},
        made("completed", STANDARD.encode("three").into()),
        made("failed", Value::Null),
        {"type": "function_call", "call_id": "f", "name": "read", "arguments": "{}"},
        {"type": "function_call_output", "call_id": "f", "output": [picture(&data_url("four"))]},
        {"role": "user", "content": "Edit them."},
    ]);
    let edit = |images: Value| {
        (
            "image_generation",
            json!({"prompt": "blue", "images": images}),
        )
    };
    let rounds = [
        calling(&[
            edit(json!(["image_1", "image_3", 4])),
            edit(json!("image_2")),
            edit(json!(["image_6"])),
        ]),
        // The picture of the first round.
        calling(&[edit(json!("image_5"))]),
        answering("Done."),
    ];
    let tool = json!({"input_image_mask": {"image_url": data_url("mask")}});
    let request = image_request(&tool, &json!({"input": input}));
    let (events, gateway) = searched(&request, &rounds).await;
    let ordered = gateway.ordered.lock().unwrap().clone();
    let pictures: Vec<_> = ordered.iter().map(|order| order.pictures.clone()).collect();
    assert_eq!(pictures, [vec!["one", "three", "four"], vec!["blue"]]);
    assert_eq!(ordered[0].mask.as_deref(), Some(&b"mask"[..]));

    let output = output(&events);
    assert_eq!(output[0]["action"], "edit");
    let error = |i: usize| output[i]["error"]["message"].as_str().unwrap();
    assert_eq!(output[1]["status"], "failed");
    assert!(error(1).contains("only known by its address"));
    assert!(error(2).contains("only image_1 to image_4"));

    let asked = gateway.asked();
    let told = |chat: &Value| -> Vec<String> {
        let messages = chat["messages"].as_array().unwrap().iter();
        let told = messages.filter(|message| message["role"] == "tool");
        told.map(|message| message["content"].as_str().unwrap_or_default().to_owned())
            .collect()
    };
    let told = told(&asked[1]);
    assert!(told[0].contains("image_3"), "{told:?}");
    assert_eq!(told[1], "The picture was not made: the image model failed");
    assert!(told[3].contains("image_5"), "{told:?}");
    assert!(told[4].contains("only known by its address"), "{told:?}");
    assert!(told[6].contains("image_6"), "{told:?}");
}

#[tokio::test(start_paused = true)]
async fn an_edit_needs_a_picture() {
    let edit = json!({"action": "edit"});
    let (events, _) = searched(
        &image_request(&edit, &json!({})),
        &[drawing(&["a cat"]), answering("Sorry.")],
    )
    .await;
    let error = &output(&events)[0]["error"];
    assert_eq!(error["message"], "`images` must name the pictures to edit");
}

#[tokio::test(start_paused = true)]
async fn a_response_has_a_limited_number_of_pictures() {
    for (more, expected) in [
        (json!({}), 4),
        (json!({"max_tool_calls": 2}), 2),
        (json!({"max_tool_calls": 9}), 4),
    ] {
        let rounds = [drawing(&["a", "b", "c", "d", "e"]), drawing(&["f"])];
        let request = image_request(&json!({}), &more);
        let (events, gateway) = searched(&request, &rounds).await;
        assert_eq!(gateway.ordered.lock().unwrap().len(), expected);
        assert_eq!(gateway.asked().len(), 1);
        assert_eq!(gateway.asked()[0]["tool_choice"], "none");
        let output = output(&events).as_array().unwrap();
        assert_eq!(output.len(), 6);
        for (i, item) in output.iter().enumerate() {
            let status = if i < expected { "completed" } else { "failed" };
            assert_eq!(item["status"], status);
        }
        let why = output[5]["error"]["message"].as_str().unwrap();
        assert!(why.contains("limit"), "{why}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_failed_picture_is_told_to_the_model() {
    for (prompt, expected) in [
        ("broken", "the paint is dry"),
        ("huge", "too large"),
        ("", "`prompt` is missing"),
    ] {
        let rounds = [drawing(&[prompt]), answering("Sorry.")];
        let (events, gateway) = searched(&image_request(&json!({}), &json!({})), &rounds).await;
        let told = gateway.asked()[0]["messages"][2]["content"].clone();
        let told = told.as_str().unwrap();
        assert!(told.starts_with("The picture was not made: "), "{told}");
        assert!(told.contains(expected), "{told}");
        assert!(!kinds(&events).contains(&"image_generation_call.completed"));
        let item = &output(&events)[0];
        assert_eq!(
            (&item["status"], &item["result"]),
            (&json!("failed"), &json!(null))
        );
    }
}

#[tokio::test(start_paused = true)]
async fn pictures_go_together_with_other_tools() {
    let tools = json!([
        {"type": "image_generation"}, {"type": "web_search"}, {"type": "function", "name": "read"},
    ]);
    let request = search_request(&json!({"tools": tools, "max_tool_calls": 2}));
    let rounds = [calling(&[
        ("image_generation", json!({"prompt": "a cat"})),
        ("web_search", json!({"query": "a"})),
        ("web_search", json!({"query": "b"})),
        ("read", json!({})),
    ])];
    let (events, gateway) = searched(&request, &rounds).await;
    assert_eq!(gateway.asked().len(), 0);
    // Both tools count.
    assert_eq!(gateway.queries(), ["a"]);
    let calls: Vec<_> = statuses(output(&events))
        .into_iter()
        .map(|(_, s)| s)
        .collect();
    assert_eq!(calls, ["completed", "completed", "incomplete", "completed"]);
    // The search does not wait for the picture.
    let kinds = kinds(&events);
    let place = |kind| kinds.iter().position(|k| *k == kind).unwrap();
    assert!(place("web_search_call.completed") < place("image_generation_call.completed"));
}

#[tokio::test(start_paused = true)]
async fn unfinished_pictures_have_failed() {
    let call = json!({"index": 0, "function": {"name": "image_generation", "arguments": "{\"pro"}});
    let begun = chunk(&json!({"tool_calls": [call]}));
    let request = image_request(&json!({}), &json!({}));
    for (chunks, kind) in [
        (vec![begun.clone(), finish("length")], "response.incomplete"),
        (vec![begun], "response.failed"),
    ] {
        let (events, gateway) = searched(&request, &[stream_of(&chunks)]).await;
        assert_eq!(gateway.ordered.lock().unwrap().len(), 0);
        let last = events.last().unwrap();
        assert_eq!(last["type"], kind);
        let item = &last["response"]["output"][0];
        assert_eq!(
            (&item["status"], &item["result"]),
            (&json!("failed"), &json!(null))
        );
        assert!(item["error"]["message"].is_string());
    }
}

#[tokio::test(start_paused = true)]
async fn a_client_hears_something_while_it_waits() {
    let request = image_request(&json!({}), &json!({}));
    let first = stream_response(&drawing(&["a cat"]), 1000);
    let rounds = Rounds::new(&request, Vec::new(), streams(&[answering("Here.")]));
    let out: Vec<_> = events(first, rounds).collect().await;
    let comments = out.iter().filter(|bytes| {
        let bytes = bytes.as_ref().unwrap();
        bytes.as_ref() == b": keep-alive\n\n"
    });
    // The picture takes 40 seconds.
    assert_eq!(comments.count(), 2);
}

#[tokio::test(start_paused = true)]
async fn makes_pictures_for_whole_answers() {
    let completion = |message: Value| {
        whole_response(
            200,
            &json!({"choices": [{"finish_reason": "stop", "message": message}]}),
        )
    };
    let call = json!({"id": "c", "function": {"name": "image_generation", "arguments": {"prompt": "a cat"}}});
    let first = completion(json!({"content": null, "tool_calls": [call]}));
    let gateway = Scripted::new([completion(json!({"content": "Here."}))]);
    let request = image_request(&json!({}), &json!({"stream": false}));
    let response = from_chat(first, &request, Vec::new(), gateway)
        .await
        .unwrap();
    let response: Value = response.json().await.unwrap();
    assert_eq!(response["output"][0]["result"], STANDARD.encode("a cat"));
    assert_eq!(response["output"][1]["type"], "message");
}
