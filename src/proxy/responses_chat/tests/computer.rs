//! Tests of the computer use tool.

use super::*;
use crate::testing::screenshot;

fn shown(id: &str, width: u32, height: u32) -> Value {
    let output = json!({
        "type": "computer_screenshot", "image_url": screenshot(width, height), "detail": "original",
    });
    json!({"type": "computer_call_output", "call_id": id, "output": output})
}

fn used(id: &str, actions: &Value) -> Value {
    json!({
        "id": "cu_1", "type": "computer_call", "call_id": id, "status": "completed",
        "actions": actions, "pending_safety_checks": [],
    })
}

fn preview() -> Value {
    json!({
        "type": "computer_use_preview", "environment": "browser",
        "display_width": 2000, "display_height": 500,
    })
}

/// A request with the tool after a screenshot of 1440 x 900.
fn request(more: &Value) -> Map<String, Value> {
    let mut request = object(&json!({
        "model": "model-a", "stream": true, "tools": [{"type": "computer"}],
        "input": [
            {"role": "user", "content": "Pay."},
            used("c1", &json!([{"type": "screenshot"}])),
            shown("c1", 1440, 900),
        ],
    }));
    request.extend(object(more));
    request
}

fn turn(calls: &[&str], reason: &str) -> Vec<u8> {
    let calls = calls.iter().enumerate().map(|(i, arguments)| {
        json!({"index": i, "id": format!("n{i}"), "function": {"name": "computer", "arguments": arguments}})
    });
    let calls: Vec<_> = calls.collect();
    rounded(&[chunk(&json!({"tool_calls": calls})), finish(reason)])
}

/// The output for the calls of one turn, without ids.
async fn output(request: &Map<String, Value>, calls: &[&str]) -> Value {
    let mut events = translated_for(request, &turn(calls, "tool_calls"), 11).await;
    let mut last = events.pop().unwrap();
    assert_eq!(last["type"], "response.completed");
    without_ids(last["response"]["output"].take())
}

async fn action(request: &Map<String, Value>, arguments: &str) -> Value {
    let mut output = output(request, &[arguments]).await;
    assert_eq!(output[0]["actions"].as_array().unwrap().len(), 1);
    output[0]["actions"][0].take()
}

#[tokio::test]
async fn translates_actions_in_both_directions() {
    for (arguments, expected) in [
        (
            json!({"action": "click", "x": 750, "y": 744, "button": "left"}),
            json!({"type": "click", "x": 1080, "y": 670, "button": "left"}),
        ),
        (
            json!({"action": "click", "x": 0, "y": 500, "button": "right", "keys": ["CTRL"]}),
            json!({"type": "click", "x": 0, "y": 450, "button": "right", "keys": ["CTRL"]}),
        ),
        (
            json!({"action": "double_click", "x": 100, "y": 100}),
            json!({"type": "double_click", "x": 144, "y": 90}),
        ),
        (
            json!({"action": "move", "x": 100, "y": 100}),
            json!({"type": "move", "x": 144, "y": 90}),
        ),
        (
            json!({"action": "scroll", "x": 500, "y": 500, "scroll_x": 0, "scroll_y": -300}),
            json!({"type": "scroll", "x": 720, "y": 450, "scroll_x": 0, "scroll_y": -300}),
        ),
        (
            json!({"action": "drag", "x": 100, "y": 100, "to_x": 200, "to_y": 300}),
            json!({"type": "drag", "path": [{"x": 144, "y": 90}, {"x": 288, "y": 270}]}),
        ),
        (
            json!({"action": "type", "text": "a+b\n"}),
            json!({"type": "type", "text": "a+b\n"}),
        ),
        (
            json!({"action": "keypress", "keys": ["CTRL", "A"]}),
            json!({"type": "keypress", "keys": ["CTRL", "A"]}),
        ),
        (json!({"action": "wait"}), json!({"type": "wait"})),
        (
            json!({"action": "screenshot"}),
            json!({"type": "screenshot"}),
        ),
    ] {
        let mut request = request(&json!({}));
        let action = action(&request, &arguments.to_string()).await;
        assert_eq!(action, expected);

        let call = used("c2", &json!([action]));
        super::super::mcp::append(&mut request, [call, shown("c2", 10, 10)]);
        let chat = chat(&request.into());
        let function = &chat["messages"][3]["tool_calls"][0]["function"];
        assert_eq!(function["name"], "computer");
        let told: Value = serde_json::from_str(function["arguments"].as_str().unwrap()).unwrap();
        assert_eq!(told, arguments);
    }
}

