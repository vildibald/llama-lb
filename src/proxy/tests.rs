use std::time::Duration;

use futures::StreamExt;
use reqwest::StatusCode;
use serde_json::{Value, json};

use crate::{
    config::{Api, Config, OpenRouterAccount, Secret},
    testing::{KEY, Mock, TestServer, chat, dead_url, eventually},
};

async fn ids(server: &TestServer) -> Vec<String> {
    let body: Value = server.get("/v1/models").await.json().await.unwrap();
    let data = body["data"].as_array().unwrap();
    data.iter()
        .map(|m| m["id"].as_str().unwrap().to_owned())
        .collect()
}

#[tokio::test]
async fn lists_only_the_models_of_the_key() {
    let server = TestServer::start(|_| {}).await;
    assert_eq!(ids(&server).await, ["model-a", "default", "model-b"]);
    let server = TestServer::start(|c| c.api_keys[0].models = vec!["model-b".into()]).await;
    assert_eq!(ids(&server).await, ["model-b"]);
}

#[tokio::test]
async fn accepts_the_key_in_both_headers_only_when_valid() {
    let server = TestServer::start(|_| {}).await;
    for (name, value, expected) in [
        ("authorization", format!("Bearer {KEY}"), StatusCode::OK),
        ("authorization", format!("bearer {KEY}"), StatusCode::OK),
        ("x-api-key", KEY.to_owned(), StatusCode::OK),
        ("x-api-key", format!("{KEY}x"), StatusCode::UNAUTHORIZED),
        (
            "authorization",
            format!("Basic {KEY}"),
            StatusCode::UNAUTHORIZED,
        ),
        ("x-other", KEY.to_owned(), StatusCode::UNAUTHORIZED),
    ] {
        let request = server.http.get(server.url("/v1/models"));
        let response = request.header(name, &value).send().await.unwrap();
        assert_eq!(response.status(), expected, "{name}: {value}");
    }
}

#[tokio::test]
async fn rejects_a_disabled_key() {
    let server = TestServer::start(|c| c.api_keys[0].enabled = false).await;
    let response = server.get("/v1/models").await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["error"]["code"], "invalid_api_key");
}

#[tokio::test]
async fn records_the_last_use_without_reloading_the_config_each_time() {
    let server = TestServer::start(|_| {}).await;
    server.get("/v1/models").await;
    let used = async || {
        let stored = server.app.db.stored_config().await.unwrap();
        stored.api_keys.first().and_then(|row| row.last_used_at)
    };
    while used().await.is_none() {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let version = server.app.db.config_version().await.unwrap();
    server.app.db.touch_api_key("laptop").await.unwrap();
    assert_eq!(server.app.db.config_version().await.unwrap(), version);
}

/// A server whose a1, a2 and b1 are the given mocks.
async fn with_backends(mocks: [&Mock; 3]) -> TestServer {
    let urls = mocks.map(Mock::url);
    TestServer::start(|c| {
        for (backend, url) in c.backends.iter_mut().zip(urls) {
            backend.base_url = url;
        }
    })
    .await
}

async fn with_responses_backends(mocks: [&Mock; 3]) -> TestServer {
    let urls = mocks.map(Mock::url);
    TestServer::start(|c| {
        for (backend, url) in c.backends.iter_mut().zip(urls) {
            backend.base_url = url;
            backend.api.push(Api::Responses);
        }
    })
    .await
}

fn response_request(model: &str, stream: bool) -> Value {
    json!({"model": model, "input": "hi", "stream": stream})
}

#[tokio::test]
async fn passes_openai_requests_through() {
    let mock = Mock::start().await;
    let server = with_backends([&mock; 3]).await;
    let response = server
        .post("/v1/chat/completions", &chat("default", false))
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["x-llama-lb-target"], "a1");
    assert_eq!(response.headers()["x-llama-lb-route"], "primary");
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["choices"][0]["message"]["content"], "t0 t1 t2 ");

    let seen = mock.requests().remove(0);
    assert_eq!(seen.path, "/v1/chat/completions");
    // The alias is replaced, and the backend gets its own key instead of the client's.
    assert_eq!(seen.body["model"], "model-a");
    assert_eq!(seen.body["messages"], chat("", false)["messages"]);
    assert_eq!(
        seen.headers["authorization"],
        "Bearer backend-key-0123456789"
    );
}

