//! Containers, and code of models that runs in them.

use reqwest::{
    Method,
    multipart::{Form, Part},
};

use super::*;
use crate::testing::{PLOT, SANDBOX_TOKEN, SandboxMock, files::zip};

/// llama-lb with the engine as the only backend, and a second key.
async fn with_sandbox(
    engine: &Searcher,
    sandbox: &SandboxMock,
    edit: impl FnOnce(&mut Config),
) -> TestServer {
    let (engine, sandbox) = (engine.url(), sandbox.url());
    TestServer::start(|c| {
        c.routing.openrouter_fallback = false;
        c.routing.model_fallback = false;
        c.backends.truncate(1);
        c.backends[0].base_url = engine;
        c.code_interpreter.url = Some(sandbox);
        c.code_interpreter.token = Some(Secret::new(SANDBOX_TOKEN));
        c.api_keys[0].files = true;
        c.api_keys[0].code_interpreter = true;
        let mut other = c.api_keys[0].clone();
        other.id = "other".to_owned();
        other.key_sha256 = crate::auth::api_key::hash("other");
        c.api_keys.push(other);
        edit(c);
    })
    .await
}

async fn call(
    server: &TestServer,
    key: &str,
    method: &str,
    path: &str,
    body: &Value,
) -> (u16, Value) {
    let method: Method = method.parse().unwrap();
    let has_body = method == Method::POST;
    let url = server.url(&format!("/v1/containers{path}"));
    let mut request = server.http.request(method, url).bearer_auth(key);
    if has_body {
        request = request.json(body);
    }
    let response = request.send().await.unwrap();
    let status = response.status().as_u16();
    (status, response.json().await.unwrap())
}

async fn done(server: &TestServer, method: &str, path: &str, body: &Value) -> Value {
    let (status, answer) = call(server, KEY, method, path, body).await;
    assert_eq!(status, 200, "{method} {path}: {answer}");
    answer
}

async fn get(server: &TestServer, path: &str) -> Value {
    done(server, "GET", path, &json!({})).await
}

/// A container that the client has made.
async fn made(server: &TestServer) -> String {
    let container = done(server, "POST", "", &json!({"name": "mine"})).await;
    container["id"].as_str().unwrap().to_owned()
}

async fn put(server: &TestServer, path: &str, name: &str, data: &[u8]) -> Value {
    let part = Part::bytes(data.to_vec()).file_name(name.to_owned());
    let form = Form::new().part("file", part).text("purpose", "user_data");
    let request = server.http.post(server.url(path)).multipart(form);
    let response = request.bearer_auth(KEY).send().await.unwrap();
    response.json().await.unwrap()
}

async fn upload(server: &TestServer, name: &str, data: &[u8]) -> String {
    let file = put(server, "/v1/files", name, data).await;
    file["id"].as_str().unwrap().to_owned()
}

fn auto(input: &Value) -> Value {
    json!({
        "model": "model-a", "input": input, "store": true,
        "tools": [{"type": "code_interpreter", "container": {"type": "auto"}}],
    })
}

/// A request that runs code in a container.
fn within(container: &str, code: &str) -> Value {
    json!({
        "model": "model-a", "input": format!("run: {code}"),
        "tools": [{"type": "code_interpreter", "container": container}],
    })
}

async fn respond(server: &TestServer, body: &Value) -> Value {
    let response = server.post("/v1/responses", body).await;
    let answer: Value = response.json().await.unwrap();
    assert_eq!(answer["status"], "completed", "{answer}");
    answer
}

async fn refused(server: &TestServer, body: &Value) -> (u16, String) {
    let response = server.post("/v1/responses", body).await;
    let status = response.status().as_u16();
    let body: Value = response.json().await.unwrap();
    let message = body["error"]["message"].as_str().unwrap_or_default();
    (status, message.to_owned())
}

