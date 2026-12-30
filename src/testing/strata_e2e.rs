//! An end-to-end test with the real server of Strata, started by `make test-e2e-strata`. `e2e/strata` has its
//! image.
//!
//! Strata needs a GPU, so the server runs with the engine of its own tests, whose answers are fixed.

use serde_json::json;
use testcontainers::{
    ContainerAsync, GenericImage, ImageExt,
    core::{IntoContainerPort, WaitFor},
    runners::AsyncRunner,
};

use super::{
    TestServer,
    e2e::{json, print_log, ready, step},
    text_e2e::{
        TextEngine, answers_messages, answers_responses, calls_mcp_servers, chats,
        hides_a_wrong_key, is_healthy, is_up, makes_pictures, question, queues_for_a_slot,
        reads_files, reports_progress_if_asked, runs_code, searches_files, searches_the_web,
        stops_when_the_client_leaves, uses_a_computer,
    },
};
use crate::{auth::api_key, config::Engine};

const IMAGE: &str = "llama-lb-e2e-strata";
const PORT: u16 = 8080;
const MODEL: &str = "strata";
const SLOTS: u32 = 1;
/// How many answers are short: those to the chats, messages and responses, two each, which come first.
const SHORT_ANSWERS: u32 = 6;

async fn start(key: &str) -> ContainerAsync<GenericImage> {
    let container = GenericImage::new(IMAGE, "latest")
        .with_exposed_port(PORT.tcp())
        .with_wait_for(WaitFor::Nothing)
        .with_cmd([key, &SHORT_ANSWERS.to_string()])
        .with_log_consumer(print_log);
    container.start().await.expect("run `make test-e2e-strata`")
}

/// The number of requests the server is working on.
async fn running(engine: &TextEngine<'_>) -> u64 {
    let status = json(engine.get("/v1/status").await, 200).await;
    status
        .pointer("/activity/in_flight")
        .unwrap()
        .as_u64()
        .unwrap()
}

/// Strata loads the model again for the next request, so the backend has to stay up.
async fn loads_its_model_again(engine: &TextEngine<'_>, server: &TestServer) {
    engine.control("/v1/unload").await;
    let health = json(engine.get("/health").await, 200).await;
    assert_eq!(health["loaded"], false, "{health}");
    assert!(is_up(server).await);
    let answer = server.post("/v1/chat/completions", &question(false)).await;
    json(answer, 200).await;
}

/// Strata has no such endpoint, so llama-lb must not send it there.
async fn has_no_completions(server: &TestServer) {
    let body = json!({"model": "model-a", "prompt": "hi", "max_tokens": 4});
    let answer = server.post("/v1/completions", &body).await;
    let status = answer.status();
    let text = answer.text().await.unwrap();
    assert_ne!(status, 200, "{text}");
    // Its own answer to an unknown path.
    assert!(!text.contains("not found"), "{text}");
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs Docker: make test-e2e-strata"]
async fn strata_e2e() {
    let key = api_key::generate();
    let container = start(&key).await;
    let url = ready(&container, PORT, "/health", &key).await;
    let engine = TextEngine {
        engine: Engine::Strata,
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
        "messages",
        answers_messages(&server, &mut last, "ok", false)
    );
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
    step!("an unloaded model", loads_its_model_again(&engine, &server));
    step!("no completions", has_no_completions(&server));
    step!("a wrong key", hides_a_wrong_key(&engine));
}