#[tokio::test]
async fn passes_responses_requests_through() {
    let mock = Mock::start().await;
    let server = with_responses_backends([&mock; 3]).await;
    let response = server
        .post("/v1/responses", &response_request("default", false))
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["x-llama-lb-target"], "a1");
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["object"], "response");
    assert_eq!(body["output"][0]["content"][0]["text"], "t0 t1 t2 ");

    let seen = mock.requests().remove(0);
    assert_eq!(seen.path, "/v1/responses");
    assert_eq!(seen.body["model"], "model-a");
    assert_eq!(seen.body["input"], "hi");
    assert_eq!(seen.body["store"], false);
    assert_eq!(seen.body["background"], false);
    assert_eq!(
        seen.headers["authorization"],
        "Bearer backend-key-0123456789"
    );
}

#[tokio::test]
async fn rejects_stateful_responses_requests_before_forwarding() {
    let mock = Mock::start().await;
    let server = with_responses_backends([&mock; 3]).await;
    for (field, value) in [
        ("previous_response_id", json!("resp_1")),
        ("conversation", json!("conv_1")),
        ("prompt", json!({"id": "pmpt_1"})),
        ("store", json!(true)),
        ("store", json!(1)),
        ("store", json!("true")),
        ("background", json!(true)),
        ("background", json!(1)),
        ("background", json!("true")),
    ] {
        let mut body = response_request("model-a", false);
        body[field] = value;
        let response = server.post("/v1/responses", &body).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{field}");
        let error: Value = response.json().await.unwrap();
        assert_eq!(error["error"]["type"], "invalid_request_error");
    }
    assert!(mock.requests().is_empty());

    let mut body = response_request("model-a", false);
    body["previous_response_id"] = Value::Null;
    body["conversation"] = Value::Null;
    body["prompt"] = Value::Null;
    body["store"] = Value::Null;
    body["background"] = Value::Null;
    let response = server.post("/v1/responses", &body).await;
    assert_eq!(response.status(), StatusCode::OK);
    response.json::<Value>().await.unwrap();
    let seen = mock.requests().pop().unwrap();
    assert_eq!(seen.body["store"], false);
    assert_eq!(seen.body["background"], false);
}

#[tokio::test]
async fn streams_both_formats() {
    let mock = Mock::start().await;
    let server = with_backends([&mock; 3]).await;
    for (path, last) in [
        ("/v1/chat/completions", "data: [DONE]"),
        ("/v1/completions", "data: [DONE]"),
        ("/v1/messages", "data: {\"type\":\"message_stop\"}"),
    ] {
        let response = server.post(path, &chat("model-a", true)).await;
        assert_eq!(response.headers()["x-accel-buffering"], "no");
        assert_eq!(response.headers()["cache-control"], "no-cache");
        let text = response.text().await.unwrap();
        assert!(text.contains("t0 ") && text.contains("t2 "), "{text}");
        assert!(text.trim_end().ends_with(last), "{text}");
    }
    assert_eq!(server.in_flight(), 0);
}

#[tokio::test]
async fn streams_responses_without_chat_usage_injection() {
    let mock = Mock::start().await;
    let server = with_responses_backends([&mock; 3]).await;
    let response = server
        .post("/v1/responses", &response_request("model-a", true))
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    let text = response.text().await.unwrap();
    assert!(text.contains("response.output_text.delta"), "{text}");
    assert!(text.contains("response.completed"), "{text}");
    assert!(text.contains("input_tokens"), "{text}");
    assert!(!text.contains("stream_options"), "{text}");
    assert_eq!(server.in_flight(), 0);

    let seen = mock.requests().pop().unwrap();
    assert_eq!(seen.path, "/v1/responses");
    assert!(seen.body.get("stream_options").is_none());
}

#[tokio::test]
async fn strata_serves_chat_and_messages_but_not_raw_completions() {
    let mock = Mock::start().await;
    let url = mock.url();
    let server = TestServer::start(|c| {
        c.routing.model_fallback = false;
        c.routing.openrouter_fallback = false;
        for backend in &mut c.backends {
            backend.base_url = url.clone();
            backend.engine = crate::config::Engine::Strata;
        }
    })
    .await;

    for path in ["/v1/chat/completions", "/v1/messages"] {
        let response = server.post(path, &chat("model-a", false)).await;
        assert_eq!(response.status(), StatusCode::OK, "{path}");
        response.text().await.unwrap();
    }
    let response = server
        .post("/v1/completions", &chat("model-a", false))
        .await;
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    assert!(
        mock.requests()
            .iter()
            .all(|request| request.path != "/v1/completions")
    );
}

