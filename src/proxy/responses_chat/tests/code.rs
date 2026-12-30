//! Tests of the `code_interpreter` tool.

use super::*;

fn request(more: &Value) -> Map<String, Value> {
    let tool = json!({"type": "code_interpreter", "container": {"type": "auto"}});
    let mut request = search_request(&json!({"tools": [tool]}));
    request.extend(object(more));
    request
}

fn running(codes: &[&str]) -> Vec<u8> {
    let calls = codes.iter();
    let calls: Vec<_> = calls
        .map(|code| ("python", json!({"code": code})))
        .collect();
    calling(&calls)
}

fn call(more: &Value) -> Value {
    let mut item = json!({
        "type": "code_interpreter_call", "id": "ci_1", "status": "completed",
        "container_id": "cntr_1", "code": "1 + 1", "outputs": [],
    });
    item.as_object_mut().unwrap().extend(object(more));
    item
}

#[test]
fn offers_the_tool_as_a_function() {
    let choice = json!({"tool_choice": {"type": "code_interpreter"}});
    let chat = to_chat(&request(&choice), &Hosted::ALL).unwrap();
    let chat = Value::from(chat);
    let function = &chat["tools"][0]["function"];
    assert_eq!(function["name"], "python");
    assert_eq!(function["parameters"]["required"], json!(["code"]));
    assert_eq!(chat["tool_choice"]["function"]["name"], "python");
    let error = refusal(&request(&json!({})).into());
    assert_eq!(error, "`tools[0]`: no sandbox");
}

