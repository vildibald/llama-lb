use reqwest::Method;
use serde_json::{Value, json};

use crate::{
    db::{MINUTE_MS, SlotMinute, minute_of, now_ms, testing::record},
    testing::{McpStandIn, Mock, TestServer, chat},
};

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
        server
            .app
            .db
            .add_user("viliam", "", crate::db::Role::Admin)
            .await
            .unwrap();
        let admin = server.app.db.user_by_name("viliam").await.unwrap();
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
async fn display_names_can_be_changed_and_leave_the_ids_alone() {
    let admin = Admin::start().await;
    assert_eq!(
        admin.item("/backends", "a1").await["display_name"],
        Value::Null
    );
    for name in ["GPU box", "Bigger GPU box"] {
        let patch = json!({"display_name": name});
        assert_eq!(admin.patch("/backends/a1", patch).await, 204);
        assert_eq!(admin.item("/backends", "a1").await["display_name"], name);
    }
    let patch = json!({"display_name": "Model A"});
    assert_eq!(admin.patch("/models/model-a", patch).await, 204);

    let overview = admin.get("/overview").await;
    let backend = &overview["backends"][0];
    assert_eq!(backend["id"], "a1");
    assert_eq!(backend["display_name"], "Bigger GPU box");
    assert_eq!(backend["model"], "model-a");
    assert_eq!(backend["model_display_name"], "Model A");

    // Null means none, and a reset brings back what the YAML file says.
    let patch = json!({"display_name": null});
    assert_eq!(admin.patch("/backends/a1", patch).await, 204);
    let (status, _) = admin
        .post("/backends/a1/reset?field=display_name", Value::Null)
        .await;
    assert_eq!(status, 204);
    let backend = admin.item("/backends", "a1").await;
    assert_eq!(backend["display_name"], Value::Null);
    assert_eq!(backend["origin"]["overridden"], json!([]));
}

#[tokio::test]
async fn backend_tags_are_shown_with_their_defaults_and_can_be_set() {
    let admin = Admin::start().await;
    let backend = admin.item("/backends", "a1").await;
    assert_eq!(backend["input"], json!(["text", "image"]));
    assert_eq!(backend["output"], json!(["text"]));

    let patch = json!({"input": ["audio", "text"], "output": ["text", "audio"]});
    assert_eq!(admin.patch("/backends/a1", patch).await, 204);
    let backend = admin.item("/backends", "a1").await;
    assert_eq!(backend["input"], json!(["text", "audio"]));
    assert_eq!(backend["output"], json!(["text", "audio"]));

    let patch = json!({"input": ["smell"]});
    assert_eq!(admin.patch("/backends/a1", patch).await, 422);

    // None at all means the default again.
    let patch = json!({"input": [], "output": []});
    assert_eq!(admin.patch("/backends/a1", patch).await, 204);
    let backend = admin.item("/backends", "a1").await;
    assert_eq!(backend["input"], json!(["text", "image"]));
    assert_eq!(backend["output"], json!(["text"]));
}

#[tokio::test]
async fn workflows_of_a_comfyui_server_can_be_changed() {
    let admin = Admin::start().await;
    let node = |text: &str| json!({"6": {"class_type": "X", "inputs": {"text": text}}});
    let workflows = json!({"generations": node("{{prompt}}"), "videos": node("{{fps=8}}")});
    let patch = json!({"engine": "comfyui", "workflows": workflows});
    assert_eq!(admin.patch("/backends/a1", patch).await, 204);
    let backend = admin.item("/backends", "a1").await;
    assert_eq!(backend["workflows"], workflows);
    assert_eq!(backend["api"], json!(["images", "videos"]));
    assert_eq!(backend["output"], json!(["image", "video"]));
    for wrong in [json!({"other": {}}), json!({"edits": node("{{prompt}}")})] {
        let patch = json!({"workflows": wrong});
        assert_eq!(admin.patch("/backends/a1", patch).await, 422, "{wrong}");
    }
    let patch = json!({"workflows": {}});
    assert_eq!(admin.patch("/backends/a1", patch).await, 204);
    let backend = admin.item("/backends", "a1").await;
    assert_eq!(
        (&backend["workflows"], &backend["api"]),
        (&json!({}), &json!([]))
    );
}

#[tokio::test]
async fn tags_of_a_model_are_the_defaults_of_its_backends() {
    let admin = Admin::start().await;
    let own = json!({"input": ["text"]});
    assert_eq!(admin.patch("/backends/a2", own).await, 204);
    let tags = json!({"input": ["text", "audio"], "output": ["audio"]});
    assert_eq!(admin.patch("/models/model-a", tags).await, 204);
    let backend = admin.item("/backends", "a1").await;
    assert_eq!(backend["input"], json!(["text", "audio"]));
    assert_eq!(backend["output"], json!(["audio"]));
    assert_eq!(backend["origin"]["overridden"], json!([]));
    let backend = admin.item("/backends", "a2").await;
    assert_eq!(backend["input"], json!(["text"]));
    assert_eq!(backend["output"], json!(["audio"]));

    let patch = json!({"input": ["smell"]});
    assert_eq!(admin.patch("/models/model-a", patch).await, 422);

    let (status, _) = admin.post("/models/model-a/reset", Value::Null).await;
    assert_eq!(status, 204);
    let backend = admin.item("/backends", "a1").await;
    assert_eq!(backend["input"], json!(["text", "image"]));
    assert_eq!(backend["output"], json!(["text"]));
}