#[tokio::test]
async fn forwards_only_the_headers_an_engine_needs() {
    let mock = Mock::start().await;
    let urls = mock.url();
    let server = TestServer::start(|c| {
        c.backends[0].base_url = urls;
        c.backends[0].api_key = None;
        c.backends[0].upstream_model = Some("qwen".into());
    })
    .await;
    let request = server
        .http
        .post(server.url("/v1/messages?beta=true"))
        .header("x-api-key", KEY)
        .header("anthropic-version", "2023-06-01")
        .header("anthropic-beta", "some-beta")
        .header("cookie", "a=b")
        .json(&chat("model-a", false));
    assert_eq!(request.send().await.unwrap().status(), StatusCode::OK);
    let seen = mock.requests().remove(0);
    assert_eq!(seen.body["model"], "qwen");
    assert_eq!(seen.headers["anthropic-version"], "2023-06-01");
    assert_eq!(seen.headers["anthropic-beta"], "some-beta");
    for name in ["x-api-key", "authorization", "cookie"] {
        assert!(!seen.headers.contains_key(name), "{name}");
    }
}

#[tokio::test]
async fn chunks_arrive_before_the_answer_is_complete() {
    let mock = Mock::start().await;
    mock.hold(true);
    let server = with_backends([&mock; 3]).await;
    let response = server
        .post("/v1/chat/completions", &chat("model-a", true))
        .await;
    let mut chunks = response.bytes_stream();
    let first = chunks.next().await.unwrap().unwrap();
    assert!(String::from_utf8_lossy(&first).contains("t0 "));
    assert_eq!(server.in_flight(), 1);
    mock.hold(false);
    while chunks.next().await.is_some() {}
    eventually(|| server.in_flight() == 0).await;
}

#[tokio::test]
async fn a_client_that_disconnects_frees_its_slot() {
    let mock = Mock::start().await;
    mock.hold(true);
    let server = with_backends([&mock; 3]).await;

    // In the middle of a stream.
    let response = server.post("/v1/messages", &chat("model-a", true)).await;
    assert_eq!(server.in_flight(), 1);
    drop(response);
    eventually(|| server.in_flight() == 0).await;

    // While waiting for an answer that is not streamed.
    let body = chat("model-a", false);
    let waiting = server.post("/v1/messages", &body);
    let _ = tokio::time::timeout(Duration::from_millis(100), waiting).await;
    eventually(|| mock.requests().len() == 2).await;
    eventually(|| server.in_flight() == 0).await;
}

#[tokio::test]
async fn answers_429_when_all_slots_are_taken() {
    let mock = Mock::start().await;
    mock.hold(true);
    let url = mock.url();
    let server = TestServer::start(|c| {
        c.routing.model_fallback = false;
        c.routing.openrouter_fallback = false;
        c.backends[2].base_url = url;
    })
    .await;
    let mut running = Vec::new();
    for _ in 0..4 {
        running.push(server.post("/v1/messages", &chat("model-b", true)).await);
    }
    let response = server.post("/v1/messages", &chat("model-b", true)).await;
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(response.headers()["retry-after"], "1");
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["error"]["type"], "rate_limit_error");

    // Counting tokens needs no slot.
    let response = server
        .post("/v1/messages/count_tokens", &chat("model-b", false))
        .await;
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["input_tokens"], 10);
    drop(running);
}

#[tokio::test]
async fn tries_the_next_backend_when_one_is_down_or_not_ready() {
    let good = Mock::start().await;
    let starting = Mock::start().await;
    starting.status(503);
    for bad in [dead_url().await, starting.url()] {
        let url = good.url();
        let server = TestServer::start(|c| {
            c.backends[0].base_url = bad;
            c.backends[1].base_url = url;
        })
        .await;
        let response = server
            .post("/v1/chat/completions", &chat("model-a", false))
            .await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()["x-llama-lb-target"], "a2");
        eventually(|| server.in_flight() == 0).await;
    }
}

#[tokio::test]
async fn gives_up_after_max_attempts() {
    let mock = Mock::start().await;
    mock.status(502);
    let url = mock.url();
    let server = TestServer::start(|c| {
        c.routing.max_attempts = 1;
        c.routing.openrouter_fallback = false;
        c.backends[2].enabled = false;
        c.backends[0].base_url.clone_from(&url);
        c.backends[1].base_url = url;
    })
    .await;
    let response = server
        .post("/v1/chat/completions", &chat("model-a", false))
        .await;
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    assert_eq!(mock.requests().len(), 1);
    let text = response.text().await.unwrap();
    assert!(
        !text.contains("a1") && !text.contains("127.0.0.1"),
        "{text}"
    );
    assert_eq!(server.in_flight(), 0);
}

#[tokio::test]
async fn a_client_error_is_passed_on_and_not_retried() {
    let mock = Mock::start().await;
    mock.status(400);
    let server = with_backends([&mock; 3]).await;
    let response = server
        .post("/v1/chat/completions", &chat("model-a", false))
        .await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(response.text().await.unwrap(), "mock error");
    assert_eq!(mock.requests().len(), 1);
}

