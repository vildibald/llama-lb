//! Tests of the `file_search` tool.

use super::*;

fn request(tool: &Value, more: &Value) -> Map<String, Value> {
    let mut files = object(&json!({"type": "file_search", "vector_store_ids": ["vs_1"]}));
    files.extend(object(tool));
    let mut request = search_request(&json!({"tools": [files]}));
    request.extend(object(more));
    request
}

fn looking(queries: &[&str]) -> Vec<u8> {
    let calls = queries.iter();
    let calls: Vec<_> = calls
        .map(|query| ("file_search", json!({"query": query})))
        .collect();
    calling(&calls)
}

#[test]
fn offers_the_tool_as_a_function() {
    let chat = to_chat(
        &request(&json!({}), &json!({"tool_choice": {"type": "file_search"}})),
        &Hosted::ALL,
    );
    let chat = Value::from(chat.unwrap());
    let function = &chat["tools"][0]["function"];
    assert_eq!(function["name"], "file_search");
    assert_eq!(function["parameters"]["required"], json!(["query"]));
    assert_eq!(chat["tool_choice"]["function"]["name"], "file_search");
}

#[test]
fn refuses_options_that_it_cannot_follow() {
    for (tool, expected) in [
        (json!({"vector_store_ids": []}), "vector_store_ids"),
        (json!({"max_num_results": 51}), "max_num_results"),
        (
            json!({"filters": {"type": "like", "key": "a", "value": "b"}}),
            "like",
        ),
        (
            json!({"ranking_options": {"score_threshold": 2}}),
            "score_threshold",
        ),
    ] {
        let error = to_chat(&request(&tool, &json!({})), &Hosted::ALL).unwrap_err();
        let error = error.to_string();
        assert!(
            error.starts_with("`tools[0]") && error.contains(expected),
            "{error}"
        );
    }
    let error = refusal(&request(&json!({}), &json!({})).into());
    assert_eq!(error, "`tools[0]`: no such store");
}

#[test]
fn tells_the_model_what_earlier_searches_found() {
    let search = |more: Value| {
        let mut item = json!({"type": "file_search_call", "id": "fs_1", "status": "completed", "queries": ["a"], "results": null});
        item.as_object_mut().unwrap().extend(object(&more));
        item
    };
    let messages = messages(&json!([
        search(json!({"results": [
            {"file_id": "file-1", "filename": "a.md", "score": 1, "attributes": {}, "text": "One\nTwo"},
            {"file_id": "file-2", "filename": "b.md", "score": 0.5, "attributes": {}, "text": "Three"},
        ]})),
        search(json!({"results": []})),
        search(json!({})),
        search(json!({"status": "failed"})),
        search(json!({"status": "incomplete"})),
    ]));
    assert_eq!(
        messages[0]["tool_calls"][0]["function"],
        json!({"name": "file_search", "arguments": "{\"query\":\"a\"}"})
    );
    let messages = messages.as_array().unwrap()[1..].iter();
    let told: Vec<_> = messages.map(|m| m["content"].as_str().unwrap()).collect();
    assert_eq!(
        told,
        [
            "[a.md]\nOne\nTwo\n\n---\n\n[b.md]\nThree",
            "Nothing was found.",
            "The results are no longer available.",
            "The search failed.",
            "This search was not run. Answer with what is known.",
        ]
    );
}

#[tokio::test]
async fn searches_and_cites_files() {
    let tool = json!({"max_num_results": 3, "ranking_options": {"score_threshold": 0.5}});
    let rounds = [looking(&["money"]), answering("Žltá [report.pdf] and [x].")];
    let (events, gateway) = searched(&request(&tool, &json!({})), &rounds).await;
    let of_search = events.iter().filter(|event| event["output_index"] == 0);
    let of_search: Vec<_> = of_search.cloned().collect();
    assert_eq!(
        kinds(&of_search),
        [
            "output_item.added",
            "file_search_call.in_progress",
            "file_search_call.searching",
            "file_search_call.completed",
            "output_item.done",
        ]
    );
    let item = &output(&events)[0];
    assert!(item["id"].as_str().unwrap().starts_with("fs_"));
    assert_eq!(item["queries"], json!(["money"]));
    assert_eq!(item["results"][0]["text"], "All about money");
    assert_eq!(
        output(&events)[1]["content"][0]["annotations"],
        json!([{"type": "file_citation", "index": 5, "file_id": "file-1", "filename": "report.pdf"}])
    );
    let (query, options) = gateway.file_searches.lock().unwrap()[0].clone();
    assert_eq!((&*query, options.max_results), ("money", Some(3)));
    assert_eq!(options.stores, ["vs_1"]);
    assert!((options.ranking.threshold - 0.5).abs() < 1e-9);
    let asked = gateway.asked();
    assert_eq!(
        asked[0]["messages"][2]["content"],
        "[report.pdf]\nAll about money"
    );
}

#[tokio::test]
async fn failed_and_surplus_searches_are_told_to_the_model() {
    let rounds = [looking(&["broken", "nothing", "more"]), answering("Hm.")];
    let (events, gateway) = searched(&request(&json!({}), &json!({})), &rounds).await;
    assert_eq!(
        statuses(output(&events)),
        [
            ("file_search_call", "failed"),
            ("file_search_call", "completed"),
            ("file_search_call", "incomplete"),
            ("message", "completed"),
        ]
    );
    assert_eq!(gateway.file_searches.lock().unwrap().len(), 2);
    let asked = gateway.asked();
    let told = asked[0]["messages"].as_array().unwrap()[2..].iter();
    let told: Vec<_> = told.map(|m| m["content"].as_str().unwrap()).collect();
    assert_eq!(told[..2], ["The search failed.", "Nothing was found."]);
    assert!(told[2].starts_with("This search was not run."));
}

#[tokio::test]
async fn goes_together_with_other_tools() {
    let request = search_request(&json!({"tools": [
        {"type": "file_search", "vector_store_ids": ["vs_1"]}, {"type": "web_search"},
    ]}));
    let calls = [
        ("web_search", json!({"query": "a"})),
        ("file_search", json!({"query": "b"})),
    ];
    let text = "https://a.example and [report.pdf]";
    let (events, _) = searched(&request, &[calling(&calls), answering(text)]).await;
    let output = output(&events);
    assert_eq!(
        statuses(output),
        [
            ("web_search_call", "completed"),
            ("file_search_call", "completed"),
            ("message", "completed"),
        ]
    );
    let annotations = &output[2]["content"][0]["annotations"];
    assert_eq!(annotations[0]["type"], "url_citation");
    assert_eq!(annotations[1]["type"], "file_citation");
}
