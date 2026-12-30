//! An end-to-end test with the real Radiance, started by `make test-e2e-radiance`. `e2e/radiance` has
//! its image, with a small model for text and an upscaler.

use base64::{Engine as _, engine::general_purpose::STANDARD};
use reqwest::multipart::{Form, Part};
use serde_json::{Value, json};
use testcontainers::{
    ContainerAsync, GenericImage, ImageExt,
    core::{IntoContainerPort, WaitFor},
    runners::AsyncRunner,
};

use super::{
    KEY, TestServer,
    e2e::{SIZE, check_picture, gradient, json, logged, print_log, ready, step},
    text_e2e::{
        TextEngine, answers_messages, answers_responses, calls_mcp_servers, chats, check_numbers,
        completes_texts, counts_tokens_of_responses, events, hides_a_wrong_key, is_healthy, joined,
        makes_pictures, question, queues_for_a_slot, reads_files, reports_progress_if_asked,
        runs_code, searches_files, searches_the_web, stops_when_the_client_leaves, uses_a_computer,
    },
};
use crate::{
    auth::api_key,
    config::{Api, Engine, Secret},
    health,
};

const IMAGE: &str = "llama-lb-e2e-radiance";
const PORT: u16 = 8000;
/// The names and the slots in `e2e/radiance/radiance.yaml`.
const MODEL: &str = "qwen";
const UPSCALER: &str = "esrgan";
const SLOTS: u32 = 2;
/// How much larger the upscaler makes a picture.
const SCALE: u32 = 4;

async fn start(key: &str) -> ContainerAsync<GenericImage> {
    let container = GenericImage::new(IMAGE, "latest")
        .with_exposed_port(PORT.tcp())
        .with_wait_for(WaitFor::Nothing)
        .with_env_var("RADIANCE_API_KEY", key)
        .with_log_consumer(print_log);
    container
        .start()
        .await
        .expect("run `make test-e2e-radiance`")
}

/// The number of requests Radiance is working on, from its Prometheus metrics.
async fn running(engine: &TextEngine<'_>) -> u64 {
    let metrics = engine.get("/metrics").await.text().await.unwrap();
    let name = format!("vllm:num_requests_running{{model_name=\"{MODEL}\"");
    let line = metrics.lines().find(|line| line.starts_with(&name));
    let (_, count) = line.unwrap().rsplit_once(' ').unwrap();
    count.parse().unwrap()
}

async fn streams_its_reasoning(server: &TestServer, last: &mut Option<i64>) {
    let mut body = question(true);
    body["chat_template_kwargs"] = json!({"enable_thinking": true});
    let events = events(server, "/v1/chat/completions", &body).await;
    let text = joined(&events, "/choices/0/delta/reasoning_content");
    assert!(!text.is_empty(), "{events:?}");
    check_numbers(&logged(server, last).await, true);
}

/// llama-lb in front of the upscaler as model-a.
async fn upscaler(url: &str, key: &str) -> TestServer {
    TestServer::start(|c| {
        c.routing.model_fallback = false;
        c.routing.openrouter_fallback = false;
        c.backends.truncate(1);
        let backend = &mut c.backends[0];
        url.clone_into(&mut backend.base_url);
        backend.engine = Engine::Radiance;
        backend.api = vec![Api::Images];
        backend.slots = 1;
        backend.upstream_model = Some(UPSCALER.into());
        backend.api_key = Some(Secret::new(key));
    })
    .await
}

/// What `/v1/models` says about the upscaler after a health check.
async fn capabilities(server: &TestServer) -> Value {
    let snapshot = server.app.live.snapshot();
    let (backend, pool) = snapshot.backends().next().unwrap();
    health::check(&server.app, backend, pool).await;
    let models = json(server.get("/v1/models").await, 200).await;
    let mut models = models["data"].as_array().unwrap().iter();
    models.find(|model| model["id"] == "model-a").unwrap()["capabilities"].clone()
}

async fn upscales_a_picture(server: &TestServer) {
    let picture = Part::bytes(gradient(SIZE / SCALE)).file_name("small.png");
    let form = Form::new().text("model", "model-a").part("image", picture);
    let request = server.http.post(server.url("/v1/images/edits"));
    let answer = request.bearer_auth(KEY).multipart(form).send().await;
    let answer = json(answer.unwrap(), 200).await;
    let picture = answer["data"][0]["b64_json"].as_str().unwrap();
    check_picture(&STANDARD.decode(picture).unwrap());
    // Radiance only knows them once it has loaded the model.
    let capabilities = capabilities(server).await;
    assert_eq!(capabilities["image_upscale"], true, "{capabilities}");
    assert_eq!(capabilities["image_generation"], false, "{capabilities}");
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs Docker and gigabytes for models: make test-e2e-radiance"]
async fn radiance_e2e() {
    let key = api_key::generate();
    let container = start(&key).await;
    let url = ready(&container, PORT, "/health", &key).await;
    let engine = TextEngine {
        engine: Engine::Radiance,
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
        answers_messages(&server, &mut last, "Paris", false)
    );
    step!(
        "responses",
        answers_responses(&server, &mut last, "Zelda", false)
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
    step!("tokens of a response", counts_tokens_of_responses(&server));
    step!("prompt progress", reports_progress_if_asked(&server));
    step!("waiting for a slot", queues_for_a_slot(&server, SLOTS));
    step!("a wrong key", hides_a_wrong_key(&engine));
    let upscaler = upscaler(&url, &key).await;
    step!("a larger picture", upscales_a_picture(&upscaler));
}