#[tokio::test]
async fn a_rejected_effort_is_replaced_by_the_nearest_accepted_one() {
    let mock = Mock::start().await;
    mock.efforts(&["low", "high", "xhigh"]);
    let server = with_backends([&mock; 3]).await;
    // `none` takes one more try in the Anthropic format, which can also switch thinking off.
    for (requested, used, tries) in [
        ("low", None, [1, 1]),
        ("medium", Some("high"), [2, 2]),
        ("max", Some("xhigh"), [2, 2]),
        ("none", Some("low"), [3, 4]),
    ] {
        for (path, fields, tries) in [
            (
                "/v1/chat/completions",
                json!({"reasoning_effort": requested}),
                tries[0],
            ),
            (
                "/v1/messages",
                json!({"output_config": {"effort": requested}}),
                tries[1],
            ),
        ] {
            // The second time, the refusals are known.
            for (stream, tries) in [(false, tries), (true, 1)] {
                let before = mock.requests().len();
                let mut body = chat("model-a", stream);
                let fields = fields.as_object().unwrap().clone();
                body.as_object_mut().unwrap().extend(fields);
                let response = server.post(path, &body).await;
                assert_eq!(response.status(), StatusCode::OK);
                let header = response.headers().get("x-llama-lb-effort");
                assert_eq!(header.map(|value| value.to_str().unwrap()), used);
                assert!(response.text().await.unwrap().contains("t2 "));
                assert_eq!(mock.requests().len() - before, tries, "{requested}");
            }
        }
    }
    eventually(|| server.in_flight() == 0).await;
}

#[tokio::test]
async fn no_effort_becomes_disabled_thinking_in_the_anthropic_format() {
    let mock = Mock::start().await;
    mock.efforts(&["low", "disabled"]);
    let server = with_backends([&mock; 3]).await;
    let mut body = chat("model-a", false);
    body["output_config"] = json!({"effort": "none", "format": {}});
    for tries in [2, 1] {
        let before = mock.requests().len();
        let response = server.post("/v1/messages", &body).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()["x-llama-lb-effort"], "none");
        let requests = mock.requests();
        assert_eq!(requests.len() - before, tries);
        let sent = &requests.last().unwrap().body;
        assert_eq!(sent["thinking"], json!({"type": "disabled"}));
        assert_eq!(sent["output_config"], json!({"format": {}}));
    }
}

#[tokio::test]
async fn an_effort_in_two_fields_is_replaced_in_both() {
    let mock = Mock::start().await;
    mock.efforts(&["low", "high"]);
    let server = with_backends([&mock; 3]).await;
    let mut body = chat("model-a", false);
    body["reasoning_effort"] = "medium".into();
    body["chat_template_kwargs"] = json!({"reasoning_effort": "medium"});
    let response = server.post("/v1/chat/completions", &body).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["x-llama-lb-effort"], "high");
    let sent = &mock.requests()[1].body;
    assert_eq!(sent["reasoning_effort"], "high");
    assert_eq!(sent["chat_template_kwargs"]["reasoning_effort"], "high");
}

#[tokio::test]
async fn a_changed_engine_does_not_fail_because_of_old_refusals() {
    let mock = Mock::start().await;
    mock.efforts(&["high"]);
    let server = with_backends([&mock; 3]).await;
    let mut body = chat("model-a", false);
    body["reasoning_effort"] = "medium".into();
    let post = async || server.post("/v1/chat/completions", &body).await;
    assert_eq!(post().await.headers()["x-llama-lb-effort"], "high");
    mock.efforts(&["medium"]);
    for _ in 0..2 {
        let response = post().await;
        assert_eq!(response.status(), StatusCode::OK);
        assert!(!response.headers().contains_key("x-llama-lb-effort"));
    }
    // Two at first, all seven to find the change, and then one.
    assert_eq!(mock.requests().len(), 2 + 7 + 1);
}

#[tokio::test]
async fn the_first_error_is_passed_on_when_no_effort_is_accepted() {
    let mock = Mock::start().await;
    mock.efforts(&[]);
    let server = with_backends([&mock; 3]).await;
    let mut body = chat("model-a", false);
    body["reasoning_effort"] = "high".into();
    let response = server.post("/v1/chat/completions", &body).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert!(!response.headers().contains_key("x-llama-lb-effort"));
    assert!(response.text().await.unwrap().contains("'high'"));
    assert_eq!(mock.requests().len(), 7);

    // A level that is not known is the client's mistake.
    body["reasoning_effort"] = "extreme".into();
    let response = server.post("/v1/chat/completions", &body).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(mock.requests().len(), 8);
}

