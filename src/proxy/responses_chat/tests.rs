use std::convert::Infallible;

use super::*;
use serde_json::json;

fn object(value: &Value) -> Map<String, Value> {
    value.as_object().unwrap().clone()
}

fn chat(request: &Value) -> Value {
    to_chat(request.as_object().unwrap()).unwrap().into()
}

fn refusal(request: &Value) -> String {
    to_chat(request.as_object().unwrap())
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
    let pieces: Vec<_> = bytes
        .chunks(size)
        .map(|piece| Ok::<_, Infallible>(Bytes::copy_from_slice(piece)))
        .collect();
    let answer = Answer::new(request);
    let out: Vec<_> = events(stream::iter(pieces), answer).collect().await;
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
        Answer::new(&object(
            &json!({"model": "model-a", "input": "hi", "temperature": 0}),
        ))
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
    let response = answer().whole(&completion).unwrap();
    assert_eq!(response["object"], "response");
    assert_eq!(response["status"], "completed");
    assert_eq!(response["temperature"], 0);
    assert_eq!(response["timings"]["prompt_n"], 1);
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
