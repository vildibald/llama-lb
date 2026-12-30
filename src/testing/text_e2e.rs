//! What the end-to-end tests with engines for text share.
//!
//! Models may word their answers in any way, and some engines have fixed ones, so mostly their
//! structure is checked.

use std::time::Duration;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use reqwest::multipart::{Form, Part};
use serde_json::{Value, json};
use tokio::time::{Instant, sleep};

use super::{
    KEY, McpStandIn, Mock, SANDBOX_TOKEN, SandboxMock, SearXng, TestServer,
    e2e::{json, logged},
    eventually,
    files::pdf,
};
use crate::{
    config::{Api, Config, Engine, Modality, Secret},
    db::LogEntry,
    health,
};

/// The status of a request whose client has gone.
const CLIENT_CLOSED: i64 = 499;

/// An engine that serves a text model.
#[derive(Clone, Copy)]
pub struct TextEngine<'a> {
    pub engine: Engine,
    pub url: &'a str,
    pub key: &'a str,
    pub model: &'a str,
    pub slots: u32,
    /// Whether to use its Responses API. Otherwise llama-lb makes responses of chats.
    pub has_responses: bool,
}

impl TextEngine<'_> {
    /// llama-lb with the engine as the only backend, of model-a.
    pub async fn server(&self) -> TestServer {
        self.server_with(|_| {}).await
    }

    pub async fn server_with(&self, edit: impl FnOnce(&mut Config)) -> TestServer {
        TestServer::start(|c| {
            c.routing.model_fallback = false;
            c.routing.openrouter_fallback = false;
            c.routing.queue_wait_ms = 120_000;
            c.backends.truncate(1);
            let backend = &mut c.backends[0];
            self.url.clone_into(&mut backend.base_url);
            backend.engine = self.engine;
            backend.api = vec![Api::OpenAi, Api::Anthropic];
            if self.has_responses {
                backend.api.push(Api::Responses);
            }
            backend.slots = self.slots;
            backend.upstream_model = Some(self.model.into());
            backend.api_key = Some(Secret::new(self.key));
            edit(c);
        })
        .await
    }

    pub async fn get(&self, path: &str) -> reqwest::Response {
        let request = reqwest::Client::new().get(format!("{}{path}", self.url));
        request.bearer_auth(self.key).send().await.unwrap()
    }

    /// Loads or unloads the model, with the path of Basalt and Strata.
    pub async fn control(&self, path: &str) {
        let request = reqwest::Client::new().post(format!("{}{path}", self.url));
        let request = request.bearer_auth(self.key).json(&json!({}));
        json(request.send().await.unwrap(), 200).await;
    }
}

/// A question with a predictable answer, in the format of chats and messages. Streams ask it in other
/// words, because an engine that remembers the whole prompt has no speed to report.
pub fn question(stream: bool) -> Value {
    let content = if stream {
        "Name the capital of France."
    } else {
        "What is the capital of France?"
    };
    json!({
        "model": "model-a", "stream": stream, "temperature": 0, "max_tokens": 64,
        "messages": [{"role": "user", "content": content}],
    })
}

/// A chat whose answer only ends at `max_tokens`. The engine of Basalt's tests looks for the word.
fn long_chat(stream: bool, max_tokens: u32) -> Value {
    let mut body = question(stream);
    body["messages"][0]["content"] = json!("LONGREPLY: tell me a long story.");
    body["max_tokens"] = json!(max_tokens);
    body["ignore_eos"] = json!(true);
    body
}

/// The events of a stream, without the `[DONE]` of the OpenAI format.
pub async fn events(server: &TestServer, path: &str, body: &Value) -> Vec<Value> {
    let response = server.post(path, body).await;
    let status = response.status();
    let text = response.text().await.unwrap();
    assert_eq!(status, 200, "{text}");
    let data = text.lines().filter_map(|line| line.strip_prefix("data: "));
    data.filter(|data| *data != "[DONE]")
        .map(|data| serde_json::from_str(data).unwrap())
        .collect()
}

/// The texts at a JSON pointer in all events, joined.
pub fn joined(events: &[Value], pointer: &str) -> String {
    let texts = events.iter().filter_map(|event| event.pointer(pointer));
    texts.filter_map(Value::as_str).collect()
}