#[tokio::test]
async fn another_backend_gets_the_requested_effort_again() {
    // Fails on the second effort, because it is gone by then.
    let failing = Mock::start().await;
    failing.efforts(&[]);
    failing.fail_after(1);
    let good = Mock::start().await;
    good.efforts(&["medium"]);
    let server = with_backends([&failing, &good, &good]).await;
    let mut body = chat("model-a", false);
    body["reasoning_effort"] = "medium".into();
    let response = server.post("/v1/chat/completions", &body).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["x-llama-lb-target"], "a2");
    assert_eq!(failing.requests()[1].body["reasoning_effort"], "high");
    assert_eq!(good.requests()[0].body["reasoning_effort"], "medium");
}

#[tokio::test]
async fn an_answer_that_breaks_off_is_not_retried() {
    let mock = Mock::start().await;
    mock.break_off(true);
    let server = with_backends([&mock; 3]).await;
    let response = server
        .post("/v1/chat/completions", &chat("model-a", true))
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    // The client can tell that the answer is not complete.
    assert!(response.text().await.is_err());
    assert_eq!(mock.requests().len(), 1);
    eventually(|| server.in_flight() == 0).await;
}

#[tokio::test]
async fn a_silent_backend_times_out() {
    let mock = Mock::start().await;
    mock.hold(true);
    let url = mock.url();
    let server = TestServer::start(|c| {
        c.server.request_timeout_secs = 1;
        c.backends[0].base_url = url;
    })
    .await;
    let response = server
        .post("/v1/chat/completions", &chat("model-a", false))
        .await;
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    assert!(response.text().await.unwrap().contains("in time"));
}

#[tokio::test]
async fn rejects_requests_it_cannot_route() {
    let server = TestServer::start(|c| {
        c.server.max_body_mb = 1;
        c.api_keys[0].models = vec!["model-a".into()];
        c.api_keys[0].openrouter_fallback = false;
        c.backends[0].enabled = false;
        c.backends[1].enabled = false;
    })
    .await;
    for (body, status) in [
        (json!([]), StatusCode::BAD_REQUEST),
        (json!({"messages": []}), StatusCode::BAD_REQUEST),
        (chat("nope", false), StatusCode::NOT_FOUND),
        (chat("model-b", false), StatusCode::NOT_FOUND),
        (chat("model-a", false), StatusCode::BAD_GATEWAY),
        (
            json!({"model": "a".repeat(2 << 20)}),
            StatusCode::PAYLOAD_TOO_LARGE,
        ),
    ] {
        let response = server.post("/v1/messages", &body).await;
        assert_eq!(response.status(), status);
        let answer: Value = response.json().await.unwrap();
        assert_eq!(answer["type"], "error");
    }
    let anonymous = server
        .http
        .post(server.url("/v1/messages"))
        .json(&chat("model-a", false));
    assert_eq!(
        anonymous.send().await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test]
async fn falls_back_to_another_model() {
    let mock = Mock::start().await;
    let url = mock.url();
    let dead = dead_url().await;
    let server = TestServer::start(|c| {
        c.backends[0].base_url.clone_from(&dead);
        c.backends[1].base_url = dead;
        c.backends[2].base_url = url;
    })
    .await;
    let response = server
        .post("/v1/chat/completions", &chat("model-a", false))
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["x-llama-lb-target"], "b1");
    assert_eq!(response.headers()["x-llama-lb-route"], "model_fallback");
    assert_eq!(mock.requests()[0].body["model"], "model-b");

    // Another model would count differently.
    let response = server
        .post("/v1/messages/count_tokens", &chat("model-a", false))
        .await;
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
}

/// No local backend is available, and OpenRouter is the mock.
async fn only_openrouter(mock: &Mock, edit: impl FnOnce(&mut Config)) -> TestServer {
    let url = mock.url();
    TestServer::start(|c| {
        c.backends.iter_mut().for_each(|b| b.enabled = false);
        c.openrouter.base_url = format!("{url}/v1");
        c.openrouter.accounts.push(OpenRouterAccount {
            id: "work".into(),
            api_key: Some(Secret::new("sk-work")),
            default_model: "work/model".into(),
        });
        edit(c);
    })
    .await
}