#[tokio::test]
async fn understands_what_models_make_of_the_arguments() {
    let request = request(&json!({}));
    let click = json!({"type": "click", "x": 1080, "y": 670, "button": "left"});
    for arguments in [
        r#"{"action":"click","x":[750,744]}"#,
        r#"{"action":"click","x":[750],"y":[744]}"#,
        r#"{"action":"click","x":"750","y":" 744 "}"#,
        r#"{"action":"click","x":750.0,"y":744.0,"button":null}"#,
    ] {
        assert_eq!(action(&request, arguments).await, click, "{arguments}");
    }
    // The last pixel is not behind the edge.
    let corner = action(&request, r#"{"action":"move","x":1000,"y":1000}"#).await;
    assert_eq!(corner, json!({"type": "move", "x": 1439, "y": 899}));
    for (keys, expected) in [
        (r#""ctrl+a""#, json!(["ctrl", "a"])),
        (r#"["ctrl + shift", "t"]"#, json!(["ctrl", "shift", "t"])),
        (r#"["CTRL", "+"]"#, json!(["CTRL", "+"])),
        (r#"[" "]"#, json!([" "])),
    ] {
        let arguments = format!(r#"{{"action":"keypress","keys":{keys}}}"#);
        assert_eq!(action(&request, &arguments).await["keys"], expected);
    }
}

#[tokio::test]
async fn looks_at_the_screen_instead_of_doing_nonsense() {
    let request = request(&json!({}));
    let look = json!({"type": "screenshot"});
    for arguments in [
        "",
        "{\"action\":",
        "[]",
        "{}",
        r#"{"action":"explode"}"#,
        r#"{"action":"click"}"#,
        r#"{"action":"click","x":750}"#,
        r#"{"action":"click","x":1080,"y":670}"#,
        r#"{"action":"click","x":-1,"y":5}"#,
        r#"{"action":"click","x":5,"y":5,"button":"middle of the screen"}"#,
        r#"{"action":"drag","x":5,"y":5}"#,
        r#"{"action":"scroll","x":5,"y":5}"#,
        r#"{"action":"type"}"#,
        r#"{"action":"keypress","keys":[]}"#,
    ] {
        assert_eq!(action(&request, arguments).await, look, "{arguments}");
    }
    // What follows could go to the wrong place.
    let click = r#"{"action":"click","x":5}"#;
    let write = r#"{"action":"type","text":"secret"}"#;
    let output = output(&request, &[write, click, write]).await;
    assert_eq!(
        output[0]["actions"],
        json!([{"type": "type", "text": "secret"}, look])
    );
}

#[tokio::test]
async fn takes_the_size_from_what_the_model_has_seen() {
    let click = r#"{"action":"click","x":500,"y":500}"#;
    let picture = json!({"type": "input_image", "image_url": screenshot(400, 200)});
    let user = json!({"role": "user", "content": [{"type": "input_text", "text": "Go."}, picture]});
    let look = json!([{"type": "screenshot"}]);
    for (input, expected) in [
        (json!("Go."), None),
        (json!([user]), Some((200, 100))),
        // Another picture of the user is not the screen.
        (
            json!([used("a", &look), shown("a", 1000, 800), user]),
            Some((500, 400)),
        ),
        (
            json!([
                used("a", &look),
                shown("a", 1000, 800),
                used("b", &look),
                shown("b", 60, 20)
            ]),
            Some((30, 10)),
        ),
    ] {
        let action = action(&request(&json!({"input": input})), click).await;
        match expected {
            Some((x, y)) => assert_eq!((&action["x"], &action["y"]), (&json!(x), &json!(y))),
            None => assert_eq!(action["type"], "screenshot"),
        }
    }
    // The history is told with the sizes of its time.
    let input = json!([
        used("a", &look),
        shown("a", 1000, 800),
        used(
            "b",
            &json!([{"type": "click", "x": 500, "y": 400, "button": "left"}])
        ),
        shown("b", 60, 20),
        used("c", &json!([{"type": "move", "x": 30, "y": 10}])),
        shown("c", 60, 20),
    ]);
    let chat = chat(&request(&json!({"input": input})).into());
    for i in [2, 4] {
        let arguments = &chat["messages"][i]["tool_calls"][0]["function"]["arguments"];
        assert!(
            arguments.as_str().unwrap().contains(r#""x":500,"y":500"#),
            "{arguments}"
        );
    }
}

#[tokio::test]
async fn joins_the_actions_of_a_turn() {
    let click = r#"{"action":"click","x":100,"y":100}"#;
    let calls = [
        click,
        r#"{"action":"type","text":"Hi"}"#,
        r#"{"action":"wait"}"#,
    ];
    let mut request = request(&json!({}));
    let bytes = turn(&calls, "tool_calls");
    let mut events = translated_for(&request, &bytes, 7).await;
    assert_eq!(
        kinds(&events),
        [
            "created",
            "in_progress",
            "output_item.added",
            "output_item.done",
            "completed"
        ]
    );
    let item = events.pop().unwrap()["response"]["output"][0].take();
    assert_eq!(events[3]["item"], item);
    assert_eq!(
        without_ids(json!([item])),
        json!([{
            "type": "computer_call", "status": "completed", "call_id": "n2",
            "actions": [
                {"type": "click", "x": 144, "y": 90, "button": "left"},
                {"type": "type", "text": "Hi"},
                {"type": "wait"},
            ],
            "pending_safety_checks": [],
        }])
    );

    super::super::mcp::append(&mut request, [item, shown("n2", 1440, 900)]);
    let chat = chat(&request.into());
    let messages = chat["messages"].as_array().unwrap();
    let calls = messages[3]["tool_calls"].as_array().unwrap();
    let ids: Vec<_> = calls.iter().map(|call| call["id"].clone()).collect();
    assert_eq!(ids, ["n2_0", "n2_1", "n2"]);
    for (message, id) in messages[4..].iter().zip(&ids) {
        assert_eq!(
            (&message["role"], &message["tool_call_id"]),
            (&json!("tool"), id)
        );
    }
    assert_eq!(messages[4]["content"], "Done.");
    assert_eq!(
        messages[6]["content"],
        json!([{
            "type": "image_url",
            "image_url": {"url": screenshot(1440, 900), "detail": "high"},
        }])
    );
    assert_eq!(messages.len(), 7);
}

#[tokio::test]
async fn gives_clients_of_the_preview_one_action_per_item() {
    let input = json!([
        {"role": "user", "content": "Go."},
        {
            "id": "cu_1", "type": "computer_call", "call_id": "c1", "status": "completed",
            "action": {"type": "screenshot"}, "pending_safety_checks": [],
        },
        // The size is known, so an address will do.
        {
            "type": "computer_call_output", "call_id": "c1",
            "output": {"type": "computer_screenshot", "image_url": "https://pictures.example/1.png"},
        },
    ]);
    let mut request = request(&json!({"tools": [preview()], "input": input}));
    let calls = [
        r#"{"action":"click","x":500,"y":500}"#,
        r#"{"action":"wait"}"#,
    ];
    let mut events = translated_for(&request, &turn(&calls, "tool_calls"), 11).await;
    let items = events.pop().unwrap()["response"]["output"].take();
    let items = items.as_array().unwrap().clone();
    assert_eq!(items.len(), 2);
    assert_eq!(
        items[0]["action"],
        json!({"type": "click", "x": 1000, "y": 250, "button": "left"})
    );
    assert_eq!(
        (&items[1]["call_id"], &items[1]["action"]),
        (&json!("n1"), &json!({"type": "wait"}))
    );
    assert!(items[0].get("actions").is_none());

    // Some clients only do the first.
    super::super::mcp::append(&mut request, items);
    super::super::mcp::append(&mut request, [shown("n0", 2000, 500)]);
    let chat = chat(&request.into());
    let results = chat["messages"].as_array().unwrap()[4..].iter();
    let results: Vec<_> = results
        .map(|message| {
            (
                message["tool_call_id"].as_str().unwrap(),
                message["content"].is_array(),
            )
        })
        .collect();
    assert_eq!(results, [("n1", false), ("n0", true)]);
    assert_eq!(chat["messages"][4]["content"], "This was not done.");
    let description = chat["tools"][0]["function"]["description"]
        .as_str()
        .unwrap();
    assert!(description.contains("browser"));
}

#[tokio::test]
async fn does_nothing_of_a_turn_that_was_cut_off() {
    for (tool, actions) in [
        (json!({"type": "computer"}), json!([])),
        (preview(), Value::Null),
    ] {
        let mut request = request(&json!({"tools": [tool]}));
        let calls = [r#"{"action":"wait"}"#, r#"{"action":"type","text":"rm"}"#];
        let mut events = translated_for(&request, &turn(&calls, "length"), 11).await;
        let mut last = events.pop().unwrap();
        assert_eq!(last["type"], "response.incomplete");
        let item = last["response"]["output"][0].take();
        assert_eq!(item["status"], "incomplete");
        assert_eq!(
            (&item["actions"], &item["action"]),
            (&actions, &Value::Null)
        );

        // It is not told, as there is nothing to tell.
        let before = chat(&request.clone().into())["messages"].take();
        super::super::mcp::append(&mut request, [item]);
        assert_eq!(chat(&request.into())["messages"], before);
    }
}

#[tokio::test]
async fn works_together_with_other_tools() {
    let tools = json!([
        {"type": "computer"}, {"type": "web_search"}, {"type": "function", "name": "save"},
    ]);
    let request = request(&json!({"tools": tools}));
    let call = |i: usize, name: &str, arguments: &str| json!({"index": i, "id": format!("n{i}"), "function": {"name": name, "arguments": arguments}});
    let calls = [
        call(0, "save", "{}"),
        call(1, "computer", r#"{"action":"wait"}"#),
        call(2, "web_search", r#"{"query":"rust"}"#),
    ];
    let bytes = rounded(&[chunk(&json!({"tool_calls": calls})), finish("tool_calls")]);
    let (mut events, gateway) = searched(&request, &[bytes]).await;
    let last = events.pop().unwrap();
    assert_eq!(last["type"], "response.completed");
    let mut found = statuses(&last["response"]["output"]);
    found.sort_unstable();
    assert_eq!(
        found,
        [
            ("computer_call", "completed"),
            ("function_call", "completed"),
            ("web_search_call", "completed")
        ]
    );
    // The client has to go on.
    assert_eq!(gateway.queries(), ["rust"]);
    assert_eq!(gateway.asked().len(), 0);
}

#[tokio::test]
async fn answers_whole_requests() {
    let request = request(&json!({"stream": false}));
    let function = json!({"name": "computer", "arguments": {"action": "wait"}});
    let answer = json!({"choices": [{
        "message": {"role": "assistant", "content": "Wait.", "tool_calls": [{"function": function}]},
        "finish_reason": "tool_calls",
    }]});
    let upstream = whole_response(200, &answer);
    let response = from_chat(upstream, &request, Vec::new(), Scripted::default()).await;
    let response: Value = response.unwrap().json().await.unwrap();
    assert_eq!(response["output"][0]["type"], "message");
    assert_eq!(response["output"][1]["actions"], json!([{"type": "wait"}]));
    let id = response["output"][1]["call_id"].as_str().unwrap();
    assert!(id.starts_with("call_"));
}

#[test]
fn a_choice_can_name_the_computer() {
    for name in ["computer", "computer_use", "computer_use_preview"] {
        let chat = chat(&request(&json!({"tool_choice": {"type": name}})).into());
        assert_eq!(
            chat["tool_choice"],
            json!({"type": "function", "function": {"name": "computer"}})
        );
    }
}

#[test]
fn refuses_screenshots_of_unknown_size() {
    for output in [
        json!({"type": "computer_screenshot", "image_url": "https://pictures.example/1.png"}),
        json!({"type": "computer_screenshot", "image_url": "data:image/png;base64,AAAA"}),
        json!({"type": "computer_screenshot", "file_id": "file_1"}),
        json!({"type": "computer_screenshot"}),
    ] {
        let mut request = request(&json!({}));
        request["input"][2]["output"] = output;
        let why = refusal(&request.into());
        assert!(why.starts_with("`input[2].output"), "{why}");
    }
    let two = json!({"tools": [{"type": "computer"}, preview()]});
    assert!(refusal(&request(&two).into()).contains("two tools"));
}
