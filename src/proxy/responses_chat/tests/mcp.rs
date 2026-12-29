//! Tests of the `mcp` tool.

use super::*;

/// The tools of the server `wiki`, which would have been listed before.
fn list(names: &[&str]) -> Value {
    let tools = names.iter().map(|name| {
        json!({
            "name": name, "description": format!("Does {name}."),
            "input_schema": {"type": "object"},
            "annotations": {"readOnlyHint": name.starts_with("read")},
        })
    });
    let tools: Vec<_> = tools.collect();
    json!({"id": "mcpl_1", "type": "mcp_list_tools", "server_label": "wiki", "tools": tools})
}

/// A request that offers `read`, `write`, `broken` and `gone` of the wiki.
fn wiki(tool: &Value, more: &Value) -> Map<String, Value> {
    let mut wiki = object(&json!({"type": "mcp", "server_label": "wiki"}));
    wiki.extend(object(tool));
    let input = [
        json!({"role": "user", "content": "hi"}),
        list(&["read", "write", "broken", "gone"]),
    ];
    let mut request = search_request(&json!({"tools": [wiki], "input": input}));
    request.extend(object(more));
    request
}

fn freely() -> Value {
    json!({"require_approval": "never"})
}

fn names(chat: &Value) -> Vec<&str> {
    let tools = chat["tools"].as_array().into_iter().flatten();
    let names = tools.map(|tool| tool["function"]["name"].as_str().unwrap());
    names.collect()
}

fn why_not(request: &Map<String, Value>) -> String {
    to_chat(request, &Hosted::ALL).unwrap_err().to_string()
}

/// The items of a call that needs an approval, and of the answer to that.
fn asked(id: &str, tool: &str) -> Value {
    json!({"id": id, "type": "mcp_approval_request", "server_label": "wiki", "name": tool, "arguments": "{\"a\":1}"})
}

fn decided(id: &str, approve: bool) -> Value {
    json!({"type": "mcp_approval_response", "approval_request_id": id, "approve": approve, "reason": "Too risky."})
}

fn with_items(tool: &Value, items: &[Value]) -> Map<String, Value> {
    let mut request = wiki(tool, &json!({}));
    super::super::mcp::append(&mut request, items.iter().cloned());
    request
}

#[test]
fn offers_the_tools_of_a_server_as_functions() {
    let chat = chat(&wiki(&json!({}), &json!({})).into());
    assert_eq!(
        chat["tools"][0],
        json!({"type": "function", "function": {
            "name": "wiki__read",
            "parameters": {"type": "object", "properties": {}},
            "description": "Does read.",
        }})
    );
    assert_eq!(chat["messages"], json!([{"role": "user", "content": "hi"}]));
}

#[test]
fn offers_only_the_tools_that_the_client_allows() {
    for (allowed, expected) in [
        (json!(["write", "nope"]), vec!["wiki__write"]),
        (json!({"tool_names": ["read"]}), vec!["wiki__read"]),
        (json!({"read_only": true}), vec!["wiki__read"]),
        (json!({"read_only": true, "tool_names": ["write"]}), vec![]),
        (json!([]), vec![]),
    ] {
        let request = wiki(&json!({"allowed_tools": allowed}), &json!({}));
        assert_eq!(names(&chat(&request.into())), expected, "{allowed}");
    }
}

