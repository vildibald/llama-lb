//! An end-to-end test with the real server of `QEngine`, started by `make test-e2e-qengine`.
//! `e2e/qengine` has its image.
//!
//! `QEngine` needs a GPU, so the server runs with the mock engine of its own tests, whose answers are fixed.

use testcontainers::{
    ContainerAsync, GenericImage, ImageExt,
    core::{IntoContainerPort, WaitFor},
    runners::AsyncRunner,
};

use super::{
    TestServer,
    e2e::{json, print_log, ready, step},
    text_e2e::{
        TextEngine, answers_messages, answers_responses, calls_mcp_servers, chats, is_healthy,
        makes_pictures, queues_for_a_slot, reads_files, runs_code, searches_files,
        searches_the_web, stops_when_the_client_leaves, uses_a_computer,
    },
};
use crate::config::Engine;

const IMAGE: &str = "llama-lb-e2e-qengine";
const PORT: u16 = 8080;
const METRICS_PORT: u16 = 9393;
const MODEL: &str = "qwen4-35b-a3b-qengine";
const SLOTS: u32 = 1;
/// How many answers are short: those to the chats, messages and responses, two each, which come first.
const SHORT_ANSWERS: u32 = 6;
/// `QEngine` checks none, so llama-lb may send any.
const KEY: &str = "unused";

async fn start() -> ContainerAsync<GenericImage> {
    let container = GenericImage::new(IMAGE, "latest")
        .with_exposed_port(PORT.tcp())
        .with_exposed_port(METRICS_PORT.tcp())
        .with_wait_for(WaitFor::Nothing)
        .with_cmd([SHORT_ANSWERS.to_string()])
        .with_log_consumer(print_log);
    container
        .start()
        .await
        .expect("run `make test-e2e-qengine`")
}

/// The number of requests the server is working on.
async fn running(stats: &str) -> u64 {
    let stats = json(reqwest::get(stats).await.unwrap(), 200).await;
    stats["jobs"].as_array().unwrap().len() as u64
}

/// `QEngine` has no such endpoint, so llama-lb must not send it there.
async fn has_no_completions(server: &TestServer) {
    let body = serde_json::json!({"model": "model-a", "prompt": "hi", "max_tokens": 4});
    let answer = server.post("/v1/completions", &body).await;
    let status = answer.status();
    let text = answer.text().await.unwrap();
    assert_ne!(status, 200, "{text}");
    // Its own answer to an unknown path.
    assert!(!text.contains("Not Found"), "{text}");
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs Docker: make test-e2e-qengine"]
async fn qengine_e2e() {
    let container = start().await;
    let url = ready(&container, PORT, "/health", KEY).await;
    let metrics = container.get_host_port_ipv4(METRICS_PORT).await.unwrap();
    let stats = format!("http://127.0.0.1:{metrics}/api/stats");
    let engine = TextEngine {
        engine: Engine::QEngine,
        url: &url,
        key: KEY,
        model: MODEL,
        slots: SLOTS,
        has_responses: false,
    };
    let server = engine.server().await;
    let mut last = None;
    step!("health and models", is_healthy(&server));
    step!("chats", chats(&server, &mut last, "ok"));
    step!("messages", answers_messages(&server, &mut last, "ok", true));
    // It has no Responses API.
    step!(
        "responses",
        answers_responses(&server, &mut last, "ok", true)
    );
    step!(
        "a client that leaves",
        stops_when_the_client_leaves(&server, &mut last, async || running(&stats).await)
    );
    // From here on, the steps do not look at the log.
    step!("a web search", searches_the_web(&engine, false));
    step!("a file search", searches_files(&engine, false));
    step!("code in a sandbox", runs_code(&engine, false));
    step!("a file", reads_files(&engine, ""));
    step!("a tool of an MCP server", calls_mcp_servers(&engine, false));
    step!("a computer", uses_a_computer(&engine, false));
    step!("a picture", makes_pictures(&engine, false));
    step!("waiting for a slot", queues_for_a_slot(&server, SLOTS));
    step!("no completions", has_no_completions(&server));
}
