use reqwest::Method;
use serde_json::{Value, json};

use crate::testing::{Mock, TestServer, chat};

/// A logged-in admin.
struct Admin {
    server: TestServer,
    token: String,
}

impl Admin {
    async fn start() -> Self {
        Self::on(TestServer::start(|_| {}).await).await
    }

    async fn on(server: TestServer) -> Self {
        server.app.db.add_admin("viliam", "").await.unwrap();
        let admin = server.app.db.admin_by_name("viliam").await.unwrap();
        let token = server.app.sessions.issue(&admin.unwrap(), 60).unwrap();
        Self { server, token }
    }

    async fn call(&self, method: Method, path: &str, body: Value) -> (u16, Value) {
        let url = self.server.url(&format!("/admin/api{path}"));
        let mut request = self
            .server
            .http
            .request(method, url)
            .bearer_auth(&self.token);
        if !body.is_null() {
            request = request.json(&body);
        }
        let response = request.send().await.unwrap();
        let status = response.status().as_u16();
        let text = response.text().await.unwrap();
        (status, serde_json::from_str(&text).unwrap_or(Value::Null))
    }

    async fn get(&self, path: &str) -> Value {
        let (status, body) = self.call(Method::GET, path, Value::Null).await;
        assert_eq!(status, 200, "{path}: {body}");
        body
    }

    async fn post(&self, path: &str, body: Value) -> (u16, Value) {
        self.call(Method::POST, path, body).await
    }

    async fn patch(&self, path: &str, body: Value) -> u16 {
        self.call(Method::PATCH, path, body).await.0
    }

    async fn delete(&self, path: &str) -> u16 {
        self.call(Method::DELETE, path, Value::Null).await.0
    }

    /// An item of a list by its id.
    async fn item(&self, list: &str, id: &str) -> Value {
        let items = self.get(list).await["items"].take();
        let mut items = items.as_array().unwrap().iter();
        items.find(|item| item["id"] == id).cloned().unwrap()
    }
}

#[tokio::test]
async fn a_changed_backend_is_used_at_once_and_can_be_reset() {
    let mock = Mock::start().await;
    let admin = Admin::start().await;
    let patch = json!({"base_url": mock.url(), "api_key": "a-new-key-0123456789", "slots": 9});
    assert_eq!(admin.patch("/backends/a1", patch).await, 204);
    let backend = admin.item("/backends", "a1").await;
    assert_eq!(backend["slots"], 9);
    assert_eq!(backend["api_key"], "****6789");
    let origin = json!({"in_yaml": true, "overridden": ["api_key", "base_url", "slots"]});
    assert_eq!(backend["origin"], origin);

    let response = admin
        .server
        .post("/v1/messages", &chat("model-a", false))
        .await;
    assert_eq!(response.status(), 200);
    let seen = &mock.requests()[0];
    assert_eq!(seen.headers["authorization"], "Bearer a-new-key-0123456789");

    // One field, the secret, then the rest.
    for (query, left) in [
        ("?field=slots", json!(["api_key", "base_url"])),
        ("?field=api_key", json!(["base_url"])),
        ("", json!([])),
    ] {
        let (status, _) = admin
            .post(&format!("/backends/a1/reset{query}"), Value::Null)
            .await;
        assert_eq!(status, 204);
        let backend = admin.item("/backends", "a1").await;
        assert_eq!(backend["origin"]["overridden"], left);
        assert_eq!(backend["slots"], 4);
    }
}

