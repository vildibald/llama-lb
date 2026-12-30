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
    e2e::{json, logged, print_log, ready, step},
    text_e2e::{
        TextEngine, answers_messages, answers_responses, calls_mcp_servers, chats, check_numbers,
        completes_texts, counts_tokens_of_responses, events, hides_a_wrong_key, is_healthy, joined,
        makes_pictures, question, queues_for_a_slot, reads_files, reports_progress_if_asked,
        runs_code, searches_files, searches_the_web, stops_when_the_client_leaves, uses_a_computer,
        vector_store,
    },
};
use crate::{
    auth::api_key,
    config::{Api, Engine},
};

const IMAGE: &str = "llama-lb-e2e-llamacpp";
const PORT: u16 = 8080;
const MODEL: &str = "gemma-4-e2b";
const SLOTS: u32 = 2;
const EMBEDDING_MODEL: &str = "embeddinggemma-300m";

/// The size of its vectors.
const EMBEDDING_SIZE: usize = 768;

/// A second engine, only for vectors.
async fn start_embeddings(key: &str) -> ContainerAsync<GenericImage> {
    let container = GenericImage::new(IMAGE, "latest")
        .with_exposed_port(PORT.tcp())
        .with_wait_for(WaitFor::Nothing)
        .with_cmd([
            "--model",
            "/models/embeddinggemma-300m.gguf",
            "--alias",
            EMBEDDING_MODEL,
            "--host",
            "0.0.0.0",
            "--api-key",
            key,
            "--embeddings",
            "--ubatch-size",
            "2048",
        ])
        .with_log_consumer(print_log);
    container
        .start()
        .await
        .expect("run `make test-e2e-llamacpp`")
}