#[tokio::test]
async fn uses_openrouter_when_no_slot_is_free() {
    let engine = Mock::start().await;
    engine.hold(true);
    let cloud = Mock::start().await;
    let (engine_url, cloud_url) = (engine.url(), cloud.url());
    let server = TestServer::start(|c| {
        for backend in &mut c.backends {
            backend.base_url.clone_from(&engine_url);
            backend.slots = 1;
        }
        c.openrouter.base_url = format!("{cloud_url}/v1");
    })
    .await;
    let mut running = Vec::new();
    for expected in ["primary", "primary", "model_fallback", "openrouter"] {
        let response = server.post("/v1/messages", &chat("model-a", true)).await;
        assert_eq!(response.headers()["x-llama-lb-route"], expected);
        running.push(response);
    }
    let last = running.pop().unwrap();
    assert_eq!(last.headers()["x-llama-lb-target"], "openrouter:personal");
    assert!(last.text().await.unwrap().contains("message_stop"));
    // It took no local slot.
    assert_eq!(server.in_flight(), 3);
    drop(running);

    let seen = cloud.requests().remove(0);
    assert_eq!(seen.path, "/v1/messages");
    assert_eq!(seen.body["model"], "some/model");
    assert_eq!(
        seen.headers["authorization"],
        "Bearer sk-or-v1-0123456789abcdef"
    );
}

#[tokio::test]
async fn responses_do_not_use_openrouter_fallback() {
    let mock = Mock::start().await;
    let server = only_openrouter(&mock, |_| {}).await;
    let response = server
        .post("/v1/responses", &response_request("model-a", false))
        .await;
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    assert!(mock.requests().is_empty());
}

#[tokio::test]
async fn an_api_key_can_have_its_own_account_and_model() {
    type Edit = fn(&mut Config);
    let mock = Mock::start().await;
    let edits: [(Edit, &str, &str); 3] = [
        (
            |c| c.api_keys[0].openrouter_account = Some("work".into()),
            "Bearer sk-work",
            "work/model",
        ),
        (
            |c| c.api_keys[0].openrouter_model = Some("own/model".into()),
            "Bearer sk-or-v1-0123456789abcdef",
            "own/model",
        ),
        (
            |c| c.openrouter.default_account = Some("work".into()),
            "Bearer sk-work",
            "work/model",
        ),
    ];
    for (edit, key, model) in edits {
        let server = only_openrouter(&mock, edit).await;
        let response = server
            .post("/v1/chat/completions", &chat("model-a", false))
            .await;
        assert_eq!(response.status(), StatusCode::OK);
        let seen = mock.requests().pop().unwrap();
        assert_eq!(seen.headers["authorization"], key);
        assert_eq!(seen.body["model"], model);
    }
}

#[tokio::test]
async fn openrouter_can_be_switched_off() {
    let mock = Mock::start().await;
    let edits: [fn(&mut Config); 3] = [
        |c| c.routing.openrouter_fallback = false,
        |c| c.api_keys[0].openrouter_fallback = false,
        |c| c.openrouter.default_account = None,
    ];
    for edit in edits {
        let server = only_openrouter(&mock, edit).await;
        let response = server
            .post("/v1/chat/completions", &chat("model-a", false))
            .await;
        assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    }
    assert_eq!(mock.requests().len(), 0);
}

#[tokio::test]
async fn an_error_of_openrouter_reaches_the_client() {
    let mock = Mock::start().await;
    let server = only_openrouter(&mock, |_| {}).await;
    // No credit left: the client should see that.
    mock.status(402);
    let response = server
        .post("/v1/chat/completions", &chat("model-a", false))
        .await;
    assert_eq!(response.status(), StatusCode::PAYMENT_REQUIRED);
    mock.status(503);
    let response = server
        .post("/v1/chat/completions", &chat("model-a", false))
        .await;
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
}

#[tokio::test]
async fn measures_streams_in_both_formats() {
    let mock = Mock::start().await;
    mock.delays(Duration::from_millis(100), Duration::from_millis(50));
    let server = with_backends([&mock; 3]).await;
    for path in ["/v1/chat/completions", "/v1/messages"] {
        let response = server.post(path, &chat("default", true)).await;
        response.text().await.unwrap();
        let record = server.app.metrics.recent("a1").pop().unwrap();
        assert_eq!(record.api_key_id, "laptop");
        assert_eq!(record.requested_model, "default");
        assert_eq!(record.served_model.as_deref(), Some("model-a"));
        assert_eq!(
            (record.status, record.attempts, record.stream),
            (200, 1, true)
        );
        let sample = record.sample;
        assert_eq!(
            (sample.prompt_tokens, sample.completion_tokens),
            (Some(10), Some(3))
        );
        // 10 tokens in 100 ms and 2 in 100 ms. A busy machine can only be slower.
        let (prefill, tg) = (sample.prefill_tps.unwrap(), sample.tg_tps.unwrap());
        assert!((40.0..=101.0).contains(&prefill), "{prefill}");
        assert!((8.0..=21.0).contains(&tg), "{tg}");
        assert!(record.duration_ms >= 200);
    }
}