/// The engines report their token counts in all formats, and the speeds in some.
pub fn check_numbers(entry: &LogEntry, has_speeds: bool) {
    assert_eq!(entry.status, 200, "{entry:?}");
    assert!(entry.prompt_tokens > Some(0), "{entry:?}");
    assert!(entry.completion_tokens > Some(0), "{entry:?}");
    assert_eq!(entry.ttft_ms.is_some(), entry.stream, "{entry:?}");
    if has_speeds {
        assert_eq!(entry.metric_source, "engine", "{entry:?}");
        assert!(entry.prefill_tps > Some(0.0), "{entry:?}");
        assert!(entry.tg_tps > Some(0.0), "{entry:?}");
    }
}

/// Checks the backend now and returns whether it is up.
pub async fn is_up(server: &TestServer) -> bool {
    let snapshot = server.app.live.snapshot();
    let (backend, pool) = snapshot.backends().next().unwrap();
    health::check(&server.app, backend, pool).await;
    !pool.health.is_down()
}

pub async fn is_healthy(server: &TestServer) {
    assert!(is_up(server).await);
    let models = json(server.get("/v1/models").await, 200).await;
    let mut models = models["data"].as_array().unwrap().iter();
    assert!(models.any(|model| model["id"] == "model-a"));
}

/// The answers have to contain `expected`.
pub async fn chats(server: &TestServer, last: &mut Option<i64>, expected: &str) {
    let path = "/v1/chat/completions";
    let answer = json(server.post(path, &question(false)).await, 200).await;
    let text = answer["choices"][0]["message"]["content"].as_str().unwrap();
    assert!(text.contains(expected), "{answer}");
    check_numbers(&logged(server, last).await, true);

    let events = events(server, path, &question(true)).await;
    let text = joined(&events, "/choices/0/delta/content");
    assert!(text.contains(expected), "{events:?}");
    check_numbers(&logged(server, last).await, true);
}

pub async fn completes_texts(
    server: &TestServer,
    last: &mut Option<i64>,
    expected: &str,
    has_speeds: bool,
) {
    let path = "/v1/completions";
    let mut body = json!({
        "model": "model-a", "prompt": "The capital of France is", "temperature": 0,
        "max_tokens": 6,
    });
    let answer = json(server.post(path, &body).await, 200).await;
    let text = answer["choices"][0]["text"].as_str().unwrap();
    assert!(text.contains(expected), "{answer}");
    check_numbers(&logged(server, last).await, has_speeds);

    body["stream"] = json!(true);
    let events = events(server, path, &body).await;
    let text = joined(&events, "/choices/0/text");
    assert!(text.contains(expected), "{events:?}");
    check_numbers(&logged(server, last).await, has_speeds);
}

pub async fn answers_messages(
    server: &TestServer,
    last: &mut Option<i64>,
    expected: &str,
    has_speeds: bool,
) {
    let path = "/v1/messages";
    let answer = json(server.post(path, &question(false)).await, 200).await;
    let mut parts = answer["content"].as_array().unwrap().iter();
    let text = parts.find_map(|part| part["text"].as_str()).unwrap();
    assert!(text.contains(expected), "{answer}");
    let entry = logged(server, last).await;
    check_numbers(&entry, has_speeds);

    let events = events(server, path, &question(true)).await;
    let text = joined(&events, "/delta/text");
    assert!(text.contains(expected), "{events:?}");
    assert_eq!(events.last().unwrap()["type"], "message_stop");
    check_numbers(&logged(server, last).await, has_speeds);

    let body = json!({"model": "model-a", "messages": question(false)["messages"]});
    let count = server.post("/v1/messages/count_tokens", &body).await;
    let count = json(count, 200).await;
    assert_eq!(count["input_tokens"].as_i64(), entry.prompt_tokens);
}