#[tokio::test]
async fn items_are_created_and_deleted() {
    let admin = Admin::start().await;
    let backend = json!({"id": "c1", "model": "model-c", "base_url": "http://c", "slots": 1});
    // Its model has to exist first.
    let (status, body) = admin.post("/backends", backend.clone()).await;
    assert_eq!(status, 422);
    assert_eq!(
        body["problems"],
        json!(["backends.c1.model: unknown model \"model-c\""])
    );
    assert_eq!(
        admin.post("/models", json!({"name": "model-c"})).await.0,
        201
    );
    assert_eq!(admin.post("/backends", backend.clone()).await.0, 201);
    assert_eq!(admin.post("/backends", backend).await.0, 409);
    assert_eq!(
        admin.item("/backends", "c1").await["origin"]["in_yaml"],
        false
    );
    assert_eq!(admin.post("/backends/c1/reset", Value::Null).await.0, 400);

    // A model in use cannot be deleted.
    assert_eq!(admin.delete("/models/model-c").await, 422);
    assert_eq!(admin.delete("/backends/c1").await, 204);
    assert_eq!(admin.delete("/models/model-c").await, 204);

    // An entry of the YAML file can be brought back.
    assert_eq!(admin.delete("/backends/a2").await, 204);
    let list = admin.get("/backends").await;
    assert_eq!(list["items"].as_array().unwrap().len(), 2);
    assert_eq!(list["deleted"], json!(["a2"]));
    assert_eq!(admin.post("/backends", json!({"id": "a2"})).await.0, 409);
    assert_eq!(admin.post("/backends/a2/reset", Value::Null).await.0, 204);
    assert_eq!(admin.item("/backends", "a2").await["slots"], 2);
}

#[tokio::test]
async fn bad_changes_are_refused_and_change_nothing() {
    let admin = Admin::start().await;
    let before = admin.get("/config/effective").await;
    for (path, body, status) in [
        ("/backends/a1", json!({"slots": 0}), 422),
        ("/backends/a1", json!({"typo": 1}), 422),
        ("/backends/a1", json!({"id": "x"}), 400),
        ("/backends/a1", json!({"api_key": 5}), 400),
        ("/backends/nope", json!({"slots": 1}), 404),
        ("/models/model-a", json!({"fallback_order": ["nope"]}), 422),
        ("/openrouter/personal", json!({"api_key": null}), 422),
        ("/settings", json!({"routing": {"max_attempts": 0}}), 422),
        ("/settings", json!({"routing": 1}), 400),
        ("/settings", json!({"security": {}}), 404),
        ("/settings", json!({"openrouter": {"accounts": []}}), 400),
        ("/keys/laptop", json!({"models": ["nope"]}), 404),
        ("/keys/laptop", json!({"key_sha256": "x"}), 400),
        ("/keys/nope", json!({"enabled": true}), 404),
    ] {
        assert_eq!(
            admin.patch(path, body.clone()).await,
            status,
            "{path} {body}"
        );
    }
    for (path, status) in [
        ("/backends", 400),
        ("/keys", 400),
        ("/backends/nope/reset", 404),
        ("/keys/nope/reset", 404),
        ("/backends/nope/check", 404),
        ("/openrouter/nope/test", 404),
    ] {
        assert_eq!(admin.post(path, json!({})).await.0, status, "{path}");
    }
    assert_eq!(admin.delete("/backends/nope").await, 404);
    assert_eq!(admin.get("/config/effective").await, before);
}

#[tokio::test]
async fn an_api_key_is_shown_once_and_works_until_it_is_deleted() {
    let admin = Admin::start().await;
    let fields = json!({"name": "Phone", "models": ["model-a"], "allow_model_fallback": false});
    let (status, created) = admin.post("/keys", fields).await;
    assert_eq!((status, &created["id"]), (201, &json!("phone")));
    let key = created["key"].as_str().unwrap();
    let models = async || {
        let url = admin.server.url("/v1/models");
        let request = admin.server.http.get(url).bearer_auth(key);
        request.send().await.unwrap().status().as_u16()
    };
    assert_eq!(models().await, 200);
    let item = admin.item("/keys", "phone").await;
    assert_eq!(item["key_prefix"], key[..8]);
    assert_eq!(item["allow_model_fallback"], false);
    assert!(!admin.get("/keys").await.to_string().contains(key));

    assert_eq!(
        admin.patch("/keys/phone", json!({"enabled": false})).await,
        204
    );
    assert_eq!(models().await, 401);
    assert_eq!(
        admin.patch("/keys/phone", json!({"enabled": true})).await,
        204
    );
    assert_eq!(models().await, 200);
    assert_eq!(admin.delete("/keys/phone").await, 204);
    assert_eq!(models().await, 401);
    // Its id is not used again.
    let (_, second) = admin.post("/keys", json!({"name": "Phone"})).await;
    assert_eq!(second["id"], "phone-2");
}

