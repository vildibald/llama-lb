//! Uploaded files, and files in messages.

use reqwest::multipart::{Form, Part};

use super::*;
use crate::testing::files::{docx, pdf};

/// All engines are the mock. The first two only have chats, the last one also Responses.
async fn with_files(mock: &Mock, edit: impl FnOnce(&mut Config)) -> TestServer {
    let url = mock.url();
    TestServer::start(|c| {
        c.routing.openrouter_fallback = false;
        c.routing.model_fallback = false;
        for backend in &mut c.backends {
            backend.base_url.clone_from(&url);
        }
        c.backends[2].api.push(Api::Responses);
        c.api_keys[0].files = true;
        let mut other = c.api_keys[0].clone();
        other.id = "other".to_owned();
        other.key_sha256 = crate::auth::api_key::hash("other");
        c.api_keys.push(other);
        edit(c);
    })
    .await
}

async fn send(server: &TestServer, name: &str, data: Vec<u8>, more: &[(&str, &str)]) -> Value {
    let mut form = Form::new().part("file", Part::bytes(data).file_name(name.to_owned()));
    for (name, value) in more {
        form = form.text((*name).to_owned(), (*value).to_owned());
    }
    let request = server.http.post(server.url("/v1/files")).multipart(form);
    let response = request.bearer_auth(KEY).send().await.unwrap();
    let status = response.status().as_u16();
    let mut body: Value = response.json().await.unwrap();
    if status != 200 {
        body["status"] = status.into();
    }
    body
}

async fn upload(server: &TestServer, name: &str, data: impl Into<Vec<u8>>) -> String {
    let file = send(server, name, data.into(), &[("purpose", "user_data")]).await;
    file["id"].as_str().unwrap().to_owned()
}

async fn delete(server: &TestServer, id: &str) -> StatusCode {
    let url = server.url(&format!("/v1/files/{id}"));
    let request = server.http.delete(url).bearer_auth(KEY);
    request.send().await.unwrap().status()
}

fn about(model: &str, part: &Value) -> Value {
    let text = json!({"type": "input_text", "text": "What is this?"});
    json!({"model": model, "input": [{"role": "user", "content": [part, text]}]})
}

fn file(id: &str) -> Value {
    json!({"type": "input_file", "file_id": id})
}

async fn refusal(server: &TestServer, body: &Value) -> (u16, String) {
    let response = server.post("/v1/responses", body).await;
    let status = response.status().as_u16();
    let body: Value = response.json().await.unwrap();
    let message = body["error"]["message"].as_str().unwrap_or_default();
    (status, message.to_owned())
}

#[tokio::test]
async fn files_are_kept_for_their_key_until_they_are_deleted() {
    let server = with_files(&Mock::start().await, |_| {}).await;
    let page = b"<script>alert(1)</script>";
    let more = [
        ("purpose", "assistants"),
        ("expires_after[anchor]", "created_at"),
        ("expires_after[seconds]", "3600"),
    ];
    let new = send(&server, "../Žltá.html", page.to_vec(), &more).await;
    let id = new["id"].as_str().unwrap();
    assert!(id.starts_with("file-"));
    let created_at = new["created_at"].as_i64().unwrap();
    assert!((now_ms() / 1000 - created_at) < 60);
    assert_eq!(
        new,
        json!({
            "id": id, "object": "file", "bytes": page.len(), "created_at": created_at,
            "expires_at": created_at + 3600, "filename": "Žltá.html", "purpose": "assistants",
            "status": "processed", "status_details": null,
        })
    );
    let path = format!("/v1/files/{id}");
    let found: Value = server.get(&path).await.json().await.unwrap();
    assert_eq!(found, new);

    let content = server.get(&format!("{path}/content")).await;
    // A browser must not show it.
    let headers = content.headers().clone();
    assert_eq!(headers["content-type"], "application/octet-stream");
    assert_eq!(headers["x-content-type-options"], "nosniff");
    let disposition = headers["content-disposition"].to_str().unwrap();
    assert!(disposition.starts_with("attachment;"), "{disposition}");
    assert_eq!(&content.bytes().await.unwrap()[..], page);

    for (method, path) in [
        ("GET", path.clone()),
        ("GET", format!("{path}/content")),
        ("DELETE", path.clone()),
    ] {
        let request = server
            .http
            .request(method.parse().unwrap(), server.url(&path));
        let response = request.bearer_auth("other").send().await.unwrap();
        assert_eq!(response.status(), 404, "{method} {path}");
    }
    let list = server.http.get(server.url("/v1/files"));
    let list = list.bearer_auth("other").send().await.unwrap();
    assert_eq!(list.json::<Value>().await.unwrap()["data"], json!([]));

    assert_eq!(delete(&server, id).await, 200);
    assert_eq!(delete(&server, id).await, 404);
    assert_eq!(server.get(&path).await.status(), 404);
}