/// The engines store no responses, so llama-lb has to send the history. `expected` is in the answer to
/// what the name was, which is Zelda.
pub async fn answers_responses(
    server: &TestServer,
    last: &mut Option<i64>,
    expected: &str,
    has_speeds: bool,
) {
    let path = "/v1/responses";
    let mut body = json!({
        "model": "model-a", "input": "My name is Zelda. Say hello.", "temperature": 0,
        "max_output_tokens": 48, "store": true,
    });
    let answer = json(server.post(path, &body).await, 200).await;
    let first = logged(server, last).await;
    check_numbers(&first, has_speeds);

    body["previous_response_id"] = answer["id"].clone();
    body["input"] = json!("What is my name?");
    body["stream"] = json!(true);
    let events = events(server, path, &body).await;
    assert_eq!(
        events.last().unwrap()["type"],
        "response.completed",
        "{events:?}"
    );
    let text = joined(&events, "/delta");
    assert!(text.contains(expected), "{events:?}");
    let second = logged(server, last).await;
    check_numbers(&second, has_speeds);
    assert!(second.prompt_tokens > first.prompt_tokens, "{second:?}");
}

/// Goes on after a web search. If the model can decide on its own to search, it has to do so.
pub async fn searches_the_web(engine: &TextEngine<'_>, can_decide: bool) {
    let web = SearXng::start().await;
    let server = engine
        .server_with(|c| {
            c.web_search.url = Some(web.url());
            c.api_keys[0].web_search = true;
        })
        .await;
    let path = "/v1/responses";
    let mut body = json!({
        "model": "model-a", "temperature": 0, "max_output_tokens": 256, "stream": true,
        "tools": [{"type": "web_search"}],
        "input": [
            {"role": "user", "content": "How warm is it in Rome?"},
            {
                "type": "web_search_call", "id": "ws_1", "status": "completed",
                "action": {"type": "search", "query": "weather in Rome"},
                "results": [{
                    "type": "text_result", "url": "https://weather.example/rome",
                    "title": "Weather in Rome", "snippet": "It is 23 degrees in Rome.",
                }],
            },
        ],
    });
    if !can_decide {
        // Fixed answers may not end before the limit.
        body["max_output_tokens"] = json!(48);
    }
    let answer = events(&server, path, &body).await;
    let last = &answer.last().unwrap()["type"];
    if !can_decide {
        assert!(!joined(&answer, "/delta").is_empty(), "{answer:?}");
        assert_ne!(*last, "response.failed", "{answer:?}");
        return;
    }
    assert_eq!(*last, "response.completed", "{answer:?}");
    assert!(joined(&answer, "/delta").contains("23"), "{answer:?}");

    body["input"] = json!("Search the web: how warm is it in Paris right now?");
    let answer = events(&server, path, &body).await;
    let last = answer.last().unwrap();
    assert_eq!(last["type"], "response.completed", "{answer:?}");
    let output = last["response"]["output"].as_array().unwrap();
    let mut searches = output.iter().filter(|i| i["type"] == "web_search_call");
    assert_eq!(searches.next().unwrap()["status"], "completed", "{last}");
    assert!(joined(&answer, "/delta").contains("17"), "{answer:?}");
    let (query, _) = web.searches().remove(0);
    assert!(query["q"].contains("Paris"), "{query:?}");
}

/// Answers a question about an uploaded PDF file. Only a model that reads can say what it expects.
pub async fn reads_files(engine: &TextEngine<'_>, expected: &str) {
    let server = engine.server_with(|c| c.api_keys[0].files = true).await;
    let pdf = pdf(&["Project report", "The secret word is marmalade."]);
    let part = Part::bytes(pdf).file_name("report.pdf");
    let form = Form::new().part("file", part).text("purpose", "user_data");
    let request = server.http.post(server.url("/v1/files")).multipart(form);
    let file = json(request.bearer_auth(KEY).send().await.unwrap(), 200).await;
    let body = json!({
        "model": "model-a", "temperature": 0, "max_output_tokens": 48, "stream": true,
        "input": [{"role": "user", "content": [
            {"type": "input_file", "file_id": file["id"]},
            {"type": "input_text", "text": "What is the secret word in the file?"},
        ]}],
    });
    let answer = events(&server, "/v1/responses", &body).await;
    let last = answer.last().unwrap();
    assert!(
        matches!(
            last["type"].as_str(),
            Some("response.completed" | "response.incomplete")
        ),
        "{answer:?}"
    );
    let text = joined(&answer, "/delta").to_lowercase();
    assert!(!text.is_empty() && text.contains(expected), "{text}");
}