/// Model items are keyed by `name`, not `id`, so `Admin::item` cannot find them.
async fn model_by_name(admin: &Admin) -> Value {
    admin.get("/models").await["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["name"] == "model-a")
        .cloned()
        .unwrap()
}

#[tokio::test]
async fn the_setup_script_fields_of_a_model_can_be_set_and_cleared() {
    let admin = Admin::start().await;
    let patch = json!({
        "context_window": 393_216,
        "max_output_tokens": 131_072,
        "reasoning_efforts": ["none", "low", "high"],
        "default_reasoning_effort": "high",
    });
    assert_eq!(admin.patch("/models/model-a", patch).await, 204);
    let model = model_by_name(&admin).await;
    assert_eq!(model["context_window"], json!(393_216));
    assert_eq!(model["max_output_tokens"], json!(131_072));
    assert_eq!(model["reasoning_efforts"], json!(["none", "low", "high"]));
    assert_eq!(model["default_reasoning_effort"], json!("high"));

    // A default that is not listed, and an unknown effort, are refused.
    assert_eq!(
        admin
            .patch(
                "/models/model-a",
                json!({"default_reasoning_effort": "max"})
            )
            .await,
        422
    );
    assert_eq!(
        admin
            .patch("/models/model-a", json!({"reasoning_efforts": ["hgih"]}))
            .await,
        422
    );

    // Clearing puts the fields back to unset.
    let clear = json!({
        "context_window": null,
        "max_output_tokens": null,
        "reasoning_efforts": [],
        "default_reasoning_effort": null,
    });
    assert_eq!(admin.patch("/models/model-a", clear).await, 204);
    let model = model_by_name(&admin).await;
    assert_eq!(model["context_window"], Value::Null);
    assert_eq!(model["max_output_tokens"], Value::Null);
    assert_eq!(model["reasoning_efforts"], json!([]));
    assert_eq!(model["default_reasoning_effort"], Value::Null);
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
async fn a_key_max_slots_can_be_set_and_cleared() {
    let admin = Admin::start().await;
    assert_eq!(
        admin.patch("/keys/laptop", json!({"max_slots": 2})).await,
        204
    );
    assert_eq!(admin.item("/keys", "laptop").await["max_slots"], 2);
    assert_eq!(
        admin
            .patch("/keys/laptop", json!({"max_slots": null}))
            .await,
        204
    );
    assert_eq!(
        admin.item("/keys", "laptop").await["max_slots"],
        Value::Null
    );
}

#[tokio::test]
async fn bad_changes_are_refused_and_change_nothing() {
    let admin = Admin::start().await;
    let before = admin.get("/config/effective").await;
    for (path, body, status) in [
        ("/backends/a1", json!({"slots": 0}), 422),
        ("/backends/a1", json!({"typo": 1}), 422),
        ("/backends/a1", json!({"id": "x"}), 400),
        ("/backends/a1", json!({"display_name": "a2"}), 422),
        ("/models/model-a", json!({"display_name": ""}), 422),
        ("/models/model-a", json!({"name": "x"}), 400),
        ("/backends/a1", json!({"api_key": 5}), 400),
        ("/backends/nope", json!({"slots": 1}), 404),
        ("/models/model-a", json!({"fallback_order": ["nope"]}), 422),
        ("/openrouter/personal", json!({"api_key": null}), 422),
        ("/mcp-servers/wiki", json!({"url": "ftp://10.0.0.5"}), 422),
        ("/mcp-servers/wiki", json!({"timeout_secs": 0}), 422),
        ("/keys/laptop", json!({"mcp_servers": ["nope"]}), 404),
        ("/settings", json!({"routing": {"max_attempts": 0}}), 422),
        ("/settings", json!({"routing": 1}), 400),
        ("/settings", json!({"web_search": {"url": "10.0.0.5"}}), 422),
        ("/settings", json!({"web_search": {"max_searches": 0}}), 422),
        ("/settings", json!({"files": {"max_file_mb": 1000}}), 422),
        ("/settings", json!({"code_interpreter": {"token": 7}}), 400),
        (
            "/settings",
            json!({"code_interpreter": {"url": "unix:a"}}),
            422,
        ),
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
        ("/mcp-servers/nope/test", 404),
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
async fn the_web_search_can_be_set_up() {
    let admin = Admin::start().await;
    let search = async || admin.get("/settings").await["web_search"].take();
    let before = search().await;
    assert_eq!(before["url"], Value::Null);
    let patch = json!({"web_search": {"url": "http://10.0.0.5:8080", "max_results": 3}});
    assert_eq!(admin.patch("/settings", patch).await, 204);
    let changed = search().await;
    assert_eq!(changed["url"], "http://10.0.0.5:8080");
    assert_eq!(
        (&changed["max_results"], &changed["timeout_secs"]),
        (&json!(3), &json!(10))
    );
    let (status, _) = admin
        .post("/settings/reset?section=web_search", Value::Null)
        .await;
    assert_eq!(status, 204);
    assert_eq!(search().await, before);
}

#[tokio::test]
async fn the_sandbox_can_be_set_up_and_its_token_stays_secret() {
    const TOKEN: &str = "a-token-0123456789";
    let admin = Admin::start().await;
    let code = async || admin.get("/settings").await["code_interpreter"].take();
    let before = code().await;
    assert_eq!(
        (&before["url"], &before["token"]),
        (&Value::Null, &Value::Null)
    );
    let url = "unix:/run/sandbox/sandbox.sock";
    let patch = json!({"code_interpreter": {"url": url, "token": TOKEN}});
    assert_eq!(admin.patch("/settings", patch).await, 204);
    let patch = json!({"code_interpreter": {"max_calls": 3}});
    assert_eq!(admin.patch("/settings", patch).await, 204);
    let changed = code().await;
    assert_eq!(changed["token"], "****6789");
    assert_eq!(
        (&changed["url"], &changed["max_calls"]),
        (&json!(url), &json!(3))
    );
    let overridden = changed["origin"]["overridden"].as_array().unwrap();
    assert!(overridden.contains(&json!("token")), "{overridden:?}");
    let in_use = |admin: &Admin| {
        let snapshot = admin.server.app.live.snapshot();
        let token = snapshot.config().code_interpreter.token.clone();
        token.map(|token| token.expose().to_owned())
    };
    assert_eq!(in_use(&admin).as_deref(), Some(TOKEN));
    for path in ["/settings", "/config/effective", "/config/diff"] {
        let shown = admin.get(path).await.to_string();
        assert!(!shown.contains(TOKEN), "{path}");
    }
    let stored = admin.server.app.db.stored_config().await.unwrap();
    assert!(!format!("{stored:?}").contains(TOKEN));

    let reset = "/settings/reset?section=code_interpreter";
    let (status, _) = admin
        .post(&format!("{reset}&field=token"), Value::Null)
        .await;
    assert_eq!(status, 204);
    assert_eq!(in_use(&admin), None);
    assert_eq!(code().await["max_calls"], 3);
    assert_eq!(admin.post(reset, Value::Null).await.0, 204);
    assert_eq!(code().await, before);
}

#[tokio::test]
async fn mcp_servers_can_be_set_up_and_tried_out() {
    let mcp = McpStandIn::start().await;
    let admin = Admin::start().await;
    let new = json!({"id": "notes", "url": mcp.server().url, "api_key": "a-token-0123456789"});
    assert_eq!(admin.post("/mcp-servers", new.clone()).await.0, 201);
    assert_eq!(admin.post("/mcp-servers", new).await.0, 409);
    let notes = admin.item("/mcp-servers", "notes").await;
    assert_eq!(notes["api_key"], "****6789");
    assert_eq!(
        (&notes["allowed_tools"], &notes["timeout_secs"]),
        (&json!(["*"]), &json!(60))
    );

    let (_, result) = admin.post("/mcp-servers/notes/test", Value::Null).await;
    assert_eq!(
        (&result["ok"], &result["message"]),
        (&json!(true), &json!(""))
    );
    let tools = result["tools"].as_array().unwrap();
    assert!(tools.contains(&json!("read_page")), "{result}");
    for headers in mcp.headers() {
        assert_eq!(headers["authorization"], "Bearer a-token-0123456789");
    }
    let (_, result) = admin.post("/mcp-servers/wiki/test", Value::Null).await;
    assert_eq!(
        (&result["ok"], &result["tools"]),
        (&json!(false), &json!([]))
    );
    assert_ne!(result["message"], "");

    let patch = json!({"api_key": null, "allowed_tools": ["read_page"]});
    assert_eq!(admin.patch("/mcp-servers/wiki", patch).await, 204);
    let wiki = admin.item("/mcp-servers", "wiki").await;
    assert_eq!(wiki["api_key"], Value::Null);
    let changes = admin.get("/config/diff").await["entries"].take();
    let mut changes = changes.as_array().unwrap().iter();
    assert!(changes.all(|entry| entry["kind"] == "mcp_server"));
    let (status, _) = admin.post("/mcp-servers/wiki/reset", Value::Null).await;
    assert_eq!(status, 204);
    let wiki = admin.item("/mcp-servers", "wiki").await;
    assert_eq!(wiki["api_key"], "****6789");
    assert_eq!(admin.delete("/mcp-servers/notes").await, 204);
    assert_eq!(
        admin.post("/mcp-servers/notes/test", Value::Null).await.0,
        404
    );
}

#[tokio::test]
async fn one_model_can_be_the_main_model() {
    let admin = Admin::start().await;
    let main = async || admin.get("/settings").await["clients"]["main_model"].take();
    assert_eq!(main().await, Value::Null);
    for name in ["model-a", "model-b"] {
        let patch = json!({"clients": {"main_model": name}});
        assert_eq!(admin.patch("/settings", patch).await, 204);
        assert_eq!(main().await, name);
    }
    let unknown = json!({"clients": {"main_model": "nope"}});
    assert_eq!(admin.patch("/settings", unknown).await, 422);
    assert_eq!(main().await, "model-b");
    let none = json!({"clients": {"main_model": null}});
    assert_eq!(admin.patch("/settings", none).await, 204);
    assert_eq!(main().await, Value::Null);
}

#[tokio::test]
async fn the_diff_lists_what_differs_from_the_yaml_file() {
    let admin = Admin::start().await;
    assert_eq!(admin.get("/config/diff").await["entries"], json!([]));

    let patch = json!({"slots": 9, "api_key": "a-new-key-0123456789"});
    assert_eq!(admin.patch("/backends/a1", patch).await, 204);
    // Stored, but the same as in the file.
    assert_eq!(admin.patch("/backends/b1", json!({"slots": 4})).await, 204);
    assert_eq!(admin.delete("/backends/a2").await, 204);
    assert_eq!(
        admin.post("/models", json!({"name": "model-c"})).await.0,
        201
    );
    let routing = json!({"routing": {"queue_wait_ms": 500}});
    assert_eq!(admin.patch("/settings", routing).await, 204);

    let entries = admin.get("/config/diff").await["entries"].take();
    let find = |kind: &str, id: &str| {
        let mut all = entries.as_array().unwrap().iter();
        all.find(|e| e["kind"] == kind && e["id"] == id).cloned()
    };
    let a1 = find("backend", "a1").unwrap();
    assert_eq!(a1["status"], "changed");
    assert_eq!(
        a1["fields"],
        json!([
            {"field": "slots", "yaml": 4, "current": 9},
            {"field": "api_key", "yaml": "****6789", "current": "****6789"},
        ])
    );
    assert_eq!(find("backend", "b1"), None);
    assert_eq!(find("backend", "a2").unwrap()["status"], "deleted");
    assert_eq!(find("model", "model-c").unwrap()["status"], "added");
    assert_eq!(
        find("settings", "routing").unwrap()["fields"],
        json!([{"field": "queue_wait_ms", "yaml": 0, "current": 500}])
    );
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

#[tokio::test]
async fn nothing_is_readable_without_a_session() {
    let server = TestServer::start(|_| {}).await;
    for path in [
        "overview",
        "events",
        "stats",
        "logs",
        "logs/stream",
        "backend-events",
        "backends",
        "models",
        "openrouter",
        "mcp-servers",
        "keys",
        "settings",
        "config/effective",
        "me",
    ] {
        // Not with an API key either.
        let response = server.get(&format!("/admin/api/{path}")).await;
        assert_eq!(response.status(), 401, "{path}");
    }
}

#[tokio::test]
async fn the_overview_shows_slots_health_and_recent_speeds() {
    let mock = Mock::start().await;
    let url = mock.url();
    let server = TestServer::start(|c| {
        c.backends[0].base_url = url;
        c.backends[1].enabled = false;
        c.backends[1].api = vec![crate::config::Api::Videos];
    })
    .await;
    let admin = Admin::on(server).await;
    admin
        .server
        .post("/v1/messages", &chat("model-a", true))
        .await
        .text()
        .await
        .unwrap();
    mock.hold(true);
    let running = admin
        .server
        .post("/v1/messages", &chat("model-a", true))
        .await;
    let overview = admin.get("/overview").await;
    let backend = &overview["backends"][0];
    assert_eq!(
        (&backend["id"], &backend["model"]),
        (&json!("a1"), &json!("model-a"))
    );
    assert_eq!(
        (&backend["slots"], &backend["in_flight"]),
        (&json!(4), &json!(1))
    );
    assert_eq!(backend["health"]["state"], "unknown");
    assert_eq!(backend["speeds"]["requests"], 1);
    assert_eq!(overview["aggregate"]["requests"], 1);
    assert!(overview["slot_prompts"].is_array());
    assert_eq!(overview["slot_prompts"][0]["backend_id"], "a1");
    assert_eq!(backend["text"], true);
    assert_eq!(overview["backends"][1]["text"], false);
    assert_eq!(overview["backends"][1]["enabled"], false);
    assert_eq!(overview["openrouter"][0]["target"], "openrouter:personal");
    drop(running);
}

#[tokio::test]
async fn events_end_with_the_session_and_with_the_server() {
    let admin = Admin::start().await;
    let open = async || {
        let url = admin.server.url("/admin/api/events");
        let request = admin.server.http.get(url).bearer_auth(&admin.token);
        let mut response = request.send().await.unwrap();
        assert_eq!(response.headers()["content-type"], "text/event-stream");
        let first = response.chunk().await.unwrap().unwrap();
        assert!(first.starts_with(b"data: {\"ts\":"), "{first:?}");
        response
    };
    let response = open().await;
    admin.server.app.shutdown.send_replace(true);
    response.text().await.unwrap();
    admin.server.app.shutdown.send_replace(false);

    let response = open().await;
    assert_eq!(admin.post("/logout", Value::Null).await.0, 204);
    response.text().await.unwrap();
}

/// Reads one SSE event and returns its `data` JSON.
async fn next_event(response: &mut reqwest::Response) -> Value {
    next_event_with_id(response).await.1
}

/// Reads one SSE event and returns its `id` and `data` JSON.
async fn next_event_with_id(response: &mut reqwest::Response) -> (Option<String>, Value) {
    let mut event = Vec::new();
    while !event.ends_with(b"\n\n") {
        event.extend_from_slice(&response.chunk().await.unwrap().unwrap());
    }
    let text = String::from_utf8(event).unwrap();
    let id = text
        .lines()
        .find(|line| line.starts_with("id: "))
        .map(|line| line.trim_start_matches("id: ").to_owned());
    let data = text
        .lines()
        .find(|line| line.starts_with("data: "))
        .unwrap()
        .trim_start_matches("data: ");
    (id, serde_json::from_str(data).unwrap())
}

#[tokio::test]
async fn the_log_stream_sends_only_new_entries() {
    let admin = Admin::start().await;
    // Already logged: the stream must start after it, not replay it.
    admin
        .server
        .app
        .db
        .add_requests(&[record(now_ms(), Some("a1"), Some(100.0))])
        .await
        .unwrap();
    let url = admin.server.url("/admin/api/logs/stream");
    let mut response = admin
        .server
        .http
        .get(url)
        .bearer_auth(&admin.token)
        .send()
        .await
        .unwrap();
    assert_eq!(response.headers()["content-type"], "text/event-stream");
    assert_eq!(next_event(&mut response).await["items"], json!([]));
    admin
        .server
        .app
        .db
        .add_requests(&[record(now_ms(), Some("a1"), Some(100.0))])
        .await
        .unwrap();
    let next = next_event(&mut response).await;
    assert_eq!(next["items"].as_array().unwrap().len(), 1);
    admin.server.app.shutdown.send_replace(true);
    response.text().await.unwrap();
}

#[tokio::test]
async fn the_log_stream_sends_more_than_one_page_of_new_entries() {
    let admin = Admin::start().await;
    for _ in 0..600 {
        admin
            .server
            .app
            .db
            .add_requests(&[record(now_ms(), Some("a1"), Some(100.0))])
            .await
            .unwrap();
    }
    let url = admin.server.url("/admin/api/logs/stream?after=0");
    let mut response = admin
        .server
        .http
        .get(url)
        .bearer_auth(&admin.token)
        .send()
        .await
        .unwrap();
    let mut total = 0;
    loop {
        let items = next_event(&mut response).await;
        total += items["items"].as_array().unwrap().len();
        if items["items"].as_array().unwrap().len() < 500 {
            break;
        }
    }
    assert_eq!(total, 600);
    admin.server.app.shutdown.send_replace(true);
    response.text().await.unwrap();
}

#[tokio::test]
async fn the_log_stream_filters_and_resumes_from_the_last_event_id() {
    let admin = Admin::start().await;
    let open = |last_event_id: Option<&str>| {
        let mut request = admin
            .server
            .http
            .get(admin.server.url("/admin/api/logs/stream?target=a1"))
            .bearer_auth(&admin.token);
        if let Some(id) = last_event_id {
            request = request.header("last-event-id", id);
        }
        request.send()
    };
    let mut response = open(None).await.unwrap();
    assert_eq!(next_event(&mut response).await["items"], json!([]));
    // A request on another target is not sent.
    admin
        .server
        .app
        .db
        .add_requests(&[record(now_ms(), Some("b1"), Some(100.0))])
        .await
        .unwrap();
    assert_eq!(next_event(&mut response).await["items"], json!([]));
    admin
        .server
        .app
        .db
        .add_requests(&[record(now_ms(), Some("a1"), Some(100.0))])
        .await
        .unwrap();
    let mut event = Vec::new();
    while !event.ends_with(b"\n\n") {
        event.extend_from_slice(&response.chunk().await.unwrap().unwrap());
    }
    let text = String::from_utf8(event).unwrap();
    let id = text
        .lines()
        .find(|line| line.starts_with("id: "))
        .unwrap()
        .trim_start_matches("id: ")
        .to_owned();
    assert!(text.contains("\"target\":\"a1\""), "{text}");
    drop(response);
    // Reconnecting resumes after that event instead of replaying it.
    admin
        .server
        .app
        .db
        .add_requests(&[record(now_ms(), Some("a1"), Some(200.0))])
        .await
        .unwrap();
    let mut response = open(Some(&id)).await.unwrap();
    let mut event = Vec::new();
    while !event.ends_with(b"\n\n") {
        event.extend_from_slice(&response.chunk().await.unwrap().unwrap());
    }
    let text = String::from_utf8(event).unwrap();
    assert!(text.contains("200.0"), "{text}");
    assert!(!text.contains("100.0"), "{text}");
    admin.server.app.shutdown.send_replace(true);
    response.text().await.unwrap();
}

#[tokio::test]
async fn the_log_stream_advances_past_entries_its_filter_excludes() {
    let admin = Admin::start().await;
    // Already logged, but on another target: the stream must move past it
    // instead of rescanning it on every tick.
    admin
        .server
        .app
        .db
        .add_requests(&[record(now_ms(), Some("b1"), Some(100.0))])
        .await
        .unwrap();
    let url = admin.server.url("/admin/api/logs/stream?target=a1&after=0");
    let mut response = admin
        .server
        .http
        .get(url)
        .bearer_auth(&admin.token)
        .send()
        .await
        .unwrap();
    assert_eq!(response.headers()["content-type"], "text/event-stream");
    let (id, first) = next_event_with_id(&mut response).await;
    assert_eq!(first["items"], json!([]));
    // The first entry in a fresh database has id 1, and the event id is
    // the cursor, so it has advanced over the excluded entry.
    assert_eq!(id.as_deref(), Some("1"));
    admin
        .server
        .app
        .db
        .add_requests(&[record(now_ms(), Some("a1"), Some(200.0))])
        .await
        .unwrap();
    let (id, next) = next_event_with_id(&mut response).await;
    assert_eq!(id.as_deref(), Some("2"));
    assert_eq!(next["items"].as_array().unwrap().len(), 1);
    assert_eq!(next["items"][0]["target"], "a1");
    admin.server.app.shutdown.send_replace(true);
    response.text().await.unwrap();
}

#[tokio::test]
async fn the_log_stream_ends_when_the_session_ends() {
    let admin = Admin::start().await;
    let open = |token: &str| {
        admin
            .server
            .http
            .get(admin.server.url("/admin/api/logs/stream"))
            .bearer_auth(token)
            .send()
    };
    let mut response = open(&admin.token).await.unwrap();
    assert_eq!(next_event(&mut response).await["items"], json!([]));
    assert_eq!(admin.post("/logout", Value::Null).await.0, 204);
    response.text().await.unwrap();

    // A fresh session ends just the same when the admin is disabled.
    let admin_user = admin
        .server
        .app
        .db
        .user_by_name("viliam")
        .await
        .unwrap()
        .unwrap();
    let token = admin.server.app.sessions.issue(&admin_user, 60).unwrap();
    let mut response = open(&token).await.unwrap();
    assert_eq!(next_event(&mut response).await["items"], json!([]));
    admin
        .server
        .app
        .db
        .set_user_disabled("viliam", true)
        .await
        .unwrap();
    response.text().await.unwrap();
}

#[tokio::test]
async fn stats_are_averaged_over_steps_by_request_count() {
    let admin = Admin::start().await;
    let db = &admin.server.app.db;
    let start = minute_of(now_ms()) - 60 * MINUTE_MS;
    db.add_requests(&[
        record(start, Some("a1"), Some(100.0)),
        record(start + MINUTE_MS, Some("a1"), Some(200.0)),
        record(start + MINUTE_MS + 1, Some("a1"), Some(300.0)),
        record(start + 2 * MINUTE_MS, Some("a1"), None),
        record(start, Some("b1"), Some(1.0)),
    ])
    .await
    .unwrap();
    db.roll_up(now_ms()).await.unwrap();

    let query = format!("/stats?from={start}&target=a1&step={}", 2 * MINUTE_MS);
    let stats = admin.get(&query).await;
    let points = stats["points"].as_array().unwrap();
    assert_eq!(points.len(), 2);
    assert_eq!(points[0]["ts"], start);
    assert_eq!(points[0]["requests"], 3);
    assert_eq!(points[0]["prefill_avg"], 200.0);
    assert_eq!(points[0]["prefill_count"], 3);
    assert_eq!(points[0]["ttft_p50"], 50.0);
    assert_eq!(points[1]["ts"], start + 2 * MINUTE_MS);
    assert_eq!(points[1]["prefill_avg"], Value::Null);

    let count = async |query: &str| {
        let stats = admin.get(&format!("/stats?from={start}&{query}")).await;
        stats["points"].as_array().unwrap().len()
    };
    assert_eq!(count("model=model-a").await, 4);
    assert_eq!(count("model=model-b").await, 0);
    let to = start + MINUTE_MS;
    assert_eq!(count(&format!("to={to}")).await, 2);
    let refused = admin.call(Method::GET, "/stats?step=1", Value::Null).await;
    assert_eq!(refused.0, 400);
}

#[tokio::test]
async fn throughput_adds_up_requests_that_ran_together() {
    let admin = Admin::start().await;
    let start = minute_of(now_ms()) - 10 * MINUTE_MS + 30_000;
    let mut together = Vec::new();
    for (target, speed) in [("a1", 100_u32), ("a2", 100), ("openrouter:personal", 500)] {
        let mut record = record(start, Some(target), Some(speed.into()));
        record.duration_ms = 2000;
        record.sample.ttft_ms = Some(1000);
        record.sample.completion_tokens = Some(speed);
        record.sample.tg_tps = Some(speed.into());
        together.push(record);
    }
    admin.server.app.db.add_requests(&together).await.unwrap();

    let found = admin.get("/throughput").await;
    let lines = found["lines"].as_array().unwrap();
    assert_eq!(lines.len(), 3);
    assert_eq!(lines[0]["target"], "a1");
    assert_eq!(lines[0]["overall"], json!({"prefill": 100.0, "tg": 100.0}));
    // The two backends add up, and OpenRouter is not a local one.
    assert_eq!(
        found["total"]["overall"],
        json!({"prefill": 200.0, "tg": 200.0})
    );
    assert_eq!(found["total"]["points"].as_array().unwrap().len(), 1);

    let by_model = admin.get("/throughput?by=model").await;
    assert_eq!(by_model["lines"][0]["model"], "model-a");
    assert_eq!(by_model["lines"][0]["overall"]["tg"], 200.0);
    let (status, _) = admin
        .call(Method::GET, "/throughput?by=key", Value::Null)
        .await;
    assert_eq!(status, 400);
}

#[tokio::test]
async fn logs_are_filtered_and_paged() {
    let admin = Admin::start().await;
    let mut failed = record(5000, None, None);
    failed.status = 429;
    failed.error = Some("busy".into());
    failed.api_key_id = "phone".into();
    let mut records: Vec<_> = (2..=4)
        .map(|i| record(i * 1000, Some("a1"), None))
        .collect();
    records.push(failed);
    admin.server.app.db.add_requests(&records).await.unwrap();

    let first = admin.get("/logs?limit=3").await;
    let ids = |page: &Value| -> Vec<i64> {
        let items = page["items"].as_array().unwrap().iter();
        items.map(|item| item["id"].as_i64().unwrap()).collect()
    };
    assert_eq!(ids(&first), [4, 3, 2]);
    assert_eq!(first["items"][0]["error"], "busy");
    let second = admin
        .get(&format!("/logs?limit=3&before={}", first["next"]))
        .await;
    assert_eq!(ids(&second), [1]);
    assert_eq!(second["next"], Value::Null);

    for (query, expected) in [
        ("key=phone", vec![4]),
        ("key=laptop&target=a1", vec![3, 2, 1]),
        ("target=b1", vec![]),
        ("model=model-a", vec![3, 2, 1]),
        ("model=default", vec![4, 3, 2, 1]),
        ("status=error", vec![4]),
        ("status=ok", vec![3, 2, 1]),
        ("status=429", vec![4]),
        ("route=primary", vec![3, 2, 1]),
        // The time a request arrived, a second before it finished here.
        ("from=2000&to=4000", vec![3, 2]),
    ] {
        assert_eq!(
            ids(&admin.get(&format!("/logs?{query}")).await),
            expected,
            "{query}"
        );
    }
    let (status, _) = admin.call(Method::GET, "/logs?status=x", Value::Null).await;
    assert_eq!(status, 400);
}

#[tokio::test]
async fn backend_events_are_listed_newest_first() {
    let admin = Admin::start().await;
    let db = &admin.server.app.db;
    db.add_backend_event("a1", "down", Some("refused"))
        .await
        .unwrap();
    db.add_backend_event("b1", "down", None).await.unwrap();
    db.add_backend_event("a1", "up", None).await.unwrap();
    let events = admin.get("/backend-events?backend=a1").await;
    assert_eq!(events["items"][0]["kind"], "up");
    assert_eq!(events["items"][1]["detail"], "refused");
    assert_eq!(events["items"].as_array().unwrap().len(), 2);
    assert_eq!(
        admin.get("/backend-events?limit=1").await["items"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
}

#[tokio::test]
async fn live_slot_usage_names_the_holder() {
    let mock = Mock::start().await;
    mock.hold(true);
    let url = mock.url();
    let admin = Admin::on(TestServer::start(|c| c.backends[2].base_url = url).await).await;
    let running = admin
        .server
        .post("/v1/messages", &chat("model-b", true))
        .await;
    let holder = json!([{
        "api_key_id": "laptop", "name": "Laptop", "backend_id": "b1", "model": "model-b", "slots": 1,
    }]);
    let live = admin.get("/slot-usage/live").await;
    assert_eq!(live["holders"], holder);
    let backend = &live["backends"][2];
    assert_eq!(
        (&backend["slots"], &backend["free"]),
        (&json!(4), &json!(3))
    );
    assert_eq!(admin.get("/overview").await["holders"], holder);
    drop(running);
}

#[tokio::test]
async fn slot_usage_adds_up_for_every_step_and_counts_idle_time() {
    let admin = Admin::start().await;
    let start = minute_of(now_ms()) - 60 * MINUTE_MS;
    let row = |key: &str, minute: i64, slot_minutes: i64, peak| SlotMinute {
        api_key_id: key.into(),
        backend_id: "a1".into(),
        model: "model-a".into(),
        minute: start + minute * MINUTE_MS,
        slot_ms: slot_minutes * MINUTE_MS,
        peak,
        requests: 1,
    };
    // One key was deleted and one never was in the config.
    let (_, phone) = admin.post("/keys", json!({"name": "Phone"})).await;
    assert_eq!(phone["id"], "phone");
    assert_eq!(admin.delete("/keys/phone").await, 204);
    let rows = [
        row("laptop", 0, 3, 4),
        row("laptop", 1, 1, 1),
        row("laptop", 9, 2, 2),
        row("phone", 0, 1, 1),
        row("gone", 0, 1, 1),
    ];
    admin.server.app.db.add_slot_minutes(&rows).await.unwrap();

    let to = start + 10 * MINUTE_MS;
    let get = async |minutes: i64, filter: &str| {
        let step = minutes * MINUTE_MS;
        let path = format!("/slot-usage?from={start}&to={to}&step={step}&{filter}");
        admin.get(&path).await
    };
    let close = |value: &Value, expected: f64| {
        let value = value.as_f64().unwrap();
        assert!((value - expected).abs() < 1e-9, "{value} is not {expected}");
    };
    for minutes in [1, 4, 10, 60] {
        let usage = get(minutes, "key=laptop").await;
        let item = &usage["items"][0];
        close(&item["avg_slots"], 0.6);
        close(&item["slot_hours"], 0.1);
        assert_eq!((&item["peak"], &item["requests"]), (&json!(4), &json!(3)));
    }
    let usage = get(4, "").await;
    let laptop = &usage["items"][1];
    let points = laptop["points"].as_array().unwrap();
    assert_eq!(points.len(), 2, "the idle step is left out");
    close(&points[0]["avg_slots"], 1.0);
    // The last step has only two minutes.
    assert_eq!(points[1]["ts"], start + 8 * MINUTE_MS);
    close(&points[1]["avg_slots"], 1.0);
    assert_eq!(
        usage["keys"],
        json!({
            "laptop": {"name": "Laptop", "deleted": false},
            "phone": {"name": "Phone", "deleted": true},
            "gone": {"name": "gone", "deleted": true},
        })
    );
    assert_eq!(
        get(1, "backend=a1&model=model-a").await["items"]
            .as_array()
            .unwrap()
            .len(),
        3
    );
    assert_eq!(get(1, "backend=b1").await["items"], json!([]));
}

/// Adds a user and returns their id and a session.
async fn add_user(admin: &Admin, fields: Value) -> (i64, String) {
    let (status, user) = admin.post("/users", fields).await;
    assert_eq!(status, 201, "{user}");
    (user["id"].as_i64().unwrap(), session_of(admin, &user).await)
}

async fn session_of(admin: &Admin, user: &Value) -> String {
    let app = &admin.server.app;
    let name = user["username"].as_str().unwrap();
    let user = app.db.user_by_name(name).await.unwrap().unwrap();
    app.sessions.issue(&user, 60).unwrap()
}

async fn as_user(
    admin: &Admin,
    token: &str,
    method: Method,
    path: &str,
    body: Value,
) -> (u16, Value) {
    let url = admin.server.url(&format!("/admin/api{path}"));
    let request = admin.server.http.request(method, url).bearer_auth(token);
    let response = request.json(&body).send().await.unwrap();
    let status = response.status().as_u16();
    let text = response.text().await.unwrap();
    (status, serde_json::from_str(&text).unwrap_or(Value::Null))
}

async fn models_with(admin: &Admin, key: &str) -> (u16, String) {
    let request = admin.server.http.get(admin.server.url("/v1/models"));
    let response = request.bearer_auth(key).send().await.unwrap();
    (response.status().as_u16(), response.text().await.unwrap())
}

fn bob() -> Value {
    json!({"username": "bob", "password": "a long password", "models": ["model-a"], "max_slots": 2})
}

#[tokio::test]
async fn a_standard_user_reaches_nothing_but_their_own() {
    let admin = Admin::start().await;
    let (id, token) = add_user(&admin, bob()).await;
    let (_, me) = as_user(&admin, &token, Method::GET, "/me", Value::Null).await;
    assert_eq!(
        (&me["username"], &me["role"]),
        (&json!("bob"), &json!("standard"))
    );

    // Every other route of the documented ones.
    let spec: Value = serde_json::from_str(include_str!("../../openapi/openapi.json")).unwrap();
    let mut refused = 0;
    for (path, item) in spec["paths"].as_object().unwrap() {
        let Some(path) = path.strip_prefix("/admin/api") else {
            continue;
        };
        let is_open = [
            "/login",
            "/login-options",
            "/oidc-login",
            "/oidc-callback",
            "/oidc-token",
            "/me",
            "/password",
            "/move",
            "/logout",
        ]
        .contains(&path);
        if is_open || path.starts_with("/my/") {
            continue;
        }
        let path = path.replace(concat!("{", "id}"), &id.to_string());
        for method in item.as_object().unwrap().keys() {
            let method = method.to_uppercase().parse().unwrap();
            let (status, _) = as_user(&admin, &token, method, &path, json!({})).await;
            assert_eq!(status, 403, "{path}");
            refused += 1;
        }
    }
    assert!(refused > 30, "{refused}");

    // Keys of others look as if they did not exist, also the one of the YAML file.
    let (_, other) = admin.post("/my/keys", json!({"name": "mine"})).await;
    assert_eq!(other["id"], "viliam-mine");
    for id in ["laptop", "viliam-mine", "nope"] {
        let path = format!("/my/keys/{id}");
        let changed = as_user(&admin, &token, Method::PATCH, &path, json!({"name": "x"})).await;
        let deleted = as_user(&admin, &token, Method::DELETE, &path, Value::Null).await;
        assert_eq!((changed.0, deleted.0), (404, 404), "{id}");
    }
    let (_, keys) = as_user(&admin, &token, Method::GET, "/my/keys", Value::Null).await;
    assert_eq!(keys["items"], json!([]));
}

async fn upload_with(admin: &Admin, key: &str, size: usize) -> u16 {
    use reqwest::multipart::{Form, Part};

    let file = Part::bytes(vec![1; size]).file_name("a.bin");
    let form = Form::new().part("file", file).text("purpose", "user_data");
    let request = admin.server.http.post(admin.server.url("/v1/files"));
    let response = request.bearer_auth(key).multipart(form).send().await;
    response.unwrap().status().as_u16()
}

#[tokio::test]
async fn new_keys_bring_a_user_no_more_space_for_files() {
    let admin = Admin::start().await;
    let mut bob = bob();
    bob["files"] = true.into();
    bob["max_storage_mb"] = 1.into();
    let (id, token) = add_user(&admin, bob).await;
    let mut keys = Vec::new();
    for name in ["one", "two"] {
        let body = json!({"name": name, "files": true});
        let (_, new) = as_user(&admin, &token, Method::POST, "/my/keys", body).await;
        keys.push(new["key"].as_str().unwrap().to_owned());
    }
    assert_eq!(upload_with(&admin, &keys[0], 600 << 10).await, 200);
    assert_eq!(upload_with(&admin, &keys[1], 600 << 10).await, 400);
    assert_eq!(upload_with(&admin, &keys[1], 400 << 10).await, 200);
    let used = admin.item("/keys", "bob-one").await["file_bytes"].take();
    assert_eq!(used, 600 << 10);
    let (_, mine) = as_user(&admin, &token, Method::GET, "/my/keys", Value::Null).await;
    assert_eq!(mine["max_storage_mb"], 1);
    let sizes: Vec<_> = mine["items"].as_array().unwrap().iter().collect();
    assert!(sizes.iter().any(|key| key["file_bytes"] == 400 << 10));
    // The files go with their key, and with the user.
    let db = &admin.server.app.db;
    let deleted = as_user(
        &admin,
        &token,
        Method::DELETE,
        "/my/keys/bob-one",
        Value::Null,
    )
    .await;
    assert_eq!(deleted.0, 204);
    assert_eq!(db.prune_files(0).await.unwrap(), 1);
    assert_eq!(admin.delete(&format!("/users/{id}")).await, 204);
    assert_eq!(db.prune_files(0).await.unwrap(), 1);
}

#[tokio::test]
async fn own_keys_stay_within_the_limits_of_the_user() {
    let admin = Admin::start().await;
    let (id, token) = add_user(&admin, bob()).await;
    for bad in [
        json!({"name": "a", "models": ["model-b"]}),
        json!({"name": "a", "max_slots": 3}),
        json!({"name": "a", "openrouter_account": "personal"}),
        json!({"name": "a", "openrouter_model": "expensive"}),
        json!({"name": "a", "mcp_servers": ["wiki"]}),
        json!({"name": "a", "max_storage_mb": 9999}),
        json!({"name": "a", "user": 1}),
        json!({"models": ["*"]}),
    ] {
        let (status, _) = as_user(&admin, &token, Method::POST, "/my/keys", bad.clone()).await;
        assert_eq!(status, 400, "{bad}");
    }
    let body = json!({"name": "Phone", "max_slots": 1});
    let (status, new) = as_user(&admin, &token, Method::POST, "/my/keys", body).await;
    assert_eq!((status, &new["id"]), (201, &json!("bob-phone")));
    let key = new["key"].as_str().unwrap();
    let path = "/my/keys/bob-phone";
    let wider = json!({"models": ["*", "model-b"]});
    assert_eq!(
        as_user(&admin, &token, Method::PATCH, path, wider).await.0,
        400
    );
    assert_eq!(admin.item("/keys", "bob-phone").await["user"], "bob");

    // The key says "all models", which means all that the user may use.
    let (status, models) = models_with(&admin, key).await;
    assert!(status == 200 && models.contains("model-a") && !models.contains("model-b"));
    let users = format!("/users/{id}");
    assert_eq!(
        admin.patch(&users, json!({"models": ["model-b"]})).await,
        204
    );
    let (_, models) = models_with(&admin, key).await;
    assert!(models.contains("model-b") && !models.contains("model-a"));

    // The other limits, as the router and the proxy ask for them.
    let limits = json!({
        "allow_model_fallback": false, "openrouter_fallback": false,
        "openrouter_account": "personal", "openrouter_model": "cheap",
    });
    assert_eq!(admin.patch(&users, limits).await, 204);
    let of_bob = || {
        let snapshot = admin.server.app.live.snapshot();
        let mut keys = snapshot.config().api_keys.iter();
        keys.find(|key| key.id == "bob-phone").cloned().unwrap()
    };
    // Both the key and its user have to allow searches.
    assert!(!of_bob().may_search_web());
    let search = json!({"web_search": true});
    let own = as_user(&admin, &token, Method::PATCH, path, search.clone()).await;
    assert_eq!(own.0, 204);
    assert!(!of_bob().may_search_web());
    assert_eq!(admin.patch(&users, search).await, 204);
    assert!(of_bob().may_search_web());
    let (_, mine) = as_user(&admin, &token, Method::GET, "/my/keys", Value::Null).await;
    assert_eq!(mine["web_search"], true);
    // The same goes for files.
    let files = json!({"files": true});
    let own = as_user(&admin, &token, Method::PATCH, path, files.clone()).await;
    assert!(own.0 == 204 && !of_bob().may_use_files());
    assert_eq!(admin.patch(&users, files).await, 204);
    assert!(of_bob().may_use_files());
    let (_, mine) = as_user(&admin, &token, Method::GET, "/my/keys", Value::Null).await;
    assert_eq!(
        (&mine["files"], &mine["max_storage_mb"]),
        (&json!(true), &json!(1024))
    );
    // The same goes for MCP servers.
    assert_eq!(mine["mcp_servers"], json!([]));
    let servers = json!({"mcp_servers": ["*"]});
    let own = as_user(&admin, &token, Method::PATCH, path, servers.clone()).await;
    assert!(own.0 == 204 && !of_bob().may_use_mcp("wiki"));
    assert_eq!(admin.patch(&users, servers).await, 204);
    assert!(of_bob().may_use_mcp("wiki"));
    let (_, mine) = as_user(&admin, &token, Method::GET, "/my/keys", Value::Null).await;
    assert_eq!(mine["mcp_servers"], json!(["wiki"]));
    let held = of_bob();
    assert!(!held.may_fall_back() && !held.may_use_openrouter());
    assert_eq!(held.openrouter_account().unwrap(), "personal");
    assert_eq!(held.openrouter_model().unwrap(), "cheap");
    // Limits are for standard users only.
    assert_eq!(admin.patch(&users, json!({"role": "admin"})).await, 204);
    let held = of_bob();
    assert!(held.may_fall_back() && held.may_use_openrouter() && held.allows("model-a"));

    for bad in [
        json!({"openrouter_account": "nope"}),
        json!({"max_slots": 0}),
        json!({"typo": 1}),
    ] {
        assert_eq!(admin.patch(&users, bad.clone()).await, 422, "{bad}");
    }
    assert_eq!(admin.patch(&users, json!({"models": ["nope"]})).await, 404);
}

#[tokio::test]
async fn scopes_and_expiry_are_set_by_admins_and_users() {
    let admin = Admin::start().await;
    let (_, token) = add_user(&admin, bob()).await;
    let end = now_ms() + 3_600_000;
    for (token, list) in [(&admin.token, "/keys"), (&token, "/my/keys")] {
        let send =
            async |method, path: &str, body| as_user(&admin, token, method, path, body).await;
        let item = async |id: &str| {
            let (_, keys) = send(Method::GET, list, Value::Null).await;
            let mut items = keys["items"].as_array().unwrap().iter();
            items.find(|item| item["id"] == id).cloned().unwrap()
        };
        let (_, plain) = send(Method::POST, list, json!({"name": "plain"})).await;
        let plain = item(plain["id"].as_str().unwrap()).await;
        assert_eq!(plain["scopes"], json!(["*"]));
        assert!(plain.as_object().unwrap()["expires_at"].is_null());

        let body = json!({"name": "chat", "scopes": ["chat", "images"], "expires_at": end});
        let (status, new) = send(Method::POST, list, body).await;
        assert_eq!(status, 201, "{new}");
        let id = new["id"].as_str().unwrap();
        let path = format!("{list}/{id}");
        let key = item(id).await;
        assert_eq!(key["scopes"], json!(["chat", "images"]));
        assert_eq!(key["expires_at"], end);

        for (bad, status) in [
            (json!({"scopes": ["admin"]}), 422),
            (json!({"expires_at": "tomorrow"}), 422),
            (json!({"expires_at": now_ms() - 1}), 400),
            // Seconds.
            (json!({"expires_at": end / 1000}), 400),
        ] {
            let (found, _) = send(Method::PATCH, &path, bad.clone()).await;
            assert_eq!(found, status, "{bad}");
        }
        let clear = json!({"scopes": ["*"], "expires_at": null});
        assert_eq!(send(Method::PATCH, &path, clear).await.0, 204);
        let key = item(id).await;
        assert_eq!(key["scopes"], json!(["*"]));
        assert!(key["expires_at"].is_null());
    }
}

#[tokio::test]
async fn all_keys_of_a_user_share_their_slots() {
    let mock = Mock::start().await;
    mock.hold(true);
    let url = mock.url();
    let server = TestServer::start(|c| {
        c.routing.openrouter_fallback = false;
        for backend in &mut c.backends {
            backend.base_url.clone_from(&url);
        }
    })
    .await;
    let admin = Admin::on(server).await;
    let (_, token) = add_user(&admin, bob()).await;
    let mut keys = Vec::new();
    for name in ["a", "b", "c"] {
        let body = json!({"name": name});
        let (_, new) = as_user(&admin, &token, Method::POST, "/my/keys", body).await;
        keys.push(new["key"].as_str().unwrap().to_owned());
    }
    let ask = |key: &str| {
        let url = admin.server.url("/v1/messages");
        let request = admin.server.http.post(url).bearer_auth(key);
        request.json(&chat("model-a", true)).send()
    };
    let first = ask(&keys[0]).await.unwrap();
    let second = ask(&keys[1]).await.unwrap();
    assert_eq!(
        (first.status(), second.status()),
        (reqwest::StatusCode::OK, reqwest::StatusCode::OK)
    );
    let third = ask(&keys[2]).await.unwrap();
    assert!(!third.status().is_success(), "{}", third.status());
    drop((first, second));
}

#[tokio::test]
async fn keys_stop_with_their_user() {
    let admin = Admin::start().await;
    let (id, token) = add_user(&admin, bob()).await;
    let body = json!({"name": "a"});
    let (_, new) = as_user(&admin, &token, Method::POST, "/my/keys", body).await;
    let key = new["key"].as_str().unwrap();
    let user = format!("/users/{id}");
    assert_eq!(models_with(&admin, key).await.0, 200);
    assert_eq!(admin.patch(&user, json!({"enabled": false})).await, 204);
    assert_eq!(models_with(&admin, key).await.0, 401);
    let me = as_user(&admin, &token, Method::GET, "/me", Value::Null).await;
    assert_eq!(me.0, 401);
    assert_eq!(admin.patch(&user, json!({"enabled": true})).await, 204);
    assert_eq!(models_with(&admin, key).await.0, 200);

    // A request of the past, and one of somebody else.
    let start = minute_of(now_ms()) - 10 * MINUTE_MS;
    let mut own = record(start, Some("a1"), Some(100.0));
    own.api_key_id = "bob-a".into();
    let foreign = record(start, Some("a1"), Some(777.0));
    admin
        .server
        .app
        .db
        .add_requests(&[own, foreign])
        .await
        .unwrap();
    let token = session_of(&admin, &json!({"username": "bob"})).await;
    assert_eq!(
        as_user(
            &admin,
            &token,
            Method::DELETE,
            "/my/keys/bob-a",
            Value::Null
        )
        .await
        .0,
        204
    );
    assert_eq!(models_with(&admin, key).await.0, 401);
    let path = format!("/my/usage/performance?from={start}");
    let (_, usage) = as_user(&admin, &token, Method::GET, &path, Value::Null).await;
    assert_eq!(usage["points"].as_array().unwrap().len(), 1);
    assert_eq!(usage["points"][0]["prefill_avg"], 100.0);
    let (_, busy) = as_user(&admin, &token, Method::GET, "/my/usage/models", Value::Null).await;
    assert_eq!(busy["models"][0]["allowed"], true);
    assert_eq!(busy["models"][1]["allowed"], false);

    let body = json!({"name": "b"});
    let (_, new) = as_user(&admin, &token, Method::POST, "/my/keys", body).await;
    let key = new["key"].as_str().unwrap();
    assert_eq!(admin.delete(&user).await, 204);
    assert_eq!(models_with(&admin, key).await.0, 401);
    // Somebody new with the same name gets neither the keys nor their history.
    let (_, token) = add_user(&admin, bob()).await;
    let (_, keys) = as_user(&admin, &token, Method::GET, "/my/keys", Value::Null).await;
    assert_eq!(keys["items"], json!([]));
    let (_, usage) = as_user(&admin, &token, Method::GET, &path, Value::Null).await;
    assert_eq!(usage["points"], json!([]));
    assert_eq!(
        admin.get("/logs?key=bob-a").await["items"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
}

#[tokio::test]
async fn a_key_of_the_file_is_not_changed_by_a_users_key_with_its_id() {
    let admin = Admin::start().await;
    let (id, _) = add_user(&admin, bob()).await;
    let row = crate::db::ApiKeyRow {
        id: "laptop".into(),
        key_sha256: Some("a".repeat(64)),
        patch: serde_json::from_value(json!({"name": "stolen"})).unwrap(),
        user_id: Some(id),
        ..crate::db::ApiKeyRow::default()
    };
    let live = &admin.server.app.live;
    let snapshot = live
        .change(&[crate::db::Change::PutKey(row)])
        .await
        .unwrap();
    let [laptop] = &snapshot.config().api_keys[..] else {
        panic!("expected one key");
    };
    assert!(laptop.user.is_none() && laptop.name != "stolen");
}

#[tokio::test]
async fn admins_manage_users_but_cannot_lock_themselves_out() {
    let admin = Admin::start().await;
    let own = admin.get("/me").await["id"].as_i64().unwrap();
    let own = format!("/users/{own}");
    for change in [json!({"role": "standard"}), json!({"enabled": false})] {
        assert_eq!(admin.patch(&own, change).await, 400);
    }
    assert_eq!(admin.delete(&own).await, 400);
    let password = json!({"password": "another password"});
    assert_eq!(
        admin
            .post(&format!("{own}/password"), password.clone())
            .await
            .0,
        400
    );

    for (bad, status) in [
        (
            json!({"username": "two words", "password": "a long password"}),
            400,
        ),
        (json!({"username": "eve", "password": "short"}), 400),
        (
            json!({"username": "viliam", "password": "a long password"}),
            409,
        ),
        (
            json!({"username": "eve", "password": "a long password", "role": "root"}),
            422,
        ),
        (
            json!({"username": "eve", "password": "a long password", "max_slots": 0}),
            422,
        ),
    ] {
        assert_eq!(admin.post("/users", bad.clone()).await.0, status, "{bad}");
    }
    assert_eq!(
        admin.patch("/users/999", json!({"enabled": true})).await,
        404
    );
    assert_eq!(admin.delete("/users/999").await, 404);

    // Another role or password ends the sessions.
    let (id, token) = add_user(&admin, bob()).await;
    let alive = async |token: &str| {
        as_user(&admin, token, Method::GET, "/me", Value::Null)
            .await
            .0
    };
    assert_eq!(
        admin
            .patch(&format!("/users/{id}"), json!({"max_slots": null}))
            .await,
        204
    );
    assert_eq!(alive(&token).await, 200);
    assert_eq!(
        admin
            .patch(&format!("/users/{id}"), json!({"role": "admin"}))
            .await,
        204
    );
    assert_eq!(alive(&token).await, 401);
    let token = session_of(&admin, &json!({"username": "bob"})).await;
    assert_eq!(
        as_user(&admin, &token, Method::GET, "/overview", Value::Null)
            .await
            .0,
        200
    );
    assert_eq!(
        admin
            .post(&format!("/users/{id}/password"), password)
            .await
            .0,
        204
    );
    assert_eq!(alive(&token).await, 401);

    let list = admin.get("/users").await;
    assert_eq!(list["items"][0]["username"], "bob");
    assert_eq!(list["items"][0]["models"], json!(["model-a"]));
    assert!(!list.to_string().contains("argon2"));
}