#[test]
fn names_of_functions_are_legal_and_different() {
    let label = "a wiki: ž";
    let long = "x".repeat(80);
    let mut list = list(&["read.page", "read page", &long, &format!("{long}y")]);
    list["server_label"] = label.into();
    let function = json!({"type": "function", "name": "a_wiki____read_page"});
    let request = json!({
        "input": [{"role": "user", "content": "hi"}, list],
        "tools": [{"type": "mcp", "server_label": label}, function],
    });
    let chat = chat(&request);
    let names = names(&chat);
    // That of the client stays as it is.
    assert_eq!(names[0], "a_wiki____read_page");
    assert_eq!(names.len(), 5);
    for (i, name) in names.iter().enumerate() {
        assert!(name.len() <= 64 && !names[..i].contains(name), "{names:?}");
        assert!(name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'));
    }
}

#[test]
fn refuses_options_that_would_get_lost() {
    for (tool, expected) in [
        (json!({"connector_id": "connector_gmail"}), "connector_id"),
        (json!({"server_label": null}), "server_label"),
        (json!({"allowed_tools": {"tags": []}}), "allowed_tools.tags"),
        (json!({"allowed_tools": [1]}), "allowed_tools"),
        (json!({"require_approval": "sometimes"}), "require_approval"),
        (
            json!({"require_approval": {"maybe": []}}),
            "require_approval.maybe",
        ),
    ] {
        let message = why_not(&wiki(&tool, &json!({})));
        assert!(message.contains(expected), "{message}");
    }
    let tool = json!({"type": "mcp", "server_label": "wiki"});
    let twice = search_request(&json!({"tools": [tool, tool]}));
    assert!(why_not(&twice).contains("two servers named \"wiki\""));
    let request = json!({"input": "hi", "tools": [tool]});
    assert!(refusal(&request).contains("no MCP server"));
}

#[test]
fn a_choice_can_name_a_server_or_a_tool() {
    let choice = |choice: Value| {
        let mut request = wiki(&json!({}), &json!({"tool_choice": choice}));
        request["tools"]
            .as_array_mut()
            .unwrap()
            .push(json!({"type": "web_search"}));
        request
    };
    let wiki = json!({"type": "mcp", "server_label": "wiki"});
    let write = json!({"type": "mcp", "server_label": "wiki", "name": "write"});
    let of_server = chat(&choice(wiki).into());
    assert_eq!(of_server["tool_choice"], "required");
    assert_eq!(names(&of_server).len(), 4);
    let of_tool = chat(&choice(write.clone()).into());
    let function = json!({"type": "function", "function": {"name": "wiki__write"}});
    assert_eq!(of_tool["tool_choice"], function);
    let allowed =
        json!({"type": "allowed_tools", "mode": "auto", "tools": [write, {"type": "web_search"}]});
    assert_eq!(
        names(&chat(&choice(allowed).into())),
        ["web_search", "wiki__write"]
    );

    let nope = json!({"type": "mcp", "server_label": "wiki", "name": "nope"});
    assert!(why_not(&choice(nope.clone())).contains("does not have nope"));
    // This cannot be told before the tools are listed.
    let mut unlisted = choice(nope);
    unlisted["input"] = "hi".into();
    assert_eq!(names(&chat(&unlisted.into())), [""; 0]);
}

#[tokio::test]
async fn calls_tools_until_the_model_answers() {
    let rounds = [
        calling(&[
            ("wiki__read", json!({"page": 1})),
            ("wiki__write", json!({"page": 2})),
        ]),
        answering("Done."),
    ];
    let (events, gateway) = searched(&wiki(&freely(), &json!({})), &rounds).await;
    let output = output(&events);
    let expected = [
        ("mcp_call", "completed"),
        ("mcp_call", "completed"),
        ("message", "completed"),
    ];
    assert_eq!(statuses(output), expected);
    let mut call = object(&output[0]);
    let id = call.shift_remove("id").unwrap();
    assert!(id.as_str().unwrap().starts_with("mcp_"));
    assert_eq!(
        Value::from(call),
        json!({
            "type": "mcp_call", "status": "completed", "approval_request_id": null,
            "arguments": "{\"page\":1}", "error": null, "name": "read",
            "output": "{\"page\":1}", "server_label": "wiki",
        })
    );
    let of_first: Vec<_> = events
        .iter()
        .filter(|event| event["item_id"] == id || event["item"]["id"] == id)
        .cloned()
        .collect();
    assert_eq!(
        kinds(&of_first),
        [
            "output_item.added",
            "mcp_call.in_progress",
            "mcp_call_arguments.delta",
            "mcp_call_arguments.done",
            "mcp_call.completed",
            "output_item.done",
        ]
    );
    let called = gateway.called.lock().unwrap();
    let tools: Vec<_> = called.iter().map(|call| call.tool.as_str()).collect();
    assert_eq!(tools, ["read", "write"]);
    drop(called);

    let asked = &gateway.asked()[0];
    let messages = asked["messages"].as_array().unwrap();
    assert_eq!(
        messages[1]["tool_calls"][0]["function"]["name"],
        "wiki__read"
    );
    assert_eq!(messages[1]["tool_calls"][0]["id"], id);
    assert_eq!(messages[2]["content"], "{\"page\":1}");
    assert_eq!(names(asked).len(), 4);
}

#[tokio::test]
async fn failed_calls_are_told_to_the_model() {
    let rounds = [
        calling(&[("wiki__broken", json!({})), ("wiki__gone", json!({}))]),
        answering("It is broken."),
    ];
    let (events, gateway) = searched(&wiki(&freely(), &json!({})), &rounds).await;
    let output = output(&events);
    assert_eq!(statuses(output)[..2], [("mcp_call", "failed"); 2]);
    assert_eq!(output[0]["error"]["type"], "mcp_tool_execution_error");
    let messages = &gateway.asked()[0]["messages"];
    assert_eq!(messages[2]["content"], "The call failed: out of order");
    let late = messages[3]["content"].as_str().unwrap();
    assert!(late.contains("did not answer within 60 s"), "{late}");
    assert_eq!(
        kinds(&events)
            .iter()
            .filter(|kind| **kind == "mcp_call.failed")
            .count(),
        2
    );
}

#[tokio::test]
async fn a_response_has_a_limited_number_of_calls() {
    let calls = vec![("wiki__read", json!({})); 40];
    for (limit, expected) in [(json!(null), 32), (json!(2), 2), (json!(100), 32)] {
        let rounds = [calling(&calls), answering("Enough.")];
        let request = wiki(&freely(), &json!({"max_tool_calls": limit}));
        let (events, gateway) = searched(&request, &rounds).await;
        assert_eq!(gateway.called.lock().unwrap().len(), expected);
        assert_eq!(output(&events)[39]["status"], "incomplete");
        assert_eq!(gateway.asked()[0]["tool_choice"], "none");
    }
}

#[tokio::test]
async fn calls_wait_for_an_approval_if_the_client_wants_that() {
    for (approval, free) in [
        (json!(null), vec![]),
        (json!("always"), vec![]),
        (json!("never"), vec!["read", "write"]),
        (json!({"never": ["read"]}), vec!["read"]),
        (json!({"never": {"read_only": true}}), vec!["read"]),
        (json!({"always": ["write"], "never": {}}), vec!["read"]),
        // What is in neither needs one.
        (json!({"always": ["write"]}), vec![]),
    ] {
        for tool in ["read", "write"] {
            let rounds = [
                calling(&[(&format!("wiki__{tool}"), json!({"a": 1}))]),
                answering("Done."),
            ];
            let request = wiki(&json!({"require_approval": approval}), &json!({}));
            let (events, gateway) = searched(&request, &rounds).await;
            let is_free = free.contains(&tool);
            assert_eq!(gateway.called.lock().unwrap().len(), usize::from(is_free));
            let output = output(&events);
            if is_free {
                assert_eq!(output[0]["type"], "mcp_call", "{approval} {tool}");
                continue;
            }
            assert_eq!(output.as_array().unwrap().len(), 1);
            let mut expected = asked("", tool);
            expected["id"] = output[0]["id"].clone();
            assert_eq!(output[0], expected, "{approval} {tool}");
            assert_eq!(
                kinds(&events)[2..4],
                ["output_item.added", "output_item.done"]
            );
        }
    }
}

#[tokio::test]
async fn approvals_and_calls_of_the_client_end_the_response_together() {
    let mut request = wiki(
        &json!({"require_approval": {"never": ["read"]}}),
        &json!({}),
    );
    request["tools"]
        .as_array_mut()
        .unwrap()
        .push(json!({"type": "function", "name": "mine"}));
    let calls = [
        ("wiki__write", json!({})),
        ("wiki__read", json!({})),
        ("mine", json!({})),
    ];
    let (events, gateway) = searched(&request, &[calling(&calls)]).await;
    let output = output(&events).as_array().unwrap();
    let mut types: Vec<_> = output
        .iter()
        .map(|item| item["type"].as_str().unwrap())
        .collect();
    types.sort_unstable();
    assert_eq!(types, ["function_call", "mcp_approval_request", "mcp_call"]);
    assert_eq!(gateway.called.lock().unwrap().len(), 1);
    assert_eq!(gateway.asked().len(), 0);
}

#[tokio::test]
async fn calls_that_were_cut_off_are_neither_run_nor_approved() {
    for approval in ["never", "always"] {
        let call = json!({"tool_calls": [{"index": 0, "id": "c", "function": {"name": "wiki__write", "arguments": "{\"a"}}]});
        let round = rounded(&[chunk(&call), finish("length")]);
        let request = wiki(&json!({"require_approval": approval}), &json!({}));
        let (events, gateway) = searched(&request, &[round]).await;
        let last = events.last().unwrap();
        assert_eq!(last["type"], "response.incomplete");
        assert_eq!(
            statuses(&last["response"]["output"]),
            [("mcp_call", "incomplete")]
        );
        assert_eq!(gateway.called.lock().unwrap().len(), 0);
    }
}

#[tokio::test]
async fn an_approved_call_is_run_once_before_the_model_is_asked() {
    let first = with_items(&json!({}), &[asked("r1", "write"), decided("r1", true)]);
    let mut prepared = Preparation::new(&first);
    let calls = Mutex::new(Vec::new());
    let run = async |call: McpCall| {
        calls.lock().unwrap().push(call.tool);
        Ok("Saved.".to_owned())
    };
    // Another backend does not run it again.
    for _ in 0..2 {
        prepared.run_approved(run).await.unwrap();
    }
    assert_eq!(*calls.lock().unwrap(), ["write"]);
    let item = &prepared.items[0];
    assert_eq!(
        (&item["output"], &item["approval_request_id"]),
        (&json!("Saved."), &json!("r1"))
    );
    let messages = chat(&prepared.request.clone().into())["messages"].take();
    assert_eq!(messages.as_array().unwrap().len(), 3);
    assert_eq!(
        messages[1]["tool_calls"][0]["function"],
        json!({"name": "wiki__write", "arguments": "{\"a\":1}"})
    );
    assert_eq!(messages[2]["content"], "Saved.");

    // The item is the first of the response, and not told twice in later rounds.
    let gateway = streams(&[answering("Saved it.")]);
    let mut request = prepared.request.clone();
    request["tools"][0]["require_approval"] = "never".into();
    let rounds = Rounds::new(&request, prepared.items, gateway.clone());
    let out: Vec<_> = events(
        stream_response(&calling(&[("wiki__read", json!({}))]), 11),
        rounds,
    )
    .map(|bytes| String::from_utf8(bytes.unwrap().to_vec()).unwrap())
    .collect()
    .await;
    let out = out.concat();
    let last = out
        .lines()
        .rev()
        .find_map(|line| line.strip_prefix("data: "));
    let last: Value = serde_json::from_str(last.unwrap()).unwrap();
    let kinds = statuses(&last["response"]["output"]);
    assert_eq!(
        kinds,
        [
            ("mcp_call", "completed"),
            ("mcp_call", "completed"),
            ("message", "completed")
        ]
    );
    assert!(out.contains("event: response.mcp_call.completed\ndata: {\"type\":\"response.mcp_call.completed\",\"sequence_number\":4,"), "{out}");
    let asked = gateway.asked()[0].to_string();
    assert_eq!(asked.matches("Saved.").count(), 1);
}

#[tokio::test]
async fn approvals_that_do_not_fit_run_nothing() {
    let nothing = async |_| -> Result<String, mcp_client::Error> { panic!("a tool was called") };
    // Refused, not decided, used up, and no longer allowed.
    let used = json!({"id": "m", "type": "mcp_call", "server_label": "wiki", "name": "write", "arguments": "{}", "approval_request_id": "r1", "output": "Saved."});
    for (tool, items, expected) in [
        (
            json!({}),
            vec![decided("r1", false)],
            "The user refused this call. The reason: Too risky.",
        ),
        (json!({}), vec![], "The user has not approved this call."),
        (json!({}), vec![decided("r1", true), used], "Saved."),
        (
            json!({"allowed_tools": ["read"]}),
            vec![decided("r1", true)],
            "The call failed: the tool may not be called",
        ),
    ] {
        let items = [vec![asked("r1", "write")], items].concat();
        let mut prepared = Preparation::new(&with_items(&tool, &items));
        prepared.run_approved(nothing).await.unwrap();
        let messages = chat(&prepared.request.into())["messages"].take();
        assert_eq!(messages[2]["content"], expected);
        assert_eq!(messages.as_array().unwrap().len(), 3);
    }

    let unknown = with_items(&json!({}), &[decided("r9", true)]);
    assert!(why_not(&unknown).contains("no request \"r9\""));
    let mut other = with_items(&json!({}), &[asked("r1", "write"), decided("r1", true)]);
    other["tools"] = json!([]);
    assert!(why_not(&other).contains("server_label \"wiki\""));
}

#[test]
fn a_server_is_listed_once() {
    let request = |list: Value| {
        let tools = [
            json!({"type": "mcp", "server_label": "wiki"}),
            json!({"type": "mcp", "server_label": "notes"}),
        ];
        object(&json!({"input": [{"role": "user", "content": "hi"}, list], "tools": tools}))
    };
    let mut prepared = Preparation::new(&request(list(&["read"])));
    assert_eq!(prepared.unlisted(), ["notes"]);
    prepared.list("notes", &[]);
    assert_eq!(prepared.unlisted(), [""; 0]);
    // One that failed does not count.
    let mut failed = list(&[]);
    failed["error"] = "gone".into();
    assert_eq!(
        Preparation::new(&request(failed)).unlisted(),
        ["wiki", "notes"]
    );
}

#[tokio::test]
async fn credentials_are_not_in_the_response() {
    let secrets = json!({
        "require_approval": "never", "authorization": "my-token", "headers": {"X-Key": "my-key"},
    });
    let rounds = [calling(&[("wiki__read", json!({}))]), answering("Done.")];
    let (events, gateway) = searched(&wiki(&secrets, &json!({})), &rounds).await;
    let seen = format!("{events:?} {:?}", gateway.asked());
    assert!(!seen.contains("my-token") && !seen.contains("my-key"));
    let tool = json!({"type": "mcp", "server_label": "wiki", "require_approval": "never"});
    assert_eq!(events.last().unwrap()["response"]["tools"], json!([tool]));
}