/// A vector store with two files that can be searched.
pub async fn vector_store(server: &TestServer) -> Value {
    let mut files = Vec::new();
    for (name, text) in [
        ("pay.md", "The salary is paid on the 15th of every month."),
        ("pets.md", "Dogs may come to the office on Fridays."),
    ] {
        let part = Part::bytes(text.as_bytes()).file_name(name);
        let form = Form::new().part("file", part).text("purpose", "assistants");
        let request = server.http.post(server.url("/v1/files")).multipart(form);
        let file = json(request.bearer_auth(KEY).send().await.unwrap(), 200).await;
        files.push(file["id"].clone());
    }
    let body = json!({"file_ids": files});
    let mut store = json(server.post("/v1/vector_stores", &body).await, 200).await;
    let path = format!("/v1/vector_stores/{}", store["id"].as_str().unwrap());
    let end = Instant::now() + Duration::from_secs(30);
    while store["status"] != "completed" {
        assert!(Instant::now() < end, "{store}");
        sleep(Duration::from_millis(100)).await;
        store = json(server.get(&path).await, 200).await;
    }
    assert_eq!(store["file_counts"]["completed"], 2, "{store}");
    store["id"].clone()
}

/// Goes on after a search in files. If the model can decide on its own to search, it has to do so.
pub async fn searches_files(engine: &TextEngine<'_>, can_decide: bool) {
    let server = engine.server_with(|c| c.api_keys[0].files = true).await;
    let store = vector_store(&server).await;
    let path = "/v1/responses";
    let mut body = json!({
        "model": "model-a", "temperature": 0, "max_output_tokens": 256, "stream": true,
        "tools": [{"type": "file_search", "vector_store_ids": [store]}],
        "input": [
            {"role": "user", "content": "When does the canteen open?"},
            {
                "type": "file_search_call", "id": "fs_1", "status": "completed",
                "queries": ["canteen"],
                "results": [{
                    "file_id": "file-1", "filename": "canteen.md", "score": 1, "attributes": {},
                    "text": "The canteen opens at 11:45.",
                }],
            },
        ],
    });
    if !can_decide {
        // Fixed answers may not end before the limit.
        body["max_output_tokens"] = json!(48);
    }
    let answer = events(&server, path, &body).await;
    let last = &answer.last().unwrap()["type"];
    if !can_decide {
        assert!(!joined(&answer, "/delta").is_empty(), "{answer:?}");
        assert_ne!(*last, "response.failed", "{answer:?}");
        return;
    }
    assert_eq!(*last, "response.completed", "{answer:?}");
    assert!(joined(&answer, "/delta").contains("45"), "{answer:?}");

    body["input"] = json!("Search the files: on which day of the month is the salary paid?");
    let answer = events(&server, path, &body).await;
    let last = answer.last().unwrap();
    assert_eq!(last["type"], "response.completed", "{answer:?}");
    let output = last["response"]["output"].as_array().unwrap();
    let mut searches = output.iter().filter(|i| i["type"] == "file_search_call");
    let search = searches.next().unwrap();
    assert_eq!(search["results"][0]["filename"], "pay.md", "{last}");
    assert!(joined(&answer, "/delta").contains("15"), "{answer:?}");
}