/// The container and the output of the only call.
fn ran(response: &Value) -> (String, String) {
    let item = &response["output"][0];
    assert_eq!(item["type"], "code_interpreter_call", "{response}");
    let id = item["container_id"].as_str().unwrap().to_owned();
    let logs = item["outputs"][0]["logs"].as_str().unwrap_or_default();
    (id, logs.to_owned())
}

#[tokio::test]
async fn containers_belong_to_their_key() {
    let sandbox = SandboxMock::start().await;
    let engine = Searcher::start().await;
    let server = with_sandbox(&engine, &sandbox, |c| {
        c.code_interpreter.max_memory_mb = 4096;
    })
    .await;
    let body = json!({
        "name": "mine", "memory_limit": "4g",
        "expires_after": {"anchor": "last_active_at", "minutes": 5},
    });
    let new = done(&server, "POST", "", &body).await;
    let id = new["id"].as_str().unwrap();
    assert!(id.starts_with("cntr_"));
    assert_eq!(
        new,
        json!({
            "id": id, "object": "container", "name": "mine", "status": "running",
            "created_at": new["created_at"], "last_active_at": new["created_at"],
            "expires_after": {"anchor": "last_active_at", "minutes": 5}, "memory_limit": "4g",
        })
    );
    assert_eq!(sandbox.limits(id), (4096, 300));
    assert_eq!(get(&server, &format!("/{id}")).await, new);

    let files = format!("/{id}/files");
    let file = put(
        &server,
        &format!("/v1/containers{files}"),
        "../č.csv",
        b"1,2",
    )
    .await;
    let file_id = file["id"].as_str().unwrap();
    assert_eq!(file["path"], "/mnt/data/č.csv");
    assert_eq!(
        (&file["source"], &file["bytes"]),
        (&json!("user"), &json!(3))
    );
    let path = format!("{files}/{file_id}");
    assert_eq!(get(&server, &path).await, file);
    let url = format!("/v1/containers{path}/content");
    let content = server.get(&url).await;
    assert_eq!(
        content.headers()["content-type"],
        "application/octet-stream"
    );
    assert_eq!(&content.bytes().await.unwrap()[..], b"1,2");

    for (method, path) in [
        ("GET", format!("/{id}")),
        ("DELETE", format!("/{id}")),
        ("GET", files.clone()),
        ("POST", files.clone()),
        ("GET", path.clone()),
        ("DELETE", path.clone()),
        ("GET", format!("{path}/content")),
    ] {
        let (status, _) = call(&server, "other", method, &path, &json!({"file_id": "x"})).await;
        assert_eq!(status, 404, "{method} {path}");
    }
    let (_, list) = call(&server, "other", "GET", "", &json!({})).await;
    assert_eq!(list["data"], json!([]));

    let gone = done(&server, "DELETE", &path, &json!({})).await;
    assert_eq!(gone["object"], "container.file.deleted");
    assert_eq!(get(&server, &files).await["data"], json!([]));
    let gone = done(&server, "DELETE", &format!("/{id}"), &json!({})).await;
    assert_eq!(gone["object"], "container.deleted");
    assert_eq!(sandbox.ids(), [] as [String; 0]);
    let (status, _) = call(&server, KEY, "GET", &format!("/{id}"), &json!({})).await;
    assert_eq!(status, 404);
}

#[tokio::test]
async fn wrong_containers_are_refused() {
    let sandbox = SandboxMock::start().await;
    let engine = Searcher::start().await;
    let server = with_sandbox(&engine, &sandbox, |_| {}).await;
    for (more, expected) in [
        (json!({"name": ""}), "name"),
        (json!({"memory_limit": "2g"}), "memory_limit"),
        (json!({"memory_limit": "4g"}), "at most 1g"),
        (json!({"expires_after": {"minutes": 5}}), "expires_after"),
        (
            json!({"expires_after": {"anchor": "last_active_at", "minutes": 21}}),
            "expires_after",
        ),
    ] {
        let mut body = json!({"name": "a"});
        let more = more.as_object().unwrap().clone();
        body.as_object_mut().unwrap().extend(more);
        let (status, error) = call(&server, KEY, "POST", "", &body).await;
        let message = error["error"]["message"].as_str().unwrap();
        assert_eq!(status, 400, "{message}");
        assert!(message.contains(expected), "{message}");
    }
    let body = json!({"name": "a", "file_ids": ["file-x"]});
    let (status, _) = call(&server, KEY, "POST", "", &body).await;
    assert_eq!(status, 404);
    assert_eq!(sandbox.ids(), [] as [String; 0]);
}

