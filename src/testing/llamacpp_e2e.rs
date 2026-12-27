//! An end-to-end test with the real llama.cpp, started by `make test-e2e-llamacpp`. `e2e/llamacpp`
//! has its image, with a small model.
//!
//! The model may word its answers in any way, so mostly their structure is checked.

use serde_json::{Value, json};
use testcontainers::{
    ContainerAsync, GenericImage, ImageExt,
    core::{IntoContainerPort, WaitFor},
    runners::AsyncRunner,
};

use super::{
    TestServer,
    e2e::{json, logged, print_log, ready, step},
    text_e2e::{
        TextEngine, answers_messages, answers_responses, chats, check_numbers, completes_texts,
        counts_tokens_of_responses, events, hides_a_wrong_key, is_healthy, joined, question,
        queues_for_a_slot, reports_progress_if_asked, stops_when_the_client_leaves,
    },
};
use crate::{auth::api_key, config::Engine};

const IMAGE: &str = "llama-lb-e2e-llamacpp";
const PORT: u16 = 8080;
const MODEL: &str = "gemma-4-e2b";
const SLOTS: u32 = 2;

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

async fn streams_its_reasoning(server: &TestServer, last: &mut Option<i64>) {
    let mut body = question(true);
    body["chat_template_kwargs"] = json!({"enable_thinking": true});
    let events = events(server, "/v1/chat/completions", &body).await;
    let text = joined(&events, "/choices/0/delta/reasoning_content");
    assert!(!text.is_empty(), "{events:?}");
    check_numbers(&logged(server, last).await, true);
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

/// The number of slots in which the engine is working.
async fn busy_slots(engine: &TextEngine<'_>) -> u64 {
    let slots = json(engine.get("/slots").await, 200).await;
    let slots = slots.as_array().unwrap();
    assert_eq!(slots.len(), SLOTS as usize);
    let busy = slots.iter().filter(|slot| slot["is_processing"] == true);
    busy.count() as u64
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs Docker and gigabytes for a model: make test-e2e-llamacpp"]
async fn llamacpp_e2e() {
    let key = api_key::generate();
    let container = start(&key).await;
    let url = ready(&container, PORT, "/health", &key).await;
    let engine = TextEngine {
        engine: Engine::LlamaCpp,
        url: &url,
        key: &key,
        model: MODEL,
        slots: SLOTS,
    };
    let server = engine.server().await;
    let mut last = None;
    step!("health and models", is_healthy(&server));
    step!("chats", chats(&server, &mut last, "Paris"));
    step!("reasoning", streams_its_reasoning(&server, &mut last));
    step!(
        "completions",
        completes_texts(&server, &mut last, "Paris", true)
    );
    step!(
        "messages",
        answers_messages(&server, &mut last, "Paris", true)
    );
    step!("responses", answers_responses(&server, &mut last, "Zelda"));
    step!(
        "a client that leaves",
        stops_when_the_client_leaves(&server, &mut last, async || busy_slots(&engine).await)
    );
    // From here on, the steps do not look at the log.
    step!("tokens of a response", counts_tokens_of_responses(&server));
    step!("a tool call", calls_a_tool(&server));
    step!("prompt progress", reports_progress_if_asked(&server));
    step!("waiting for a slot", queues_for_a_slot(&server, SLOTS));
    step!("a wrong key", hides_a_wrong_key(&engine));
}