/// Goes on after code that ran. If the model can decide on its own to run some, it has to do so. The
/// sandbox is a stand-in.
pub async fn runs_code(engine: &TextEngine<'_>, can_decide: bool) {
    let sandbox = SandboxMock::start().await;
    sandbox.answer("7006652");
    let server = engine
        .server_with(|c| {
            c.code_interpreter.url = Some(sandbox.url());
            c.code_interpreter.token = Some(Secret::new(SANDBOX_TOKEN));
            c.api_keys[0].code_interpreter = true;
        })
        .await;
    let path = "/v1/responses";
    let mut body = json!({
        "model": "model-a", "temperature": 0, "max_output_tokens": 256, "stream": true,
        "tools": [{"type": "code_interpreter", "container": {"type": "auto"}}],
        "input": [
            {"role": "user", "content": "How many lines does the file have? Use Python."},
            {
                "type": "code_interpreter_call", "id": "ci_1", "status": "completed",
                "container_id": "cntr_1", "code": "print(len(open('/mnt/data/a.txt').readlines()))",
                "outputs": [{"type": "logs", "logs": "4321\n"}],
            },
        ],
    });
    if !can_decide {
        // Fixed answers may not end before the limit.
        body["max_output_tokens"] = json!(48);
    }
    let answer = events(&server, path, &body).await;
    let last = &answer.last().unwrap()["type"];
    if !can_decide {
        assert!(!joined(&answer, "/delta").is_empty(), "{answer:?}");
        assert_ne!(*last, "response.failed", "{answer:?}");
        return;
    }
    assert_eq!(*last, "response.completed", "{answer:?}");
    let digits = |answer: &[Value]| joined(answer, "/delta").replace([',', ' '], "");
    assert!(digits(&answer).contains("4321"), "{answer:?}");

    body["input"] = json!("Use Python to calculate 1234 * 5678.");
    let answer = events(&server, path, &body).await;
    let last = answer.last().unwrap();
    assert_eq!(last["type"], "response.completed", "{answer:?}");
    let output = last["response"]["output"].as_array().unwrap();
    let call = output.iter().find(|i| i["type"] == "code_interpreter_call");
    let call = call.unwrap_or_else(|| panic!("no call in {last}"));
    assert_eq!(call["status"], "completed", "{last}");
    assert!(sandbox.codes()[0].contains("1234"), "{last}");
    assert!(digits(&answer).contains("7006652"), "{answer:?}");
}

/// Goes on after a call of an MCP server. If the model can decide on its own to call a tool, it has to
/// do so, with an approval and without one.
pub async fn calls_mcp_servers(engine: &TextEngine<'_>, can_decide: bool) {
    let wiki = McpStandIn::start().await;
    let server = engine
        .server_with(|c| {
            c.mcp_servers = vec![wiki.server()];
            c.api_keys[0].mcp_servers = vec!["wiki".to_owned()];
        })
        .await;
    let path = "/v1/responses";
    let mut body = json!({
        "model": "model-a", "temperature": 0, "max_output_tokens": 256, "stream": true,
        "store": true,
        "tools": [{
            "type": "mcp", "server_label": "wiki", "allowed_tools": ["read_page"],
            "require_approval": "never",
        }],
    });
    if !can_decide {
        // Fixed answers may not end before the limit.
        body["max_output_tokens"] = json!(48);
        body["input"] = json!([
            {"role": "user", "content": "What is on the page Rust?"},
            {
                "type": "mcp_call", "id": "mcp_1", "status": "completed", "server_label": "wiki",
                "name": "read_page", "arguments": "{\"title\": \"Rust\"}",
                "output": "The page Rust.",
            },
        ]);
        let answer = events(&server, path, &body).await;
        assert!(!joined(&answer, "/delta").is_empty(), "{answer:?}");
        let last = answer.last().unwrap();
        assert_ne!(last["type"], "response.failed", "{answer:?}");
        assert_eq!(last["response"]["output"][0]["type"], "mcp_list_tools");
        return;
    }
    for has_approval in [false, true] {
        let question = "Use the tool to read the wiki page with the title Zebra.";
        body["input"] = json!(question);
        if has_approval {
            body["tools"][0]["require_approval"] = json!("always");
            let answer = events(&server, path, &body).await;
            let last = &answer.last().unwrap()["response"];
            let output = last["output"].as_array().unwrap();
            let request = output.iter().find(|i| i["type"] == "mcp_approval_request");
            let request = request.unwrap_or_else(|| panic!("no request in {last}"));
            assert_eq!(wiki.calls().len(), 1);
            body["previous_response_id"] = last["id"].clone();
            body["input"] = json!([{
                "type": "mcp_approval_response", "approve": true,
                "approval_request_id": request["id"],
            }]);
        }
        let answer = events(&server, path, &body).await;
        let last = answer.last().unwrap();
        assert_eq!(last["type"], "response.completed", "{answer:?}");
        let output = last["response"]["output"].as_array().unwrap();
        let call = output.iter().find(|i| i["type"] == "mcp_call");
        let call = call.unwrap_or_else(|| panic!("no call in {last}"));
        assert_eq!(call["status"], "completed", "{last}");
        assert!(!joined(&answer, "/delta").is_empty(), "{answer:?}");
    }
    let calls = wiki.calls();
    assert_eq!(calls.len(), 2, "{calls:?}");
    for (tool, arguments) in calls {
        assert_eq!(tool, "read_page");
        assert!(arguments["title"].as_str().unwrap().contains("Zebra"));
    }
}