#[tokio::test]
async fn measures_responses_streams_and_whole_answers() {
    let mock = Mock::start().await;
    mock.delays(Duration::from_millis(100), Duration::from_millis(50));
    let server = with_responses_backends([&mock; 3]).await;

    let response = server
        .post("/v1/responses", &response_request("model-a", true))
        .await;
    response.text().await.unwrap();
    let record = server.app.metrics.recent("a1").pop().unwrap();
    assert_eq!(record.api, Api::Responses);
    assert_eq!(
        (record.sample.prompt_tokens, record.sample.completion_tokens),
        (Some(10), Some(3))
    );
    assert!(record.sample.ttft_ms.is_some());
    assert!(record.sample.prefill_tps.is_some());
    assert!(record.sample.tg_tps.is_some());

    let response = server
        .post("/v1/responses", &response_request("model-a", false))
        .await;
    response.json::<Value>().await.unwrap();
    eventually(|| server.in_flight() == 0).await;
    let record = server.app.metrics.recent("a1").pop().unwrap();
    assert_eq!(record.api, Api::Responses);
    assert_eq!(
        (record.sample.prompt_tokens, record.sample.completion_tokens),
        (Some(10), Some(3))
    );
    assert_eq!(server.in_flight(), 0);
}

#[tokio::test]
async fn hides_the_usage_event_unless_the_client_asked_for_it() {
    let mock = Mock::start().await;
    let server = with_backends([&mock; 3]).await;
    for (options, visible) in [
        (Value::Null, false),
        (json!({"include_usage": false}), false),
        (json!({"include_usage": true}), true),
    ] {
        let mut body = chat("model-a", true);
        body["stream_options"] = options;
        let text = server
            .post("/v1/chat/completions", &body)
            .await
            .text()
            .await
            .unwrap();
        assert_eq!(text.contains("prompt_tokens"), visible, "{text}");
        assert!(text.contains("t2 ") && text.contains("[DONE]"));
        let seen = mock.requests().pop().unwrap();
        assert_eq!(seen.body["stream_options"]["include_usage"], true);
    }
    // Only streams have this option.
    server
        .post("/v1/chat/completions", &chat("model-a", false))
        .await;
    assert!(
        mock.requests()
            .pop()
            .unwrap()
            .body
            .get("stream_options")
            .is_none()
    );
}

#[tokio::test]
async fn records_disconnects_and_broken_answers() {
    let mock = Mock::start().await;
    let server = with_backends([&mock; 3]).await;
    mock.hold(true);
    let response = server.post("/v1/messages", &chat("model-b", true)).await;
    drop(response);
    eventually(|| server.app.metrics.recent("b1").len() == 1).await;
    mock.hold(false);
    mock.break_off(true);
    let response = server.post("/v1/messages", &chat("model-b", true)).await;
    assert!(response.text().await.is_err());
    eventually(|| server.app.metrics.recent("b1").len() == 2).await;
    let records = server.app.metrics.recent("b1");
    assert_eq!(records[0].status, 499);
    assert!(records[1].error.as_ref().unwrap().starts_with("cut off"));
}

