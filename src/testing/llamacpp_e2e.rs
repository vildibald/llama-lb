//! An end-to-end test with the real llama.cpp, started by `make test-e2e-llamacpp`. `e2e/llamacpp`
//! has its image, with a small model.
//!
//! The model may word its answers in any way, so mostly their structure is checked.

use std::time::Duration;

use serde_json::{Value, json};
use testcontainers::{
    ContainerAsync, GenericImage, ImageExt,
    core::{IntoContainerPort, WaitFor},
    runners::AsyncRunner,
};
use tokio::time::{Instant, sleep};

use super::{
    TestServer,
    e2e::{json, print_log, ready, step},
    eventually,
};
use crate::{
    auth::api_key,
    config::{Api, Engine, Secret},
    db::{LogEntry, LogFilter},
    health,
};

const IMAGE: &str = "llama-lb-e2e-llamacpp";
const PORT: u16 = 8080;
const MODEL: &str = "gemma-4-e2b";
const SLOTS: u32 = 2;
/// The status of a request whose client has gone.
const CLIENT_CLOSED: i64 = 499;

async fn start(key: &str) -> ContainerAsync<GenericImage> {
    let slots = SLOTS.to_string();
    let container = GenericImage::new(IMAGE, "latest")
        .with_exposed_port(PORT.tcp())
        .with_wait_for(WaitFor::Nothing)
        .with_cmd([
            "--model",
            "/models/gemma-4-e2b.gguf",
            "--alias",
            MODEL,
            "--host",
            "0.0.0.0",
            "--api-key",
            key,
            "--parallel",
            &slots,
            "--ctx-size",
            "8192",
            // Short answers. A request can still ask for it.
            "--reasoning",
            "off",
        ])
        .with_log_consumer(print_log);
    container
        .start()
        .await
        .expect("run `make test-e2e-llamacpp`")
}

/// llama-lb with llama.cpp as the only backend, of model-a.
async fn server(url: &str, key: &str) -> TestServer {
    TestServer::start(|c| {
        c.routing.model_fallback = false;
        c.routing.openrouter_fallback = false;
        c.routing.queue_wait_ms = 120_000;
        c.backends.truncate(1);
        let backend = &mut c.backends[0];
        url.clone_into(&mut backend.base_url);
        backend.engine = Engine::LlamaCpp;
        backend.api = vec![Api::OpenAi, Api::Anthropic, Api::Responses];
        backend.slots = SLOTS;
        backend.upstream_model = Some(MODEL.into());
        backend.api_key = Some(Secret::new(key));
    })
    .await
}

/// A question with a predictable answer, in the format of chats and messages.
fn question(stream: bool) -> Value {
    json!({
        "model": "model-a", "stream": stream, "temperature": 0, "seed": 1, "max_tokens": 16,
        "messages": [{"role": "user", "content": "What is the capital of France?"}],
    })
}