#[tokio::test]
async fn an_api_key_of_the_file_can_be_changed_and_brought_back() {
    let admin = Admin::start().await;
    assert_eq!(
        admin
            .patch("/keys/laptop", json!({"name": "Old", "enabled": false}))
            .await,
        204
    );
    assert_eq!(
        admin
            .post("/keys/laptop/reset?field=enabled", Value::Null)
            .await
            .0,
        204
    );
    let key = admin.item("/keys", "laptop").await;
    assert_eq!(
        (&key["name"], &key["enabled"]),
        (&json!("Old"), &json!(true))
    );
    assert_eq!(admin.delete("/keys/laptop").await, 204);
    assert_eq!(admin.get("/keys").await["deleted"], json!(["laptop"]));
    assert_eq!(admin.post("/keys/laptop/reset", Value::Null).await.0, 204);
    assert_eq!(admin.item("/keys", "laptop").await["name"], "Laptop");
}

#[tokio::test]
async fn settings_are_changed_and_reset_by_field() {
    let admin = Admin::start().await;
    let patch = json!({"routing": {"queue_wait_ms": 5, "max_attempts": 1}, "openrouter": {"default_account": null}});
    assert_eq!(admin.patch("/settings", patch).await, 204);
    let settings = admin.get("/settings").await;
    assert_eq!(settings["routing"]["queue_wait_ms"], 5);
    assert_eq!(
        settings["routing"]["origin"]["overridden"],
        json!(["max_attempts", "queue_wait_ms"])
    );
    assert_eq!(settings["openrouter"]["default_account"], Value::Null);
    assert!(settings["openrouter"].get("accounts").is_none());
    let reset = "/settings/reset?section=routing";
    assert_eq!(
        admin
            .post(&format!("{reset}&field=max_attempts"), Value::Null)
            .await
            .0,
        204
    );
    let settings = admin.get("/settings").await;
    assert_eq!(settings["routing"]["max_attempts"], 3);
    assert_eq!(settings["routing"]["queue_wait_ms"], 5);
    assert_eq!(admin.post(reset, Value::Null).await.0, 204);
    assert_eq!(admin.get("/settings").await["routing"]["queue_wait_ms"], 0);
}

#[tokio::test]
async fn the_effective_config_has_no_secrets() {
    let admin = Admin::start().await;
    let config = admin.get("/config/effective").await.to_string();
    for secret in ["backend-key", "sk-or-v1", "MDEyMzQ1"] {
        assert!(!config.contains(secret), "{secret}");
    }
}

#[tokio::test]
async fn backends_and_accounts_can_be_tried_out() {
    let mock = Mock::start().await;
    let url = mock.url();
    let server = TestServer::start(|c| {
        c.backends[0].base_url.clone_from(&url);
        c.openrouter.base_url = format!("{url}/v1");
    })
    .await;
    let admin = Admin::on(server).await;
    let (_, health) = admin.post("/backends/a1/check", Value::Null).await;
    assert_eq!(health["state"], "up");
    mock.health(500, Value::Null);
    let (_, health) = admin.post("/backends/a1/check", Value::Null).await;
    assert_eq!(health["state"], "down");

    let (_, result) = admin.post("/openrouter/personal/test", Value::Null).await;
    assert_eq!(
        (&result["ok"], &result["model"]),
        (&json!(true), &json!("some/model"))
    );
    mock.status(401);
    let (_, result) = admin.post("/openrouter/personal/test", Value::Null).await;
    assert_eq!(result["ok"], false);
    assert!(result["message"].as_str().unwrap().contains("401"));
}