#[tokio::test]
async fn logs_served_and_refused_requests() {
    let mock = Mock::start().await;
    let server = with_backends([&mock; 3]).await;
    server.post("/v1/messages", &chat("model-a", false)).await;
    server.post("/v1/messages", &chat("nope", false)).await;
    // Neither a generation nor a client that is known.
    server
        .post("/v1/messages/count_tokens", &chat("model-a", false))
        .await;
    let anonymous = server
        .http
        .post(server.url("/v1/messages"))
        .json(&json!({}));
    anonymous.send().await.unwrap();
    while server.app.db.count_requests().await < 2 {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(server.app.db.count_requests().await, 2);
}

#[tokio::test]
async fn slot_usage_belongs_to_the_api_key_and_the_serving_model() {
    let mock = Mock::start().await;
    mock.hold(true);
    let url = mock.url();
    let server = TestServer::start(|c| {
        c.backends[0].enabled = false;
        c.backends[1].enabled = false;
        c.backends[2].base_url = url;
        let mut other = c.api_keys[0].clone();
        other.id = "phone".into();
        other.key_sha256 = crate::auth::api_key::hash("other");
        c.api_keys.push(other);
    })
    .await;
    // Asks for model-a, but model-b serves it.
    let first = server.post("/v1/messages", &chat("model-a", true)).await;
    let second = server.post("/v1/messages", &chat("model-b", true)).await;
    let request = server
        .http
        .post(server.url("/v1/messages"))
        .bearer_auth("other");
    let third = request.json(&chat("model-b", true)).send().await.unwrap();

    let snapshot = server.app.live.snapshot();
    let usage = &snapshot.pools().usage;
    let live: Vec<_> = usage
        .live()
        .into_iter()
        .map(|(holder, slots)| (holder.api_key_id, holder.backend_id, holder.model, slots))
        .collect();
    let row = |key: &str, slots| (key.to_owned(), "b1".to_owned(), "model-b".to_owned(), slots);
    assert_eq!(live, [row("laptop", 2), row("phone", 1)]);
    assert_eq!(server.in_flight(), 3);

    drop((first, second, third));
    eventually(|| server.in_flight() == 0).await;
    assert_eq!(usage.live(), []);
    crate::metrics::save_slot_usage(&server.app, true).await;
    let saved = server.app.db.slot_minutes(0, i64::MAX).await.unwrap();
    assert_eq!(saved.iter().map(|m| m.requests).sum::<i64>(), 3);
}

#[tokio::test]
async fn records_an_answer_that_is_not_streamed() {
    let mock = Mock::start().await;
    let server = with_backends([&mock; 3]).await;
    for path in ["/v1/chat/completions", "/v1/messages"] {
        let response = server.post(path, &chat("model-b", false)).await;
        assert!(response.headers().contains_key("content-length"));
        response.json::<Value>().await.unwrap();
        eventually(|| server.in_flight() == 0).await;
        let record = server.app.metrics.recent("b1").pop().unwrap();
        assert_eq!((record.status, record.error), (200, None), "{path}");
        assert!(record.sample.completion_tokens.is_some(), "{path}");
    }
}

/// Sends a request of a session and returns the backend that served it.
async fn session_target(server: &TestServer, header: Option<(&str, &str)>, body: &Value) -> String {
    let mut request = server.http.post(server.url("/v1/chat/completions"));
    if let Some((name, value)) = header {
        request = request.header(name, value);
    }
    let response = request.bearer_auth(KEY).json(body).send().await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let target = response.headers()["x-llama-lb-target"].to_str().unwrap();
    let target = target.to_owned();
    response.bytes().await.unwrap();
    target
}

#[tokio::test]
async fn finds_the_session_in_headers_and_body() {
    let mock = Mock::start().await;
    let server = with_backends([&mock; 3]).await;
    let plain = chat("model-a", false);
    let sessions = || {
        let pools = server.app.live.snapshot();
        let sessions = pools.pools().affinity.sessions(tokio::time::Instant::now());
        sessions.values().sum::<u32>()
    };
    let long = "x".repeat(257);
    for header in [None, Some(("session-id", "")), Some(("session-id", &long))] {
        session_target(&server, header, &plain).await;
        assert_eq!(sessions(), 0);
    }
    let mut expected = 0;
    for name in [
        "x-session-affinity",
        "x-claude-code-session-id",
        "x-session-id",
        "session-id",
        "session_id",
    ] {
        expected += 1;
        let home = session_target(&server, Some((name, name)), &plain).await;
        for _ in 0..3 {
            let next = session_target(&server, Some((name, name)), &plain).await;
            assert_eq!(next, home, "{name}");
        }
        assert_eq!(sessions(), expected, "{name}");
        assert!(!mock.requests().last().unwrap().headers.contains_key(name));
    }
    let mut body = plain;
    body["prompt_cache_key"] = "body".into();
    let home = session_target(&server, None, &body).await;
    assert_eq!(session_target(&server, None, &body).await, home);
    assert_eq!(sessions(), expected + 1);
    // A header comes first.
    session_target(&server, Some(("session-id", "session-id")), &body).await;
    assert_eq!(sessions(), expected + 1);
}

#[tokio::test]
async fn a_session_moves_for_good_when_its_backend_refuses_the_connection() {
    let mock = Mock::start().await;
    let (dead, url) = (dead_url().await, mock.url());
    let server = TestServer::start(|c| {
        c.backends[0].base_url = dead;
        c.backends[1].base_url = url;
    })
    .await;
    let session = Some(("x-session-affinity", "s"));
    let body = chat("model-a", false);
    assert_eq!(session_target(&server, session, &body).await, "a2");
    let snapshot = server.app.live.snapshot();
    let (_, pool) = snapshot.backends().next().unwrap();
    assert!(pool.health.is_down());
    pool.health.set(&Ok(()));
    assert_eq!(session_target(&server, session, &body).await, "a2");
}