#[tokio::test]
async fn containers_and_files_are_listed_in_pages() {
    let sandbox = SandboxMock::start().await;
    let engine = Searcher::start().await;
    let server = with_sandbox(&engine, &sandbox, |_| {}).await;
    let mut ids = Vec::new();
    for _ in 0..3 {
        ids.push(made(&server).await);
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    let ids_of = |page: &Value| -> Vec<String> {
        let data = page["data"].as_array().unwrap().iter();
        data.map(|one| one["id"].as_str().unwrap().to_owned())
            .collect()
    };
    let page = get(&server, "?order=asc&limit=2").await;
    assert_eq!(ids_of(&page), ids[..2]);
    assert_eq!(page["has_more"], true);
    let page = get(&server, &format!("?after={}", ids[1])).await;
    assert_eq!(ids_of(&page), ids[..1]);
    let (status, _) = call(&server, KEY, "GET", "?after=x", &json!({})).await;
    assert_eq!(status, 400);

    // What the code has written is there without a call that says so.
    let path = format!("/{}/files", ids[0]);
    respond(&server, &within(&ids[0], "write a|1\nwrite b/c|22")).await;
    let page = get(&server, &format!("{path}?order=asc")).await;
    let paths: Vec<_> = page["data"].as_array().unwrap().iter().collect();
    assert_eq!(paths[0]["path"], "/mnt/data/a");
    assert_eq!(paths[1]["path"], "/mnt/data/b/c");
    assert_eq!(paths[1]["source"], "assistant");
    let again = get(&server, &format!("{path}?order=asc")).await;
    assert_eq!(again, page);
}

#[tokio::test]
async fn a_model_runs_code() {
    let (engine, sandbox) = (Searcher::start().await, SandboxMock::start().await);
    // Its own Responses API does not know the sandbox.
    for has_responses in [false, true] {
        let server = with_sandbox(&engine, &sandbox, |c| {
            if has_responses {
                c.backends[0].api.push(Api::Responses);
            }
        })
        .await;
        let code = "set 42\nprint hi\nplot\nwrite out.txt|abc";
        let whole = respond(&server, &auto(&format!("run: {code}").into())).await;
        let (container, logs) = ran(&whole);
        assert_eq!(logs, "hi\n[Files written: /mnt/data/out.txt]");
        let item = &whole["output"][0];
        assert_eq!(item["code"], code);
        // Only what is a picture is shown as one.
        let image = json!({"type": "image", "url": format!("data:image/png;base64,{PLOT}")});
        assert_eq!(item["outputs"].as_array().unwrap()[1..], [image]);
        let citation = &whole["output"][1]["content"][0]["annotations"][0];
        assert_eq!(citation["type"], "container_file_citation");
        assert_eq!(citation["container_id"], *container);
        let file = citation["file_id"].as_str().unwrap();
        let url = format!("/v1/containers/{container}/files/{file}/content");
        assert_eq!(server.get(&url).await.text().await.unwrap(), "abc");
        let (path, chat) = engine.requests().pop().unwrap();
        assert_eq!(path, "/v1/chat/completions");
        let told = chat["messages"].as_array().unwrap().last().unwrap();
        assert!(told["content"].as_str().unwrap().starts_with("hi\n"));

        // The next request goes on in the same container, streamed or in the background.
        let mut next = auto(&"run: get".into());
        next["previous_response_id"] = whole["id"].clone();
        next["stream"] = true.into();
        let events = response_events(server.post("/v1/responses", &next).await).await;
        let added = events
            .iter()
            .find(|e| e["type"] == "response.output_item.added");
        assert_eq!(added.unwrap()["item"]["container_id"], *container);
        let last = &events.last().unwrap()["response"];
        assert_eq!(ran(last), (container.clone(), "42".to_owned()));

        next["stream"] = false.into();
        next["background"] = true.into();
        let mut task: Value = server
            .post("/v1/responses", &next)
            .await
            .json()
            .await
            .unwrap();
        let path = format!("/v1/responses/{}", task["id"].as_str().unwrap());
        for _ in 0..500 {
            if task["status"] != "queued" && task["status"] != "in_progress" {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
            task = server.get(&path).await.json().await.unwrap();
        }
        assert_eq!(ran(&task), (container, "42".to_owned()));
    }
}

#[tokio::test]
async fn an_expired_container_is_replaced_only_if_the_client_did_not_name_it() {
    let sandbox = SandboxMock::start().await;
    let engine = Searcher::start().await;
    let server = with_sandbox(&engine, &sandbox, |_| {}).await;
    let first = respond(&server, &auto(&"run: set 1".into())).await;
    let mine = made(&server).await;
    sandbox.forget();
    let mut next = auto(&"run: get\nread a".into());
    next["previous_response_id"] = first["id"].clone();
    let second = respond(&server, &next).await;
    let ((old, _), (new, logs)) = (ran(&first), ran(&second));
    assert_ne!(old, new);
    assert!(
        logs.starts_with("FileNotFoundError\n[This is a new container"),
        "{logs}"
    );
    assert_eq!(get(&server, &format!("/{old}")).await["status"], "expired");
    // Nothing ran in between.
    assert_eq!(sandbox.codes().len(), 2);

    // The gateway only learns that it is gone when it is used.
    let answer = respond(&server, &within(&mine, "print 1")).await;
    assert_eq!(answer["output"][0]["status"], "failed");
    let (status, message) = refused(&server, &within(&mine, "print 1")).await;
    assert_eq!(status, 400);
    assert!(message.contains("has expired"), "{message}");
    let (status, _) = call(&server, KEY, "GET", &format!("/{mine}/files"), &json!({})).await;
    assert_eq!(status, 404);
}

#[tokio::test]
async fn a_container_that_ended_does_not_end_the_response() {
    let sandbox = SandboxMock::start().await;
    let engine = Searcher::start().await;
    let server = with_sandbox(&engine, &sandbox, |c| {
        c.code_interpreter.timeout_secs = 7;
    })
    .await;
    let answer = respond(&server, &auto(&"run: crash".into())).await;
    let (container, logs) = ran(&answer);
    assert_eq!(answer["output"][0]["status"], "failed");
    assert!(logs.starts_with("it took too much memory."), "{logs}");
    let container = get(&server, &format!("/{container}")).await;
    assert_eq!(container["status"], "expired");
    let answer = respond(&server, &auto(&"run: slow".into())).await;
    assert_eq!(ran(&answer).1, "[The code was stopped after 7 seconds]");
}

#[tokio::test]
async fn files_of_the_conversation_are_in_the_container() {
    let (engine, sandbox) = (Searcher::start().await, SandboxMock::start().await);
    let server = with_sandbox(&engine, &sandbox, |_| {}).await;
    let long = "one line of text\n".repeat(10_000);
    let zipped = zip(&[("a.txt", "x")]);
    let (csv, archive, extra) = (
        upload(&server, "a.csv", long.as_bytes()).await,
        upload(&server, "b.zip", &zipped).await,
        upload(&server, "extra.txt", b"for the tool").await,
    );
    let part = |id: &str| json!({"type": "input_file", "file_id": id});
    let inline = json!({
        "type": "input_file", "filename": "a.csv",
        "file_data": format!("data:text/csv;base64,{}", STANDARD.encode("other")),
    });
    let text = json!({
        "type": "input_text",
        "text": "run: read a (2).csv\nread extra.txt\nwrite a (2).csv|changed",
    });
    let content = json!([part(&csv), part(&archive), inline, text]);
    let mut body = auto(&json!([{"role": "user", "content": content}]));
    body["tools"][0]["container"]["file_ids"] = json!([extra]);
    let first = respond(&server, &body).await;
    let (container, logs) = ran(&first);
    assert!(logs.starts_with("otherfor the tool"), "{logs}");
    let files = get(&server, &format!("/{container}/files")).await;
    assert_eq!(files["data"].as_array().unwrap().len(), 4);

    // The model knows the paths, and gets only a part of a long text.
    let (_, chat) = engine.requests().pop().unwrap();
    let asked = chat["messages"][0]["content"].to_string();
    assert!(asked.contains("[File: a.csv, for Python: /mnt/data/a.csv]"));
    assert!(asked.contains("[File: a.csv, for Python: /mnt/data/a (2).csv]"));
    assert!(asked.contains("cannot be shown as text"), "{asked}");
    assert!(asked.contains("bytes left out") && asked.len() < 120_000);

    // What the code has changed stays.
    let mut next = auto(&"run: read a (2).csv".into());
    next["previous_response_id"] = first["id"].clone();
    let second = respond(&server, &next).await;
    assert_eq!(ran(&second), (container, "changed".to_owned()));

    // The conversation goes on without the tool, but new files have to be readable then.
    let next = json!({
        "model": "model-a", "input": "And?", "previous_response_id": first["id"],
    });
    respond(&server, &next).await;
    let body =
        json!({"model": "model-a", "input": [{"role": "user", "content": [part(&archive)]}]});
    let (status, message) = refused(&server, &body).await;
    assert_eq!(status, 400, "{message}");
}

#[tokio::test]
async fn too_many_containers_end_those_that_no_client_made() {
    let sandbox = SandboxMock::start().await;
    let engine = Searcher::start().await;
    let server = with_sandbox(&engine, &sandbox, |c| {
        c.code_interpreter.max_containers = 2;
    })
    .await;
    let mine = made(&server).await;
    let (first, _) = ran(&respond(&server, &auto(&"run: print 1".into())).await);
    let (second, _) = ran(&respond(&server, &auto(&"run: print 2".into())).await);
    let mut ids = sandbox.ids();
    ids.sort();
    let mut expected = [mine.clone(), second.clone()];
    expected.sort();
    assert_eq!(ids, expected);
    assert_eq!(
        get(&server, &format!("/{first}")).await["status"],
        "expired"
    );

    // One that is at work is not ended.
    sandbox.hold(true);
    let body = auto(&"run: print 3".into());
    let waiting = server.post("/v1/responses", &body);
    let checks = async {
        eventually(|| sandbox.codes().len() == 3).await;
        let (status, error) = call(&server, KEY, "POST", "", &json!({"name": "b"})).await;
        sandbox.hold(false);
        (status, error)
    };
    let (answer, (status, error)) = tokio::join!(waiting, checks);
    assert_eq!(answer.status(), 200);
    assert_eq!(status, 502);
    let message = error["error"]["message"].as_str().unwrap();
    assert!(message.contains("2 containers already"), "{message}");

    // The same if the sandbox is full.
    done(&server, "DELETE", &format!("/{mine}"), &json!({})).await;
    sandbox.max(1);
    made(&server).await;
    assert_eq!(sandbox.ids().len(), 1);
    let (status, _) = call(&server, KEY, "POST", "", &json!({"name": "c"})).await;
    assert_eq!(status, 502);
}

#[tokio::test]
async fn own_containers_stay_here_and_others_go_on() {
    let (engine, cloud) = (Searcher::start().await, Mock::start().await);
    let sandbox = SandboxMock::start().await;
    let url = format!("{}/v1", cloud.url());
    let server = with_sandbox(&engine, &sandbox, |c| {
        c.routing.openrouter_fallback = true;
        c.openrouter.base_url = url;
    })
    .await;
    let mine = made(&server).await;
    engine.break_after(0);
    let response = server
        .post("/v1/responses", &within(&mine, "print 1"))
        .await;
    assert!(!response.status().is_success());
    assert_eq!(cloud.requests().len(), 0);

    // Code that ran does not run again somewhere else.
    engine.break_after(1);
    let response = server
        .post("/v1/responses", &auto(&"run: print 1".into()))
        .await;
    assert!(!response.status().is_success());
    assert_eq!((sandbox.codes().len(), cloud.requests().len()), (1, 0));

    // A container of the provider means something there.
    let response = server
        .post("/v1/responses", &within("cntr_cloud", "print 1"))
        .await;
    assert_eq!(response.status(), 200);
    let seen = cloud.requests().pop().unwrap();
    assert_eq!(seen.body["tools"][0]["container"], "cntr_cloud");
}

#[tokio::test]
async fn nothing_runs_without_permission_or_sandbox() {
    let (engine, sandbox) = (Searcher::start().await, SandboxMock::start().await);
    for (is_allowed, expected, of_route) in
        [(false, "may not use", 403), (true, "needs a sandbox", 502)]
    {
        let edit = |c: &mut Config| {
            c.api_keys[0].code_interpreter = is_allowed;
            if is_allowed {
                c.code_interpreter.url = None;
            }
        };
        let server = with_sandbox(&engine, &sandbox, edit).await;
        let body = auto(&"run: print 1".into());
        let (status, message) = refused(&server, &body).await;
        assert_eq!(status, 400);
        assert!(message.contains(expected), "{message}");
        let (status, _) = call(&server, KEY, "GET", "", &json!({})).await;
        assert_eq!(status, of_route);
        // An engine with an own tool may have it.
        let server = with_sandbox(&engine, &sandbox, |c| {
            edit(c);
            c.backends[0].api.push(Api::Responses);
        })
        .await;
        let mut body = body;
        body["store"] = false.into();
        assert_eq!(server.post("/v1/responses", &body).await.status(), 200);
        assert_eq!(engine.requests().pop().unwrap().0, "/v1/responses");
    }
    let server = with_sandbox(&engine, &sandbox, |_| {}).await;
    let mut body = auto(&"run: print 1".into());
    body["tools"][0]["container"]["memory_limit"] = "4g".into();
    let (status, message) = refused(&server, &body).await;
    assert_eq!(status, 400);
    assert!(message.contains("at most 1g"), "{message}");
    let (status, message) = refused(&server, &within("cntr_x", "print 1")).await;
    assert_eq!(status, 400);
    assert!(message.contains("no container \"cntr_x\""), "{message}");
    assert_eq!(sandbox.codes(), [] as [String; 0]);
}

#[tokio::test]
async fn a_sandbox_that_is_down_is_told_to_the_model() {
    let sandbox = SandboxMock::start().await;
    let engine = Searcher::start().await;
    let down = dead_url().await;
    let server = with_sandbox(&engine, &sandbox, |c| {
        c.code_interpreter.url = Some(down);
    })
    .await;
    let answer = respond(&server, &auto(&"run: print 1".into())).await;
    assert_eq!(answer["output"][0]["status"], "failed");
    let (_, chat) = engine.requests().pop().unwrap();
    let told = chat["messages"].as_array().unwrap().last().unwrap();
    assert_eq!(
        told["content"],
        "The sandbox failed: the sandbox did not answer"
    );
    let (status, _) = call(&server, KEY, "POST", "", &json!({"name": "a"})).await;
    assert_eq!(status, 502);
    assert_eq!(get(&server, "").await["data"], json!([]));
}
