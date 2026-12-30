//! An end-to-end test with the real server of Basalt, started by `make test-e2e-basalt`. `e2e/basalt` has its
//! image.
//!
//! Basalt needs an NVIDIA Blackwell GPU, so the server runs with the engine of its own tests, whose answers are fixed.

use testcontainers::{
    ContainerAsync, GenericImage, ImageExt,
    core::{IntoContainerPort, WaitFor},
    runners::AsyncRunner,
};

use super::{
    TestServer,
    e2e::{json, print_log, ready, step},
    text_e2e::{
        TextEngine, answers_messages, answers_responses, calls_mcp_servers, chats, completes_texts,
        hides_a_wrong_key, is_healthy, is_up, makes_pictures, queues_for_a_slot, reads_files,
        reports_progress_if_asked, runs_code, searches_files, searches_the_web,
        stops_when_the_client_leaves, uses_a_computer,
    },
};
use crate::{auth::api_key, config::Engine};

const IMAGE: &str = "llama-lb-e2e-basalt";
const PORT: u16 = 8080;
const MODEL: &str = "basalt";
const SLOTS: u32 = 2;

async fn start(key: &str) -> ContainerAsync<GenericImage> {
    let container = GenericImage::new(IMAGE, "latest")
        .with_exposed_port(PORT.tcp())
        .with_wait_for(WaitFor::Nothing)
        .with_cmd([key, &SLOTS.to_string()])
        .with_log_consumer(print_log);
    container.start().await.expect("run `make test-e2e-basalt`")
}

/// The number of requests the server is working on.
async fn running(engine: &TextEngine<'_>) -> u64 {
    let status = json(engine.get("/v1/status").await, 200).await;
    status
        .pointer("/concurrency/running")
        .unwrap()
        .as_u64()
        .unwrap()
}

/// Without a model in memory, the server still answers, but the backend counts as down.
async fn is_down_without_a_model(engine: &TextEngine<'_>, server: &TestServer) {
    engine.control("/v1/unload").await;
    assert!(!is_up(server).await);
    engine.control("/v1/load").await;
    assert!(is_up(server).await);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs Docker: make test-e2e-basalt"]
async fn basalt_e2e() {
    let key = api_key::generate();
    let container = start(&key).await;
    let url = ready(&container, PORT, "/health", &key).await;
    let engine = TextEngine {
        engine: Engine::Basalt,
        url: &url,
        key: &key,
        model: MODEL,
        slots: SLOTS,
        has_responses: true,
    };
    let server = engine.server().await;
    let mut last = None;
    step!("health and models", is_healthy(&server));
    step!("chats", chats(&server, &mut last, "ok"));
    step!(
        "completions",
        completes_texts(&server, &mut last, "ok", false)
    );
    step!("messages", answers_messages(&server, &mut last, "ok", true));
    step!(
        "responses",
        answers_responses(&server, &mut last, "ok", false)
    );
    step!(
        "a client that leaves",
        stops_when_the_client_leaves(&server, &mut last, async || running(&engine).await)
    );
    // From here on, the steps do not look at the log.
    step!("a web search", searches_the_web(&engine, false));
    step!("a file search", searches_files(&engine, false));
    step!("code in a sandbox", runs_code(&engine, false));
    step!("a file", reads_files(&engine, ""));
    step!("a tool of an MCP server", calls_mcp_servers(&engine, false));
    step!("a computer", uses_a_computer(&engine, false));
    step!("a picture", makes_pictures(&engine, false));
    step!("prompt progress", reports_progress_if_asked(&server));
    step!("waiting for a slot", queues_for_a_slot(&server, SLOTS));
    step!(
        "an unloaded model",
        is_down_without_a_model(&engine, &server)
    );
    step!("a wrong key", hides_a_wrong_key(&engine));
}