/// The events of a stream, without the `[DONE]` of the OpenAI format.
async fn events(server: &TestServer, path: &str, body: &Value) -> Vec<Value> {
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
fn joined(events: &[Value], pointer: &str) -> String {
    let texts = events.iter().filter_map(|event| event.pointer(pointer));
    texts.filter_map(Value::as_str).collect()
}

/// Waits for the log entry of the only request since the last call.
async fn logged(server: &TestServer, last: &mut Option<i64>) -> LogEntry {
    let filter = LogFilter {
        after: *last,
        ..LogFilter::default()
    };
    let begin = Instant::now();
    loop {
        let mut entries = server.app.db.requests(&filter, 10).await.unwrap();
        assert!(entries.len() < 2, "{entries:?}");
        if let Some(entry) = entries.pop() {
            *last = Some(entry.id);
            return entry;
        }
        assert!(begin.elapsed() < Duration::from_secs(10), "not logged");
        sleep(Duration::from_millis(50)).await;
    }
}

/// llama.cpp reports its token counts in all formats, and the speeds in most.
fn check_numbers(entry: &LogEntry, has_speeds: bool) {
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

async fn is_healthy(server: &TestServer) {
    let snapshot = server.app.live.snapshot();
    for (backend, pool) in snapshot.backends() {
        health::check(&server.app, backend, pool).await;
        assert!(!pool.health.is_down());
    }
    let models = json(server.get("/v1/models").await, 200).await;
    let mut models = models["data"].as_array().unwrap().iter();
    assert!(models.any(|model| model["id"] == "model-a"));
}

async fn chats(server: &TestServer, last: &mut Option<i64>) {
    let path = "/v1/chat/completions";
    let answer = json(server.post(path, &question(false)).await, 200).await;
    let text = answer["choices"][0]["message"]["content"].as_str().unwrap();
    assert!(text.contains("Paris"), "{answer}");
    check_numbers(&logged(server, last).await, true);

    let events = events(server, path, &question(true)).await;
    let text = joined(&events, "/choices/0/delta/content");
    assert!(text.contains("Paris"), "{events:?}");
    check_numbers(&logged(server, last).await, true);
}

async fn streams_its_reasoning(server: &TestServer, last: &mut Option<i64>) {
    let mut body = question(true);
    body["chat_template_kwargs"] = json!({"enable_thinking": true});
    let events = events(server, "/v1/chat/completions", &body).await;
    let text = joined(&events, "/choices/0/delta/reasoning_content");
    assert!(!text.is_empty(), "{events:?}");
    check_numbers(&logged(server, last).await, true);
}

async fn completes_texts(server: &TestServer, last: &mut Option<i64>) {
    let path = "/v1/completions";
    let mut body = json!({
        "model": "model-a", "prompt": "The capital of France is", "temperature": 0,
        "max_tokens": 6,
    });
    let answer = json(server.post(path, &body).await, 200).await;
    let text = answer["choices"][0]["text"].as_str().unwrap();
    assert!(text.contains("Paris"), "{answer}");
    check_numbers(&logged(server, last).await, true);

    body["stream"] = json!(true);
    let events = events(server, path, &body).await;
    let text = joined(&events, "/choices/0/text");
    assert!(text.contains("Paris"), "{events:?}");
    check_numbers(&logged(server, last).await, true);
}

async fn answers_messages(server: &TestServer, last: &mut Option<i64>) {
    let path = "/v1/messages";
    let answer = json(server.post(path, &question(false)).await, 200).await;
    let text = answer["content"][0]["text"].as_str().unwrap();
    assert!(text.contains("Paris"), "{answer}");
    let entry = logged(server, last).await;
    check_numbers(&entry, true);

    let events = events(server, path, &question(true)).await;
    let text = joined(&events, "/delta/text");
    assert!(text.contains("Paris"), "{events:?}");
    assert_eq!(events.last().unwrap()["type"], "message_stop");
    check_numbers(&logged(server, last).await, true);

    let body = json!({"model": "model-a", "messages": question(false)["messages"]});
    let count = server.post("/v1/messages/count_tokens", &body).await;
    let count = json(count, 200).await;
    assert_eq!(count["input_tokens"].as_i64(), entry.prompt_tokens);
}

/// llama.cpp stores no responses, so llama-lb has to send the history.
async fn answers_responses(server: &TestServer, last: &mut Option<i64>) {
    let path = "/v1/responses";
    let mut body = json!({
        "model": "model-a", "input": "My name is Zelda. Say hello.", "temperature": 0,
        "max_output_tokens": 48, "store": true,
    });
    let answer = json(server.post(path, &body).await, 200).await;
    assert_eq!(answer["status"], "completed", "{answer}");
    check_numbers(&logged(server, last).await, false);

    body["previous_response_id"] = answer["id"].clone();
    body["input"] = json!("What is my name?");
    body["stream"] = json!(true);
    let events = events(server, path, &body).await;
    assert!(joined(&events, "/delta").contains("Zelda"), "{events:?}");
    assert_eq!(events.last().unwrap()["type"], "response.completed");
    check_numbers(&logged(server, last).await, true);

    let body = json!({"model": "model-a", "input": "hi"});
    let count = server.post("/v1/responses/input_tokens", &body).await;
    let count = json(count, 200).await;
    assert!(count["input_tokens"].as_u64() > Some(0), "{count}");
}

/// Also with a result that does not name its function, which llama-lb adds.
async fn calls_a_tool(server: &TestServer) {
    let path = "/v1/chat/completions";
    let mut body = question(false);
    body["max_tokens"] = json!(64);
    body["messages"][0]["content"] = json!("What is the weather in Paris?");
    body["tools"] = json!([{"type": "function", "function": {
        "name": "get_weather",
        "description": "The current weather in a city",
        "parameters": {
            "type": "object", "properties": {"city": {"type": "string"}}, "required": ["city"],
        },
    }}]);
    let answer = json(server.post(path, &body).await, 200).await;
    let message = &answer["choices"][0]["message"];
    let call = &message["tool_calls"][0];
    assert_eq!(call["function"]["name"], "get_weather", "{answer}");
    let arguments = call["function"]["arguments"].as_str().unwrap();
    let arguments: Value = serde_json::from_str(arguments).unwrap();
    assert_eq!(arguments["city"], "Paris", "{answer}");

    let result = json!({"role": "tool", "tool_call_id": call["id"], "content": "17 degrees"});
    let messages = body["messages"].as_array_mut().unwrap();
    messages.extend([message.clone(), result]);
    let answer = json(server.post(path, &body).await, 200).await;
    let text = answer["choices"][0]["message"]["content"].as_str().unwrap();
    assert!(text.contains("17"), "{answer}");
}

async fn reports_progress_if_asked(server: &TestServer) {
    for asked in [false, true] {
        let mut body = question(true);
        if asked {
            body["return_progress"] = json!(true);
        }
        let events = events(server, "/v1/chat/completions", &body).await;
        let mut progress = events.iter().map(|event| &event["prompt_progress"]);
        let shown = progress.any(|progress| progress["total"].as_u64() > Some(0));
        assert_eq!(shown, asked, "{events:?}");
    }
}

/// The slots in which the engine is working.
async fn busy_slots(url: &str, key: &str) -> usize {
    let request = reqwest::Client::new().get(format!("{url}/slots"));
    let slots = json(request.bearer_auth(key).send().await.unwrap(), 200).await;
    let slots = slots.as_array().unwrap();
    assert_eq!(slots.len(), SLOTS as usize);
    let busy = slots.iter().filter(|slot| slot["is_processing"] == true);
    busy.count()
}

async fn queues_for_a_slot(server: &TestServer) {
    let mut body = question(false);
    body["max_tokens"] = json!(24);
    body["ignore_eos"] = json!(true);
    let requests = (0..3 * SLOTS).map(|_| server.post("/v1/chat/completions", &body));
    let mut answers = Box::pin(futures::future::join_all(requests));
    let mut most = 0;
    let answers = loop {
        tokio::select! {
            answers = &mut answers => break answers,
            () = sleep(Duration::from_millis(5)) => most = most.max(server.in_flight()),
        }
    };
    assert_eq!(most, SLOTS);
    for answer in answers {
        json(answer, 200).await;
    }
    eventually(|| server.in_flight() == 0).await;
}

async fn stops_when_the_client_leaves(
    server: &TestServer,
    (url, key): (&str, &str),
    last: &mut Option<i64>,
) {
    let mut body = question(true);
    // Would take minutes.
    body["max_tokens"] = json!(4000);
    body["ignore_eos"] = json!(true);
    let mut response = server.post("/v1/chat/completions", &body).await;
    assert_eq!(response.status(), 200);
    response.chunk().await.unwrap().unwrap();
    assert_eq!(server.in_flight(), 1);
    assert_eq!(busy_slots(url, key).await, 1);
    drop(response);
    eventually(|| server.in_flight() == 0).await;
    let begin = Instant::now();
    while busy_slots(url, key).await > 0 {
        assert!(begin.elapsed() < Duration::from_secs(10), "still running");
        sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(logged(server, last).await.status, CLIENT_CLOSED);
}

async fn hides_a_wrong_key(url: &str) {
    let wrong = "a-wrong-key-0123456789";
    let server = server(url, wrong).await;
    let count = json!({"model": "model-a", "messages": question(false)["messages"]});
    for (path, body) in [
        ("/v1/chat/completions", question(false)),
        ("/v1/chat/completions", question(true)),
        ("/v1/messages", question(false)),
        ("/v1/messages/count_tokens", count),
        ("/v1/responses", json!({"model": "model-a", "input": "hi"})),
    ] {
        let answer = json(server.post(path, &body).await, 502).await;
        assert!(!answer.to_string().contains("API"), "{answer}");
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs Docker and gigabytes for a model: make test-e2e-llamacpp"]
async fn llamacpp_e2e() {
    let key = api_key::generate();
    let container = start(&key).await;
    let url = ready(&container, PORT, &key).await;
    let server = server(&url, &key).await;
    let mut last = None;
    step!("health and models", is_healthy(&server));
    step!("chats", chats(&server, &mut last));
    step!("reasoning", streams_its_reasoning(&server, &mut last));
    step!("completions", completes_texts(&server, &mut last));
    step!("messages", answers_messages(&server, &mut last));
    step!("responses", answers_responses(&server, &mut last));
    step!(
        "a client that leaves",
        stops_when_the_client_leaves(&server, (&url, &key), &mut last)
    );
    // From here on, the steps do not look at the log.
    step!("a tool call", calls_a_tool(&server));
    step!("prompt progress", reports_progress_if_asked(&server));
    step!("waiting for a slot", queues_for_a_slot(&server));
    step!("a wrong key", hides_a_wrong_key(&url));
}