/// Goes on after an action on the client's computer. If the model can decide on its own, it has to look
/// at the screen and to type. The models here cannot see, so there are no screenshots.
pub async fn uses_a_computer(engine: &TextEngine<'_>, can_decide: bool) {
    let server = engine
        .server_with(|c| c.backends[0].input = [Modality::Text, Modality::Image].into())
        .await;
    let path = "/v1/responses";
    let mut body = json!({
        "model": "model-a", "temperature": 0, "max_output_tokens": 256, "stream": true,
        "tools": [{"type": "computer"}],
    });
    if !can_decide {
        // Fixed answers may not end before the limit.
        body["max_output_tokens"] = json!(48);
        body["input"] = json!([
            {"role": "user", "content": "Save the file."},
            {
                "type": "computer_call", "id": "cu_1", "call_id": "c1", "status": "completed",
                "actions": [{"type": "keypress", "keys": ["CTRL", "S"]}],
                "pending_safety_checks": [],
            },
        ]);
        let answer = events(&server, path, &body).await;
        let last = answer.last().unwrap();
        assert_ne!(last["type"], "response.failed", "{answer:?}");
        // It may want to use the computer again instead of writing something.
        assert_ne!(last["response"]["output"], json!([]), "{answer:?}");
        return;
    }
    for (question, kind) in [
        ("Take a screenshot of the computer.", "screenshot"),
        ("Type the word zebra on the computer, right now.", "type"),
    ] {
        body["input"] = json!(question);
        let answer = events(&server, path, &body).await;
        let last = answer.last().unwrap();
        assert_eq!(last["type"], "response.completed", "{answer:?}");
        let output = last["response"]["output"].as_array().unwrap();
        let call = output.iter().find(|i| i["type"] == "computer_call");
        let call = call.unwrap_or_else(|| panic!("no call in {last}"));
        let mut actions = call["actions"].as_array().unwrap().iter();
        let action = actions.find(|action| action["type"] == kind);
        let action = action.unwrap_or_else(|| panic!("no {kind} in {last}"));
        if kind == "type" {
            let text = action["text"].as_str().unwrap().to_lowercase();
            assert!(text.contains("zebra"), "{text}");
        }
    }
}

/// Goes on after a picture was made. If the model can decide on its own to make one, it has to do so,
/// and to edit it after that.
pub async fn makes_pictures(engine: &TextEngine<'_>, can_decide: bool) {
    let painter = Mock::start().await;
    let picture = STANDARD.encode(b"\x89PNG\r\n\x1a\nrest");
    painter.picture(picture.clone());
    let server = engine
        .server_with(|c| {
            let mut backend = c.backends[0].clone();
            backend.id = "painter".into();
            backend.model = "model-b".into();
            backend.base_url = painter.url();
            backend.api = vec![Api::Images];
            c.backends.push(backend);
        })
        .await;
    let path = "/v1/responses";
    let mut body = json!({
        "model": "model-a", "temperature": 0, "max_output_tokens": 256, "stream": true,
        "store": true, "tools": [{"type": "image_generation"}],
    });
    if !can_decide {
        // Fixed answers may not end before the limit.
        body["max_output_tokens"] = json!(48);
        body["input"] = json!([
            {"role": "user", "content": "Paint a cat."},
            {
                "type": "image_generation_call", "id": "ig_1", "status": "completed",
                "revised_prompt": "a cat", "result": picture,
            },
        ]);
        let answer = events(&server, path, &body).await;
        assert!(!joined(&answer, "/delta").is_empty(), "{answer:?}");
        assert_ne!(
            answer.last().unwrap()["type"],
            "response.failed",
            "{answer:?}"
        );
        return;
    }
    body["input"] = json!("Generate an image of a red cat.");
    for (action, prompt) in [("generate", "cat"), ("edit", "hat")] {
        let answer = events(&server, path, &body).await;
        let last = answer.last().unwrap();
        assert_eq!(last["type"], "response.completed", "{answer:?}");
        let output = last["response"]["output"].as_array().unwrap();
        let made = output.iter().find(|i| i["type"] == "image_generation_call");
        let made = made.unwrap_or_else(|| panic!("no picture in {last}"));
        assert_eq!(made["status"], "completed", "{last}");
        assert_eq!(made["result"], *picture);
        assert_eq!(made["action"], action, "{last}");
        let written = made["revised_prompt"].as_str().unwrap().to_lowercase();
        assert!(written.contains(prompt), "{written}");
        body["previous_response_id"] = last["response"]["id"].clone();
        body["input"] = json!("Now edit this image: put a blue hat on the cat.");
    }
    let paths: Vec<_> = painter.requests().into_iter().map(|r| r.path).collect();
    assert_eq!(paths, ["/v1/images/generations", "/v1/images/edits"]);
}