#[test]
fn accepts_code_as_models_write_it() {
    for (arguments, expected) in [
        (r#"{"code": "print(1)\n"}"#, "print(1)\n"),
        ("print(1)", "print(1)"),
        (r#"{"code": "```python\nprint(1)\n```"}"#, "print(1)\n"),
        ("```\nprint('```')\n```\n", "print('```')\n"),
        (r#""1 + 1""#, "1 + 1"),
        (r#"{"code": "pri"#, ""),
    ] {
        assert_eq!(super::super::code::written(arguments), expected);
    }
}

#[test]
fn tells_the_model_what_earlier_code_did() {
    let long = format!("start{}end", "č".repeat(20_000));
    let logs = |logs: &str| json!({"type": "logs", "logs": logs});
    let image = json!({"type": "image", "url": "data:image/png;base64,AAAA"});
    let messages = messages(&json!([
        call(&json!({"outputs": [logs("2")]})),
        call(&json!({"outputs": [logs("2"), image, image]})),
        call(&json!({"outputs": [image]})),
        call(&json!({})),
        call(&json!({"outputs": null})),
        call(&json!({"status": "failed", "outputs": [logs("too much memory")]})),
        call(&json!({"status": "incomplete", "outputs": null})),
        call(&json!({"outputs": [logs(&long)]})),
    ]));
    assert_eq!(
        messages[0]["tool_calls"][0]["function"],
        json!({"name": "python", "arguments": "{\"code\":\"1 + 1\"}"})
    );
    let messages = messages.as_array().unwrap()[1..].iter();
    let mut told: Vec<_> = messages.map(|m| m["content"].as_str().unwrap()).collect();
    let cut = told.pop().unwrap();
    assert_eq!(
        told,
        [
            "2",
            "2\n[The user sees the figures: 2]",
            "[The user sees the figures: 1]",
            "The code ran without any output.",
            "The output is no longer available.",
            "The sandbox failed: too much memory",
            "This code was not run. Answer with what is known.",
        ]
    );
    assert!(cut.starts_with("startč") && cut.ends_with("čend"));
    assert!(cut.contains("bytes left out") && cut.len() < 20_100);
}

#[tokio::test]
async fn runs_code_and_gives_files() {
    let text = "Žltý [out](sandbox:/mnt/data/my%20out.csv) and sandbox:/mnt/data/old.csv.";
    let rounds = [running(&["write my out.csv"]), answering(text)];
    let (events, gateway) = searched(&request(&json!({})), &rounds).await;
    let of_call = events.iter().filter(|event| event["output_index"] == 0);
    let of_call: Vec<_> = of_call.cloned().collect();
    assert_eq!(
        kinds(&of_call),
        [
            "output_item.added",
            "code_interpreter_call.in_progress",
            "code_interpreter_call_code.delta",
            "code_interpreter_call_code.done",
            "code_interpreter_call.interpreting",
            "code_interpreter_call.completed",
            "output_item.done",
        ]
    );
    assert_eq!(of_call[0]["item"]["container_id"], "cntr_1");
    assert_eq!(of_call[3]["code"], "write my out.csv");
    let output = output(&events);
    assert_eq!(
        without_ids(json!([output[0]])),
        json!([{
            "type": "code_interpreter_call", "status": "completed", "container_id": "cntr_1",
            "code": "write my out.csv",
            "outputs": [{"type": "logs", "logs": "write my out.csv"}],
        }])
    );
    let made = |id: &str, name: &str, start: usize, end: usize| {
        json!({
            "type": "container_file_citation", "container_id": "cntr_1", "file_id": id,
            "filename": name, "start_index": start, "end_index": end,
        })
    };
    assert_eq!(
        output[1]["content"][0]["annotations"],
        json!([
            made("cfile_my out.csv", "my out.csv", 11, 41),
            made("cfile_old", "old.csv", 47, 72),
        ])
    );
    assert_eq!(
        gateway.asked()[0]["messages"][2]["content"],
        "write my out.csv"
    );
}

#[tokio::test]
async fn files_that_no_text_links_come_with_the_last_one() {
    let saying = |text: &str, code: &str| {
        let function = json!({"name": "python", "arguments": json!({"code": code}).to_string()});
        let calls = json!({"tool_calls": [{"index": 0, "id": "c", "function": function}]});
        rounded(&[
            chunk(&json!({"content": text})),
            chunk(&calls),
            finish("tool_calls"),
        ])
    };
    let rounds = [
        running(&["write a", "write b"]),
        saying("See sandbox:/mnt/data/b.", "1"),
        answering("Hotové."),
    ];
    let (events, _) = searched(&request(&json!({})), &rounds).await;
    let output = output(&events);
    let files = |i: usize| -> Vec<_> {
        let annotations = output[i]["content"][0]["annotations"].as_array();
        let annotations = annotations.unwrap().iter();
        annotations
            .map(|a| (a["file_id"].as_str().unwrap(), a["start_index"].as_u64()))
            .collect()
    };
    assert_eq!(files(2), [("cfile_b", Some(4))]);
    assert_eq!(files(4), [("cfile_a", Some(7))]);
}

#[tokio::test]
async fn failures_and_limits_are_told_to_the_model() {
    let codes = ["broken", "expired", "plot", "more"];
    let rounds = [running(&codes), answering("Hm.")];
    let (events, gateway) = searched(&request(&json!({})), &rounds).await;
    let output = output(&events);
    assert_eq!(
        statuses(output),
        [
            ("code_interpreter_call", "failed"),
            ("code_interpreter_call", "completed"),
            ("code_interpreter_call", "completed"),
            ("code_interpreter_call", "incomplete"),
            ("message", "completed"),
        ]
    );
    // One after the other, and never more than allowed.
    assert_eq!(*gateway.codes.lock().unwrap(), codes[..3]);
    assert_eq!(output[1]["container_id"], "cntr_2");
    assert_eq!(output[2]["outputs"][1]["type"], "image");
    let asked = gateway.asked();
    assert_eq!(asked[0]["tool_choice"], "none");
    let told = asked[0]["messages"][2]["content"].as_str().unwrap();
    assert_eq!(told, "The sandbox failed: it took too much memory");
}

#[tokio::test]
async fn pictures_have_to_fit_into_the_response() {
    let rounds = [running(&["huge"]), answering("Hm.")];
    let (events, _) = searched(&request(&json!({})), &rounds).await;
    let outputs = &output(&events)[0]["outputs"];
    assert_eq!(outputs.as_array().unwrap().len(), 1);
    let logs = outputs[0]["logs"].as_str().unwrap();
    assert!(logs.contains("does not see"), "{logs}");
}

#[tokio::test]
async fn code_of_a_turn_that_was_cut_off_does_not_run() {
    let call = json!({"index": 0, "id": "c", "function": {"name": "python", "arguments": "{\"code\": \"pri"}});
    let round = rounded(&[chunk(&json!({"tool_calls": [call]})), finish("length")]);
    let (events, gateway) = searched(&request(&json!({})), &[round]).await;
    let last = events.last().unwrap();
    assert_eq!(last["type"], "response.incomplete");
    assert_eq!(last["response"]["output"][0]["status"], "incomplete");
    assert!(gateway.codes.lock().unwrap().is_empty());
}