/// Texts of the same meaning are closer to each other, also in different languages.
async fn makes_embeddings(server: &TestServer, last: &mut Option<i64>) {
    let body = json!({"model": "model-a", "input": [
        "The cat sleeps on the sofa.",
        "Mačka spí na gauči.",
        "Interest rates rose again last year.",
    ]});
    let answer = json(server.post("/v1/embeddings", &body).await, 200).await;
    let vectors: Vec<Vec<f64>> = answer["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| serde_json::from_value(item["embedding"].clone()).unwrap())
        .collect();
    assert_eq!(vectors.len(), 3);
    assert!(vectors.iter().all(|vector| vector.len() == EMBEDDING_SIZE));
    // They are of length one.
    let likeness = |a: &[f64], b: &[f64]| a.iter().zip(b).map(|(a, b)| a * b).sum::<f64>();
    let same = likeness(&vectors[0], &vectors[1]);
    let other = likeness(&vectors[0], &vectors[2]);
    assert!(same > other + 0.2, "{same} and {other}");

    let entry = logged(server, last).await;
    assert_eq!(
        (entry.status, entry.client_api.as_str()),
        (200, "embeddings")
    );
    assert!(entry.prompt_tokens.is_some_and(|n| n > 10), "{entry:?}");
}

/// Finds a text by what it means, in another language.
async fn searches_by_meaning(engine: &TextEngine<'_>) {
    let server = engine
        .server_with(|c| {
            c.backends[0].api = vec![Api::Embeddings];
            c.api_keys[0].files = true;
            c.file_search.embedding_model = Some("model-a".to_owned());
            c.file_search.query_prefix = "task: search result | query: ".to_owned();
            c.file_search.document_prefix = "title: none | text: ".to_owned();
        })
        .await;
    let store = vector_store(&server).await;
    let path = format!("/v1/vector_stores/{}/search", store.as_str().unwrap());
    let body = json!({"query": "Kedy dostanem výplatu?"});
    let end = Instant::now() + Duration::from_secs(30);
    loop {
        // No word is the same, so there is nothing until the vectors are made.
        let page = json(server.post(&path, &body).await, 200).await;
        let found = page["data"].as_array().unwrap();
        if found.len() == 2 {
            assert_eq!(found[0]["filename"], "pay.md", "{page}");
            return;
        }
        assert!(Instant::now() < end, "{page}");
        sleep(Duration::from_millis(100)).await;
    }
}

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

/// A tool call and its result, streamed, with the reasoning before it.
async fn calls_a_tool_in_responses(server: &TestServer) {
    let path = "/v1/responses";
    let mut body = json!({
        "model": "model-a", "input": "What is the weather in Paris?", "temperature": 0,
        "instructions": "Use the tools.", "max_output_tokens": 512, "store": true, "stream": true,
        "chat_template_kwargs": {"enable_thinking": true},
        "tools": [{
            "type": "function", "name": "get_weather", "strict": false,
            "description": "The current weather in a city",
            "parameters": {
                "type": "object", "properties": {"city": {"type": "string"}}, "required": ["city"],
            },
        }],
    });
    let first = events(server, path, &body).await;
    let response = &first.last().unwrap()["response"];
    let output = response["output"].as_array().unwrap();
    assert_eq!(output[0]["type"], "reasoning", "{response}");
    let call = output.last().unwrap();
    assert_eq!(call["name"], "get_weather", "{response}");
    let arguments: Value = serde_json::from_str(call["arguments"].as_str().unwrap()).unwrap();
    assert_eq!(arguments["city"], "Paris", "{response}");

    body["previous_response_id"] = response["id"].clone();
    body["input"] = json!([{
        "type": "function_call_output", "call_id": call["call_id"], "output": "17 degrees",
    }]);
    let second = events(server, path, &body).await;
    let text = joined(&second, "/delta");
    assert!(text.contains("17"), "{second:?}");
}

/// A custom tool, which the engine sees as a function.
async fn calls_a_custom_tool(server: &TestServer) {
    let body = json!({
        "model": "model-a", "input": "Run the command: ls", "temperature": 0, "stream": true,
        "instructions": "Use the tools.", "max_output_tokens": 128,
        "tools": [{"type": "namespace", "name": "system", "description": "System", "tools": [
            {"type": "custom", "name": "shell", "description": "Runs a shell command"},
        ]}],
    });
    let events = events(server, "/v1/responses", &body).await;
    let response = &events.last().unwrap()["response"];
    let output = response["output"].as_array().unwrap();
    let call = output.last().unwrap();
    assert_eq!(call["type"], "custom_tool_call", "{response}");
    assert_eq!(call["namespace"], "system", "{response}");
    assert_eq!(call["name"], "shell", "{response}");
    assert_eq!(call["input"], "ls", "{response}");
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
    let (container, embeddings) = tokio::join!(start(&key), start_embeddings(&key));
    let url = ready(&container, PORT, "/health", &key).await;
    let engine = TextEngine {
        engine: Engine::LlamaCpp,
        url: &url,
        key: &key,
        model: MODEL,
        slots: SLOTS,
        has_responses: true,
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
    step!(
        "responses",
        answers_responses(&server, &mut last, "Zelda", false)
    );
    step!(
        "a client that leaves",
        stops_when_the_client_leaves(&server, &mut last, async || busy_slots(&engine).await)
    );
    // From here on, the steps do not look at the log.
    step!("tokens of a response", counts_tokens_of_responses(&server));
    step!("a tool call", calls_a_tool(&server));
    step!("prompt progress", reports_progress_if_asked(&server));
    step!("waiting for a slot", queues_for_a_slot(&server, SLOTS));
    // The same engine as if it had no Responses API.
    let emulated = TextEngine {
        has_responses: false,
        ..engine
    };
    let server = emulated.server().await;
    let mut last = None;
    step!(
        "responses made of chats",
        answers_responses(&server, &mut last, "Zelda", true)
    );
    step!(
        "a tool call made of chats",
        calls_a_tool_in_responses(&server)
    );
    step!("a custom tool made of chats", calls_a_custom_tool(&server));
    step!("a web search", searches_the_web(&engine, true));
    step!("a file search", searches_files(&engine, true));
    step!("code in a sandbox", runs_code(&engine, true));
    step!("a file", reads_files(&engine, "marmalade"));
    step!("a tool of an MCP server", calls_mcp_servers(&engine, true));
    step!("a computer", uses_a_computer(&engine, true));
    step!("a picture", makes_pictures(&engine, true));
    step!("a wrong key", hides_a_wrong_key(&engine));

    let url = ready(&embeddings, PORT, "/health", &key).await;
    let engine = TextEngine {
        url: &url,
        model: EMBEDDING_MODEL,
        ..engine
    };
    let server = engine
        .server_with(|c| c.backends[0].api = vec![Api::Embeddings])
        .await;
    step!("embeddings", makes_embeddings(&server, &mut None));
    step!("a search by meaning", searches_by_meaning(&engine));
}