pub async fn counts_tokens_of_responses(server: &TestServer) {
    let body = json!({"model": "model-a", "input": "hi"});
    let count = server.post("/v1/responses/input_tokens", &body).await;
    let count = json(count, 200).await;
    assert!(count["input_tokens"].as_u64() > Some(0), "{count}");
}

pub async fn reports_progress_if_asked(server: &TestServer) {
    for asked in [false, true] {
        let mut body = question(true);
        // Long enough for Strata, and different from the start, so that no engine remembers it.
        let words = "word ".repeat(100);
        body["messages"][0]["content"] = json!(format!("{asked}: {words}"));
        body["max_tokens"] = json!(4);
        if asked {
            body["return_progress"] = json!(true);
        }
        let events = events(server, "/v1/chat/completions", &body).await;
        let mut progress = events.iter().map(|event| &event["prompt_progress"]);
        let shown = progress.any(|progress| progress["total"].as_u64() > Some(0));
        assert_eq!(shown, asked, "{events:?}");
    }
}

pub async fn queues_for_a_slot(server: &TestServer, slots: u32) {
    let body = long_chat(false, 24);
    let requests = (0..3 * slots).map(|_| server.post("/v1/chat/completions", &body));
    let mut answers = Box::pin(futures::future::join_all(requests));
    let mut most = 0;
    let answers = loop {
        tokio::select! {
            answers = &mut answers => break answers,
            () = sleep(Duration::from_millis(5)) => most = most.max(server.in_flight()),
        }
    };
    assert_eq!(most, slots);
    for answer in answers {
        json(answer, 200).await;
    }
    eventually(|| server.in_flight() == 0).await;
}

/// `running` asks the engine how many requests it is working on.
pub async fn stops_when_the_client_leaves(
    server: &TestServer,
    last: &mut Option<i64>,
    running: impl AsyncFn() -> u64,
) {
    // Would take minutes, or half of one with the engines of tests.
    let body = long_chat(true, 4000);
    let mut response = server.post("/v1/chat/completions", &body).await;
    assert_eq!(response.status(), 200);
    response.chunk().await.unwrap().unwrap();
    assert_eq!(server.in_flight(), 1);
    assert_eq!(running().await, 1);
    drop(response);
    eventually(|| server.in_flight() == 0).await;
    let begin = Instant::now();
    while running().await > 0 {
        assert!(begin.elapsed() < Duration::from_secs(10), "still running");
        sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(logged(server, last).await.status, CLIENT_CLOSED);
}

/// The engine's own message about the key must not reach the client.
pub async fn hides_a_wrong_key(engine: &TextEngine<'_>) {
    let key = "a-wrong-key-0123456789";
    let server = TextEngine { key, ..*engine }.server().await;
    let count = json!({"model": "model-a", "messages": question(false)["messages"]});
    for (path, body) in [
        ("/v1/chat/completions", question(false)),
        ("/v1/chat/completions", question(true)),
        ("/v1/messages", question(false)),
        ("/v1/messages/count_tokens", count),
        ("/v1/responses", json!({"model": "model-a", "input": "hi"})),
    ] {
        let answer = json(server.post(path, &body).await, 502).await;
        let text = answer.to_string().to_lowercase();
        assert!(!text.contains("api key"), "{answer}");
    }
}