#[tokio::test]
async fn files_are_listed_in_pages() {
    let server = with_files(&Mock::start().await, |_| {}).await;
    let mut ids = Vec::new();
    for n in 0..5 {
        ids.push(upload(&server, "a.txt", format!("{n}")).await);
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    let list = async |query: String| -> Value {
        let response = server.get(&format!("/v1/files?{query}")).await;
        response.json().await.unwrap()
    };
    let ids_of = |page: &Value| -> Vec<String> {
        let data = page["data"].as_array().unwrap().iter();
        data.map(|file| file["id"].as_str().unwrap().to_owned())
            .collect()
    };
    let first = list("limit=2&order=asc".to_owned()).await;
    assert_eq!(
        (ids_of(&first), &first["has_more"]),
        (ids[..2].to_vec(), &json!(true))
    );
    assert_eq!(first["last_id"], ids[1]);
    let rest = list(format!("order=asc&after={}", ids[1])).await;
    assert_eq!(
        (ids_of(&rest), &rest["has_more"]),
        (ids[2..].to_vec(), &json!(false))
    );
    let newest = list("limit=1".to_owned()).await;
    assert_eq!(ids_of(&newest), ids[4..]);
    assert_eq!(list("purpose=vision".to_owned()).await["data"], json!([]));
    for bad in ["limit=0", "limit=10001", "order=x", "after=x", "typo=1"] {
        let response = server.get(&format!("/v1/files?{bad}")).await;
        assert_eq!(response.status(), 400, "{bad}");
    }
}

#[tokio::test]
async fn uploads_need_a_permission_a_purpose_and_space() {
    let server = with_files(&Mock::start().await, |c| {
        c.files.max_file_mb = 1;
        c.files.max_storage_mb = 2;
    })
    .await;
    let mib = 1 << 20;
    for (size, more, status) in [
        (1, &[][..], 400),
        (1, &[("purpose", "nope")], 400),
        (
            1,
            &[("purpose", "vision"), ("expires_after[seconds]", "3600")],
            400,
        ),
        (
            1,
            &[
                ("purpose", "vision"),
                ("expires_after[anchor]", "created_at"),
                ("expires_after[seconds]", "60"),
            ],
            400,
        ),
        (mib + 1, &[("purpose", "vision")], 413),
        (3 * mib, &[("purpose", "vision")], 413),
    ] {
        let answer = send(&server, "a.bin", vec![1; size], more).await;
        assert_eq!(answer["status"], status, "{more:?}: {answer}");
    }
    let response = server
        .post("/v1/files", &json!({"purpose": "vision"}))
        .await;
    assert_eq!(response.status(), 400);

    let uploads = (0..5).map(|_| send(&server, "a.bin", vec![1; mib], &[("purpose", "vision")]));
    let answers = futures::future::join_all(uploads).await;
    let refused = answers.iter().filter(|answer| answer["status"] == 400);
    assert_eq!(refused.count(), 3);

    let server = with_files(&Mock::start().await, |c| c.api_keys[0].files = false).await;
    let answer = send(&server, "a.txt", vec![1], &[("purpose", "vision")]).await;
    assert_eq!(answer["status"], 403);
    assert_eq!(server.get("/v1/files").await.status(), 403);
    let (status, _) = refusal(&server, &about("model-a", &file("file-x"))).await;
    assert_eq!(status, 403);
}

#[tokio::test]
async fn every_backend_gets_the_text_of_an_uploaded_file() {
    let mock = Mock::start().await;
    let server = with_files(&mock, |_| {}).await;
    let id = upload(&server, "report.pdf", pdf(&["Revenue was 42"])).await;
    let told = "\n\n[File: report.pdf]\nRevenue was 42\n[End of file]\n\n";
    for stream in [false, true] {
        for (model, path, part) in [
            (
                "model-a",
                "/v1/chat/completions",
                json!({"type": "text", "text": told}),
            ),
            (
                "model-b",
                "/v1/responses",
                json!({"type": "input_text", "text": told}),
            ),
        ] {
            let mut body = about(model, &file(&id));
            body["stream"] = stream.into();
            response_to(&server, &body).await;
            let seen = mock.requests().pop().unwrap();
            assert_eq!(seen.path, path);
            let messages = &seen.body[if model == "model-a" {
                "messages"
            } else {
                "input"
            }];
            assert_eq!(messages[0]["content"][0], part);
        }
    }
    // Also in the results of functions.
    let body = json!({"model": "model-b", "input": [
        {"type": "function_call", "call_id": "1", "name": "get", "arguments": "{}"},
        {"type": "function_call_output", "call_id": "1", "output": [file(&id)]},
    ]});
    response_to(&server, &body).await;
    let seen = mock.requests().pop().unwrap();
    assert_eq!(seen.body["input"][1]["output"][0]["text"], told);
    // Counting tokens too.
    let body = about("model-b", &file(&id));
    server.post("/v1/responses/input_tokens", &body).await;
    let seen = mock.requests().pop().unwrap();
    assert_eq!(seen.path, "/v1/responses/input_tokens");
    assert_eq!(seen.body["input"][0]["content"][0]["text"], told);
}

#[tokio::test]
async fn openrouter_gets_the_text_too() {
    let cloud = Mock::start().await;
    let server = only_openrouter(&cloud, |c| c.api_keys[0].files = true).await;
    let id = upload(&server, "a.txt", "Ahoj").await;
    response_to(&server, &about("model-a", &file(&id))).await;
    let seen = cloud.requests().pop().unwrap();
    let part = &seen.body["input"][0]["content"][0];
    assert_eq!(part["text"], "\n\n[File: a.txt]\nAhoj\n[End of file]\n\n");
}

#[tokio::test]
async fn files_inside_of_a_request_are_only_read_for_chats() {
    let mock = Mock::start().await;
    // This needs no permission, because nothing is stored.
    let server = with_files(&mock, |c| c.api_keys[0].files = false).await;
    let word = docx("<w:p><w:r><w:t>Zmluva</w:t></w:r></w:p>");
    let data = STANDARD.encode(word);
    for data in [
        format!("data:application/octet-stream;base64,{data}"),
        data.clone(),
    ] {
        let part = json!({"type": "input_file", "filename": "a.docx", "file_data": data});
        response_to(&server, &about("model-a", &part)).await;
        let seen = mock.requests().pop().unwrap();
        let content = &seen.body["messages"][0]["content"];
        assert_eq!(
            content[0]["text"],
            "\n\n[File: a.docx]\nZmluva\n[End of file]\n\n"
        );
        response_to(&server, &about("model-b", &part)).await;
        let seen = mock.requests().pop().unwrap();
        assert_eq!(seen.body["input"][0]["content"][0]["file_data"], data);
    }
    for (part, why) in [
        (json!({"file_data": "%"}), "not valid base64"),
        (json!({"file_data": "AAAA"}), "not text"),
        (json!({"file_url": "http://10.0.0.1/a.pdf"}), "input_file"),
    ] {
        let mut part = part;
        part["type"] = "input_file".into();
        let (status, message) = refusal(&server, &about("model-a", &part)).await;
        assert!(status == 400 && message.contains(why), "{message}");
    }
}

#[tokio::test]
async fn pictures_can_be_uploaded() {
    let mock = Mock::start().await;
    let server = with_files(&mock, |_| {}).await;
    let picture = screenshot(8, 8);
    let data = STANDARD.decode(picture.split_once(',').unwrap().1).unwrap();
    let id = upload(&server, "a.png", data).await;
    let part = json!({"type": "input_image", "file_id": id, "detail": "low"});
    response_to(&server, &about("model-a", &part)).await;
    let seen = mock.requests().pop().unwrap();
    let image = &seen.body["messages"][0]["content"][0]["image_url"];
    assert_eq!(image, &json!({"url": picture, "detail": "low"}));

    let screen = json!({"type": "computer_screenshot", "file_id": id});
    let body = json!({"model": "model-a", "tools": [{"type": "computer"}], "input": [
        {"role": "user", "content": "Pay."},
        {"type": "computer_call", "id": "cu_1", "call_id": "1", "status": "completed",
         "actions": [{"type": "screenshot"}], "pending_safety_checks": []},
        {"type": "computer_call_output", "call_id": "1", "output": screen},
    ]});
    response_to(&server, &body).await;
    let seen = mock.requests().pop().unwrap();
    let messages = seen.body["messages"].as_array().unwrap();
    let last = &messages.last().unwrap()["content"][0];
    assert_eq!(last["image_url"]["url"], picture);

    // Each kind only takes what it is for.
    let (status, message) = refusal(&server, &about("model-a", &file(&id))).await;
    assert!(
        status == 400 && message.contains("input_image"),
        "{message}"
    );
    let text = upload(&server, "a.txt", "text").await;
    let part = json!({"type": "input_image", "file_id": text});
    let (status, message) = refusal(&server, &about("model-a", &part)).await;
    assert!(status == 400 && message.contains("no PNG"), "{message}");
}

#[tokio::test]
async fn a_conversation_goes_on_after_its_file_was_deleted() {
    let mock = Mock::start().await;
    let server = with_files(&mock, |_| {}).await;
    let id = upload(&server, "a.txt", "Ahoj").await;
    let mut body = about("model-a", &file(&id));
    body["store"] = true.into();
    let first = response_to(&server, &body).await;
    // The history has the file, and not its text.
    let path = format!(
        "/v1/responses/{}/input_items",
        first["id"].as_str().unwrap()
    );
    let items: Value = server.get(&path).await.json().await.unwrap();
    assert_eq!(items["data"][0]["content"][0]["file_id"], id);

    let next = json!({"model": "model-a", "input": "And?", "store": true,
        "previous_response_id": first["id"]});
    let told = async || {
        response_to(&server, &next).await;
        let seen = mock.requests().pop().unwrap();
        let text = &seen.body["messages"][0]["content"][0]["text"];
        text.as_str().unwrap().to_owned()
    };
    assert_eq!(told().await, "\n\n[File: a.txt]\nAhoj\n[End of file]\n\n");
    assert_eq!(delete(&server, &id).await, 200);
    assert_eq!(
        told().await,
        format!("\n\n[The file {id} is no longer available.]\n\n")
    );
    // A new message is another matter.
    let count = mock.requests().len();
    for background in [false, true] {
        body["background"] = background.into();
        let (status, message) = refusal(&server, &body).await;
        assert!(status == 400 && message.contains(&id), "{message}");
    }
    assert_eq!(mock.requests().len(), count);
}

#[tokio::test]
async fn background_responses_read_files() {
    let mock = Mock::start().await;
    let server = with_files(&mock, |_| {}).await;
    let id = upload(&server, "a.txt", "Ahoj").await;
    let mut body = about("model-a", &file(&id));
    body["background"] = true.into();
    let response = server.post("/v1/responses", &body).await;
    assert_eq!(response.status(), 200);
    eventually(|| !mock.requests().is_empty()).await;
    let seen = mock.requests().pop().unwrap();
    let content = &seen.body["messages"][0]["content"];
    assert_eq!(
        content[0]["text"],
        "\n\n[File: a.txt]\nAhoj\n[End of file]\n\n"
    );
}
