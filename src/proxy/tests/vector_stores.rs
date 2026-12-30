//! Vector stores, and searches in them.

use reqwest::{
    Method,
    multipart::{Form, Part},
};

use super::*;
use sqlx::types::Json as Stored;

use crate::{
    db::{Change, File, Kind, NewStoreFile, Override, Store, now_ms},
    proxy::embed,
    testing::files::pdf,
};

const MONEY: &str = "# Pay\n\nThe salary is paid on the 15th of every month.";
const DOG: &str = "# Pets\n\nEach puppy needs a vaccination before it may come to the office.";

/// llama-lb with the engine as the only backend for chats. `embedder` makes vectors for `model-b`.
async fn with_stores(
    engine: &Searcher,
    embedder: Option<&Embedder>,
    edit: impl FnOnce(&mut Config),
) -> TestServer {
    let (engine, embedder) = (engine.url(), embedder.map(Embedder::url));
    TestServer::start(|c| {
        c.routing.openrouter_fallback = false;
        c.routing.model_fallback = false;
        let of_b = c.backends.iter().position(|b| b.model == "model-b");
        let mut of_b = c.backends.remove(of_b.unwrap());
        c.backends.truncate(1);
        c.backends[0].base_url = engine;
        if let Some(url) = embedder {
            of_b.base_url = url;
            of_b.api = vec![Api::Embeddings];
            c.backends.push(of_b);
            c.file_search.embedding_model = Some("model-b".to_owned());
        }
        c.api_keys[0].files = true;
        let mut other = c.api_keys[0].clone();
        other.id = "other".to_owned();
        other.key_sha256 = crate::auth::api_key::hash("other");
        c.api_keys.push(other);
        edit(c);
    })
    .await
}

async fn upload(server: &TestServer, name: &str, data: impl Into<Vec<u8>>) -> String {
    let part = Part::bytes(data.into()).file_name(name.to_owned());
    let form = Form::new().part("file", part).text("purpose", "assistants");
    let request = server.http.post(server.url("/v1/files")).multipart(form);
    let response = request.bearer_auth(KEY).send().await.unwrap();
    let file: Value = response.json().await.unwrap();
    file["id"].as_str().unwrap().to_owned()
}

async fn ask(server: &TestServer, method: &str, path: &str, body: &Value) -> (u16, Value) {
    let method: Method = method.parse().unwrap();
    let has_body = method == Method::POST;
    let url = server.url(&format!("/v1/vector_stores{path}"));
    let mut request = server.http.request(method, url).bearer_auth(KEY);
    if has_body {
        request = request.json(body);
    }
    let response = request.send().await.unwrap();
    let status = response.status().as_u16();
    (status, response.json().await.unwrap())
}

async fn done(server: &TestServer, method: &str, path: &str, body: &Value) -> Value {
    let (status, answer) = ask(server, method, path, body).await;
    assert_eq!(status, 200, "{method} {path}: {answer}");
    answer
}

async fn get(server: &TestServer, path: &str) -> Value {
    done(server, "GET", path, &json!({})).await
}

/// Waits until all files of a store are read.
async fn ready(server: &TestServer, store: &str) -> Value {
    for _ in 0..500 {
        let found = get(server, &format!("/{store}")).await;
        if found["status"] == "completed" {
            return found;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("the files were not read within 5 seconds");
}

/// A store with files that can be searched.
async fn store_of(server: &TestServer, files: &[(&str, &str)]) -> String {
    let mut ids = Vec::new();
    for (name, text) in files {
        ids.push(upload(server, name, *text).await);
    }
    let store = done(server, "POST", "", &json!({"file_ids": ids})).await;
    let id = store["id"].as_str().unwrap().to_owned();
    ready(server, &id).await;
    id
}

async fn vectors(server: &TestServer) -> usize {
    let maker = embed::maker(&server.app.live.snapshot()).unwrap();
    let mut count = 0;
    let files: Vec<i64> = (1..20).collect();
    let see = |_, _: &[u8]| count += 1;
    server
        .app
        .db
        .each_vector(&files, &maker, see)
        .await
        .unwrap();
    count
}

async fn until_vectors(server: &TestServer, wanted: usize) {
    for _ in 0..500 {
        if vectors(server).await == wanted {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("{} vectors instead of {wanted}", vectors(server).await);
}

/// The names of the files that a search finds.
async fn found(server: &TestServer, store: &str, body: &Value) -> Vec<String> {
    let page = done(server, "POST", &format!("/{store}/search"), body).await;
    let data = page["data"].as_array().unwrap().iter();
    data.map(|hit| hit["filename"].as_str().unwrap().to_owned())
        .collect()
}

#[tokio::test]
async fn a_store_goes_through_its_life() {
    let server = with_stores(&Searcher::start().await, None, |_| {}).await;
    let new = json!({
        "name": "Žltý", "metadata": {"a": "b"},
        "expires_after": {"anchor": "last_active_at", "days": 7},
    });
    let store = done(&server, "POST", "", &new).await;
    let id = store["id"].as_str().unwrap();
    let created_at = store["created_at"].as_i64().unwrap();
    assert!(id.starts_with("vs_") && (now_ms() / 1000 - created_at) < 60);
    assert_eq!(
        store,
        json!({
            "id": id, "object": "vector_store", "created_at": created_at, "name": "Žltý",
            "description": null, "usage_bytes": 0, "status": "completed",
            "file_counts": {"in_progress": 0, "completed": 0, "failed": 0, "cancelled": 0, "total": 0},
            "expires_after": {"anchor": "last_active_at", "days": 7},
            "expires_at": store["last_active_at"].as_i64().unwrap() + 7 * 24 * 3600,
            "last_active_at": store["last_active_at"], "metadata": {"a": "b"},
        })
    );
    let path = format!("/{id}");
    let change = json!({"name": "New", "expires_after": null});
    let changed = done(&server, "POST", &path, &change).await;
    assert_eq!(changed["name"], "New");
    assert_eq!(changed["expires_at"], Value::Null);
    assert_eq!(changed["metadata"], json!({"a": "b"}));
    assert_eq!(get(&server, &path).await["name"], "New");
    let deleted = done(&server, "DELETE", &path, &json!({})).await;
    assert_eq!(
        deleted,
        json!({"id": id, "object": "vector_store.deleted", "deleted": true})
    );
    assert_eq!(ask(&server, "GET", &path, &json!({})).await.0, 404);
}

#[tokio::test]
async fn files_of_a_store_are_read_and_can_be_removed() {
    let server = with_stores(&Searcher::start().await, None, |_| {}).await;
    let store = store_of(&server, &[("money.md", MONEY)]).await;
    let files = format!("/{store}/files");
    let doc = upload(&server, "dog.pdf", pdf(&["Each puppy is vaccinated"])).await;
    let new = json!({
        "file_id": doc, "attributes": {"year": 2026, "kind": "pets"},
        "chunking_strategy": {"type": "static", "static": {"max_chunk_size_tokens": 200, "chunk_overlap_tokens": 50}},
    });
    let added = done(&server, "POST", &files, &new).await;
    assert_eq!(added["object"], "vector_store.file");
    assert_eq!(
        added["chunking_strategy"]["static"]["max_chunk_size_tokens"],
        200
    );
    let whole = ready(&server, &store).await;
    assert_eq!(whole["file_counts"]["completed"], 2);
    assert!(whole["usage_bytes"].as_i64().unwrap() > 0);

    let path = format!("{files}/{doc}");
    let content = get(&server, &format!("{path}/content")).await;
    let text = content["data"][0]["text"].as_str().unwrap();
    assert!(text.contains("Each puppy is vaccinated"), "{text}");
    let changed = json!({"attributes": {"year": 2025}});
    done(&server, "POST", &path, &changed).await;
    assert_eq!(
        get(&server, &path).await["attributes"],
        json!({"year": 2025})
    );

    let first = get(&server, &format!("{files}?limit=1&order=asc")).await;
    assert_eq!(first["has_more"], true);
    let after = first["last_id"].as_str().unwrap();
    let second = get(&server, &format!("{files}?order=asc&after={after}")).await;
    assert_eq!(second["data"][0]["id"], doc);
    assert_eq!(second["has_more"], false);
    let failed = get(&server, &format!("{files}?filter=failed")).await;
    assert_eq!(failed["data"], json!([]));

    done(&server, "DELETE", &path, &json!({})).await;
    assert_eq!(ask(&server, "GET", &path, &json!({})).await.0, 404);
    let query = json!({"query": "puppy"});
    assert_eq!(found(&server, &store, &query).await, [""; 0]);
    // The file itself is still there, but the other one is gone from the store too.
    assert_eq!(server.get(&format!("/v1/files/{doc}")).await.status(), 200);
    let money = after.to_owned();
    let url = server.url(&format!("/v1/files/{money}"));
    let deleted = server.http.delete(url).bearer_auth(KEY).send().await;
    assert_eq!(deleted.unwrap().status(), 200);
    let query = json!({"query": "salary"});
    assert_eq!(found(&server, &store, &query).await, [""; 0]);
}

#[tokio::test]
async fn unreadable_files_fail_alone() {
    let server = with_stores(&Searcher::start().await, None, |_| {}).await;
    let store = store_of(&server, &[]).await;
    let (bad, good) = (
        upload(&server, "a.pdf", "%PDF-1.4 nothing").await,
        upload(&server, "money.md", MONEY).await,
    );
    let batches = format!("/{store}/file_batches");
    let new = json!({"files": [{"file_id": bad}, {"file_id": good, "attributes": {"a": true}}]});
    let batch = done(&server, "POST", &batches, &new).await;
    assert_eq!(batch["object"], "vector_store.files_batch");
    ready(&server, &store).await;
    let path = format!("{batches}/{}", batch["id"].as_str().unwrap());
    let batch = get(&server, &path).await;
    assert_eq!(batch["status"], "completed");
    assert_eq!(
        batch["file_counts"],
        json!({"in_progress": 0, "completed": 1, "failed": 1, "cancelled": 0, "total": 2})
    );
    let failed = get(&server, &format!("{path}/files?filter=failed")).await;
    assert_eq!(failed["data"][0]["id"], bad);
    assert_eq!(failed["data"][0]["last_error"]["code"], "unsupported_file");
    // What is over cannot be cancelled any more.
    let cancelled = done(&server, "POST", &format!("{path}/cancel"), &json!({})).await;
    assert_eq!(cancelled["status"], "completed");
}

#[tokio::test]
async fn stores_belong_to_their_key() {
    let server = with_stores(&Searcher::start().await, None, |_| {}).await;
    let store = store_of(&server, &[("money.md", MONEY)]).await;
    let list = get(&server, &format!("/{store}/files")).await;
    let file = list["data"][0]["id"].as_str().unwrap();
    for (method, path) in [
        ("GET", String::new()),
        ("POST", String::new()),
        ("DELETE", String::new()),
        ("POST", "/search".to_owned()),
        ("GET", "/files".to_owned()),
        ("POST", "/files".to_owned()),
        ("GET", format!("/files/{file}")),
        ("POST", format!("/files/{file}")),
        ("DELETE", format!("/files/{file}")),
        ("GET", format!("/files/{file}/content")),
        ("POST", "/file_batches".to_owned()),
        ("GET", "/file_batches/x".to_owned()),
        ("POST", "/file_batches/x/cancel".to_owned()),
        ("GET", "/file_batches/x/files".to_owned()),
    ] {
        let url = server.url(&format!("/v1/vector_stores/{store}{path}"));
        let request = server.http.request(method.parse().unwrap(), url);
        let body = json!({"query": "salary", "file_id": file, "file_ids": [file]});
        let request = request.bearer_auth("other").json(&body);
        let response = request.send().await.unwrap();
        assert_eq!(response.status(), 404, "{method} {path}");
        let error: Value = response.json().await.unwrap();
        let message = error["error"]["message"].as_str().unwrap();
        assert!(message.contains("no vector store"), "{message}");
    }
    // Nor can another key use the file for its own store.
    let request = server.http.post(server.url("/v1/vector_stores"));
    let request = request
        .bearer_auth("other")
        .json(&json!({"file_ids": [file]}));
    assert_eq!(request.send().await.unwrap().status(), 404);
    let request = server.http.get(server.url("/v1/vector_stores"));
    let list = request.bearer_auth("other").send().await.unwrap();
    assert_eq!(list.json::<Value>().await.unwrap()["data"], json!([]));
    assert_eq!(get(&server, "").await["data"][0]["id"], store);

    let server = with_stores(&Searcher::start().await, None, |c| {
        c.api_keys[0].files = false;
    })
    .await;
    assert_eq!(ask(&server, "GET", "", &json!({})).await.0, 403);
}

#[tokio::test]
async fn wrong_requests_are_refused() {
    let server = with_stores(&Searcher::start().await, None, |_| {}).await;
    let store = store_of(&server, &[("money.md", MONEY)]).await;
    let search = format!("/{store}/search");
    let files = format!("/{store}/files");
    let batches = format!("/{store}/file_batches");
    let chunks = |size: u32, overlap: u32| json!({"chunking_strategy": {"type": "static", "static": {"max_chunk_size_tokens": size, "chunk_overlap_tokens": overlap}}, "file_ids": ["file-x"]});
    for (path, body, expected) in [
        ("", json!({"name": 5}), "name"),
        ("", json!({"file_ids": "a"}), "file_ids"),
        (
            "",
            json!({"expires_after": {"anchor": "created_at", "days": 1}}),
            "anchor",
        ),
        (
            "",
            json!({"expires_after": {"anchor": "last_active_at", "days": 0}}),
            "days",
        ),
        ("", json!({"metadata": 5}), "metadata"),
        (&*search, json!({}), "query"),
        (&*search, json!({"query": []}), "query"),
        (
            &*search,
            json!({"query": "a", "max_num_results": 0}),
            "max_num_results",
        ),
        (
            &*search,
            json!({"query": "a", "filters": {"type": "and", "filters": 1}}),
            "filters",
        ),
        (&*files, json!({}), "file_id"),
        (&*batches, json!({}), "file_ids"),
        (
            &*batches,
            json!({"file_ids": ["a"], "files": [{"file_id": "a"}]}),
            "only one",
        ),
    ] {
        let (status, answer) = ask(&server, "POST", path, &body).await;
        assert_eq!(status, 400, "{path} {body}: {answer}");
        let message = answer["error"]["message"].as_str().unwrap();
        assert!(message.contains(expected), "{message}");
    }
    let real = get(&server, &files).await["data"][0]["id"].clone();
    for (size, overlap) in [(99, 0), (4097, 0), (100, 51)] {
        let mut body = chunks(size, overlap);
        body["file_ids"] = json!([real]);
        assert_eq!(ask(&server, "POST", "", &body).await.0, 400);
    }
    for query in ["filter=nope", "limit=0", "after=file-x"] {
        let (status, _) = ask(&server, "GET", &format!("{files}?{query}"), &json!({})).await;
        assert_eq!(status, 400, "{query}");
    }
}

#[tokio::test]
async fn finds_words_without_a_model() {
    let server = with_stores(&Searcher::start().await, None, |_| {}).await;
    let texts = [
        ("money.md", MONEY),
        ("dog.md", DOG),
        ("sk.md", "Žltý kôň čaká."),
    ];
    let store = store_of(&server, &texts).await;
    // Another store of the same key is left alone.
    store_of(&server, &[("other.md", MONEY)]).await;
    let search = async |body: Value| found(&server, &store, &body).await;
    assert_eq!(
        search(json!({"query": "When is my SALARY paid?"})).await[0],
        "money.md"
    );
    assert_eq!(search(json!({"query": "zlty kon"})).await, ["sk.md"]);
    assert_eq!(search(json!({"query": "wages"})).await, [""; 0]);
    // Characters of the query language mean nothing.
    assert_eq!(
        search(json!({"query": "\"salary\" OR * NEAR( -:"})).await[0],
        "money.md"
    );
    let both = search(json!({"query": ["salary", "puppy"]})).await;
    assert_eq!(both.len(), 2);
    let one = search(json!({"query": ["salary", "puppy"], "max_num_results": 1})).await;
    assert_eq!(one.len(), 1);

    let files = get(&server, &format!("/{store}/files")).await;
    let files = files["data"].as_array().unwrap();
    for (n, file) in files.iter().enumerate() {
        let path = format!("/{store}/files/{}", file["id"].as_str().unwrap());
        done(&server, "POST", &path, &json!({"attributes": {"n": n}})).await;
    }
    let filters = json!({"type": "gte", "key": "n", "value": 2});
    let query = json!({"query": ["salary", "puppy"], "filters": filters});
    assert_eq!(search(query).await, ["money.md"]);
}

#[tokio::test]
async fn finds_what_is_meant() {
    let (engine, embedder) = (Searcher::start().await, Embedder::start().await);
    let server = with_stores(&engine, Some(&embedder), |c| {
        c.file_search.query_prefix = "query: ".to_owned();
        c.file_search.document_prefix = "passage: ".to_owned();
        // The key may use neither the model nor another slot.
        c.api_keys[0].models = vec!["model-a".to_owned()];
        c.api_keys[0].max_slots = Some(1);
    })
    .await;
    let store = store_of(&server, &[("money.md", MONEY), ("dog.md", DOG)]).await;
    until_vectors(&server, 2).await;
    let search = async |body: Value| found(&server, &store, &body).await;
    assert_eq!(search(json!({"query": "peniaze"})).await[0], "money.md");
    assert_eq!(search(json!({"query": "pes"})).await[0], "dog.md");
    let asked = embedder.asked().concat();
    assert!(asked.contains(&"query: pes".to_owned()));
    assert!(asked.contains(&format!("passage: {DOG}")));

    let words_only = json!({"query": "pes", "ranking_options": {"hybrid_search": {"embedding_weight": 0, "text_weight": 1}}});
    let before = embedder.asked().len();
    assert_eq!(search(words_only).await, [""; 0]);
    assert_eq!(embedder.asked().len(), before);
    // Only the best is good enough.
    let good = json!({"query": "pes", "ranking_options": {"score_threshold": 1.0}});
    assert_eq!(search(good).await, ["dog.md"]);
    let record = server.app.metrics.recent("b1").pop().unwrap();
    assert_eq!((record.api, record.status), (Api::Embeddings, 200));

    // Without the model, words are still found.
    embedder.status(StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(search(json!({"query": "salary"})).await, ["money.md"]);
}

#[tokio::test]
async fn vectors_are_made_as_soon_as_the_model_is_back() {
    let (engine, embedder) = (Searcher::start().await, Embedder::start().await);
    let server = with_stores(&engine, Some(&embedder), |_| {}).await;
    embedder.status(StatusCode::SERVICE_UNAVAILABLE);
    let store = store_of(&server, &[("money.md", MONEY)]).await;
    eventually(|| !embedder.asked().is_empty()).await;
    assert_eq!(vectors(&server).await, 0);
    embedder.status(StatusCode::OK);
    until_vectors(&server, 1).await;
    assert_eq!(
        found(&server, &store, &json!({"query": "peniaze"})).await,
        ["money.md"]
    );
    // Then there is nothing left to do.
    tokio::time::sleep(Duration::from_millis(100)).await;
    let asked = embedder.asked().len();
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(embedder.asked().len(), asked);
}

#[tokio::test]
async fn openrouter_makes_vectors_only_if_it_may() {
    for (named, allowed, expected) in [(true, true, 1), (false, true, 0), (true, false, 0)] {
        let (engine, cloud) = (Searcher::start().await, Embedder::start().await);
        let url = format!("{}/v1", cloud.url());
        let server = with_stores(&engine, None, |c| {
            c.routing.openrouter_fallback = true;
            c.openrouter.base_url = url;
            c.openrouter.embedding_model = named.then(|| "some/embedder".to_owned());
            c.file_search.embedding_model = Some("some/embedder".to_owned());
            c.api_keys[0].openrouter_fallback = allowed;
        })
        .await;
        let store = store_of(&server, &[("money.md", MONEY)]).await;
        if expected == 0 {
            // Long enough for several tries.
            tokio::time::sleep(Duration::from_millis(400)).await;
        }
        until_vectors(&server, expected).await;
        let words = found(&server, &store, &json!({"query": "salary"})).await;
        assert_eq!(words, ["money.md"]);
        assert_eq!(cloud.asked().is_empty(), expected == 0, "{named} {allowed}");
    }
}

#[tokio::test]
async fn another_prefix_needs_new_vectors() {
    let (engine, embedder) = (Searcher::start().await, Embedder::start().await);
    let server = with_stores(&engine, Some(&embedder), |_| {}).await;
    store_of(&server, &[("money.md", MONEY)]).await;
    until_vectors(&server, 1).await;
    let mut change = Override::new(Kind::Settings, "file_search", true);
    let prefix = json!("new: ");
    change.patch.insert("document_prefix".to_owned(), prefix);
    let change = Change::Put(change);
    server.app.live.change(&[change]).await.unwrap();
    // The old one does not count any more.
    until_vectors(&server, 1).await;
    let asked = embedder.asked().concat();
    assert_eq!(asked, [MONEY.to_owned(), format!("new: {MONEY}")]);
}

#[tokio::test]
async fn long_chunks_are_cut_for_the_model() {
    let (engine, embedder) = (Searcher::start().await, Embedder::start().await);
    let server = with_stores(&engine, Some(&embedder), |_| {}).await;
    embedder.longest(700);
    let long = format!("The dog. {}", "Nothing here. ".repeat(100));
    let endless = "x".repeat(20_000);
    let texts = [("dog.md", &*long), ("money.md", MONEY), ("x.md", &*endless)];
    let store = store_of(&server, &texts).await;
    until_vectors(&server, 2).await;
    assert_eq!(
        found(&server, &store, &json!({"query": "puppy"})).await[0],
        "dog.md"
    );
    tokio::time::sleep(Duration::from_millis(300)).await;
    let asked = embedder.asked().len();
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(embedder.asked().len(), asked);
}

#[tokio::test]
async fn pieces_count_for_the_storage_of_the_key() {
    let server = with_stores(&Searcher::start().await, None, |c| {
        c.api_keys[0].max_storage_mb = Some(1);
    })
    .await;
    let big = "A few words. ".repeat(50_000);
    let file = upload(&server, "big.txt", big).await;
    let store = done(&server, "POST", "", &json!({"file_ids": [file]})).await;
    let store = store["id"].as_str().unwrap();
    let whole = ready(&server, store).await;
    assert_eq!(whole["file_counts"]["failed"], 1);
    assert_eq!(whole["usage_bytes"], 0);
    let files = get(&server, &format!("/{store}/files")).await;
    let why = files["data"][0]["last_error"]["message"].as_str().unwrap();
    assert!(why.contains("not enough space"), "{why}");
}

fn tool(store: &str, more: &Value) -> Value {
    let mut body = json!({
        "model": "model-a", "input": "When do I get paid?",
        "tools": [{"type": "file_search", "vector_store_ids": [store]}],
    });
    let more = more.as_object().unwrap().clone();
    body.as_object_mut().unwrap().extend(more);
    body
}

/// The kinds of the items, after a check that the answer names the file.
fn kinds_of_items(response: &Value) -> Vec<&str> {
    let output = response["output"].as_array().unwrap();
    let annotation = &output.last().unwrap()["content"][0]["annotations"][0];
    assert_eq!(annotation["filename"], "money.md", "{response}");
    assert_eq!(annotation["type"], "file_citation");
    let kinds = output.iter().map(|item| item["type"].as_str().unwrap());
    kinds.collect()
}

#[tokio::test]
async fn a_model_searches_in_files() {
    let engine = Searcher::start().await;
    // Its own Responses API does not know the store.
    for has_responses in [false, true] {
        let server = with_stores(&engine, None, |c| {
            if has_responses {
                c.backends[0].api.push(Api::Responses);
            }
        })
        .await;
        let store = store_of(&server, &[("money.md", MONEY), ("dog.md", DOG)]).await;
        let response = server
            .post("/v1/responses", &tool(&store, &json!({"store": true})))
            .await;
        assert_eq!(response.status(), 200);
        let whole: Value = response.json().await.unwrap();
        assert_eq!(kinds_of_items(&whole), ["file_search_call", "message"]);
        let search = &whole["output"][0];
        assert_eq!(search["queries"], json!(["salary"]));
        assert_eq!(search["results"].as_array().unwrap().len(), 1);
        assert_eq!(search["results"][0]["text"], MONEY);
        let (path, chat) = engine.requests().pop().unwrap();
        assert_eq!(path, "/v1/chat/completions");
        let told = chat["messages"].as_array().unwrap().last().unwrap();
        assert_eq!(told["content"], format!("[money.md]\n{MONEY}"));

        let body = tool(&store, &json!({"stream": true}));
        let events = response_events(server.post("/v1/responses", &body).await).await;
        let last = &events.last().unwrap()["response"];
        assert_eq!(kinds_of_items(last), ["file_search_call", "message"]);

        // The next request still knows what was found, without the tool.
        let next =
            json!({"model": "model-a", "input": "And then?", "previous_response_id": whole["id"]});
        let response = server.post("/v1/responses", &next).await;
        let next: Value = response.json().await.unwrap();
        assert_eq!(next["status"], "completed", "{next}");
        let (path, chat) = engine.requests().pop().unwrap();
        assert_eq!(path, "/v1/chat/completions");
        assert!(chat["messages"].to_string().contains("[money.md]"));

        let body = tool(&store, &json!({"background": true, "store": true}));
        let queued = server.post("/v1/responses", &body).await;
        let queued: Value = queued.json().await.unwrap();
        let path = format!("/v1/responses/{}", queued["id"].as_str().unwrap());
        let mut task = queued;
        for _ in 0..500 {
            if task["status"] != "queued" && task["status"] != "in_progress" {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
            task = server.get(&path).await.json().await.unwrap();
        }
        assert_eq!(kinds_of_items(&task), ["file_search_call", "message"]);
    }
}

#[tokio::test]
async fn own_stores_stay_here_and_others_go_on() {
    let (engine, cloud) = (Searcher::start().await, Mock::start().await);
    let url = format!("{}/v1", cloud.url());
    let server = with_stores(&engine, None, |c| {
        c.routing.openrouter_fallback = true;
        c.openrouter.base_url = url;
    })
    .await;
    let store = store_of(&server, &[("money.md", MONEY)]).await;
    let refused = |answer: &Value| answer["error"]["message"].as_str().unwrap().to_owned();

    // A mistake in the tool is told, instead of asking somebody who does not know the store.
    let mut wrong = tool(&store, &json!({}));
    wrong["tools"][0]["max_num_results"] = 99.into();
    let response = server.post("/v1/responses", &wrong).await;
    assert_eq!(response.status(), 400);
    let answer = response.json().await.unwrap();
    assert!(refused(&answer).contains("max_num_results"));

    engine.break_after(0);
    let response = server
        .post("/v1/responses", &tool(&store, &json!({})))
        .await;
    assert!(!response.status().is_success());
    assert_eq!(cloud.requests().len(), 0);

    // A store of the provider means something there.
    let response = server
        .post("/v1/responses", &tool("vs_cloud", &json!({})))
        .await;
    assert_eq!(response.status(), 200);
    let seen = cloud.requests().pop().unwrap();
    assert_eq!(
        seen.body["tools"],
        json!([{"type": "file_search", "vector_store_ids": ["vs_cloud"]}])
    );
}

#[tokio::test]
async fn tokens_are_still_counted_by_the_engine() {
    let mock = Mock::start().await;
    let url = mock.url();
    let server = with_stores(&Searcher::start().await, None, |c| {
        c.backends[0].base_url = url;
        c.backends[0].api.push(Api::Responses);
    })
    .await;
    let store = store_of(&server, &[("money.md", MONEY)]).await;
    let path = "/v1/responses/input_tokens";
    let response = server.post(path, &tool(&store, &json!({}))).await;
    assert_eq!(response.status(), 200);
    assert_eq!(mock.requests().pop().unwrap().path, path);
}

#[tokio::test]
async fn unknown_stores_are_refused_by_engines_without_them() {
    let engine = Searcher::start().await;
    let server = with_stores(&engine, None, |_| {}).await;
    let response = server
        .post("/v1/responses", &tool("vs_nope", &json!({})))
        .await;
    assert_eq!(response.status(), 400);
    let error: Value = response.json().await.unwrap();
    let message = error["error"]["message"].as_str().unwrap();
    assert!(message.contains("no vector store \"vs_nope\""), "{message}");
    assert_eq!(engine.requests().len(), 0);

    let server = with_stores(&engine, None, |c| {
        c.backends[0].api.push(Api::Responses);
    })
    .await;
    let response = server
        .post("/v1/responses", &tool("vs_nope", &json!({"store": false})))
        .await;
    assert_eq!(response.status(), 200);
    assert_eq!(engine.requests().pop().unwrap().0, "/v1/responses");
}

/// `cargo test --release speed_of_searches -- --ignored --nocapture`
#[tokio::test]
#[ignore = "makes a database of hundreds of megabytes"]
async fn speed_of_searches() {
    let (db, _dir) = crate::db::testing::temp_db().await;
    let words: Vec<_> = (0..20_000).map(|n| format!("word{n}")).collect();
    let mut next = 1_u64;
    let mut random = || {
        next = next.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
        usize::try_from(next >> 33).unwrap()
    };
    let mut files = Vec::new();
    for n in 0..100 {
        let id = format!("f{n}");
        let file = File {
            id: id.clone(),
            api_key_id: "laptop".to_owned(),
            name: id.clone(),
            purpose: "assistants".to_owned(),
            bytes: 4,
            sha256: vec![1; 32],
            created_at: 1,
            expires_at: None,
        };
        db.add_file(&file, b"text", &[]).await.unwrap();
        files.push(NewStoreFile {
            file_id: id,
            attributes: json!({}),
            chunk_tokens: 800,
            overlap_tokens: 400,
        });
    }
    let stores = ["vs_a".to_owned()];
    let store = Store {
        id: "vs_a".to_owned(),
        api_key_id: "laptop".to_owned(),
        name: String::new(),
        description: None,
        metadata: Stored(json!({})),
        created_at: 1,
        last_active_at: now_ms(),
        expires_days: None,
    };
    db.add_store(&store, &files).await.unwrap();
    while let Some(file) = db.next_unindexed(0).await.unwrap() {
        let texts: Vec<String> = (0..1000)
            .map(|_| {
                let words = (0..300).map(|_| words[(random() % 200) * (random() % 100)].as_str());
                words.collect::<Vec<_>>().join(" ")
            })
            .collect();
        let texts: Vec<_> = texts.iter().map(String::as_str).collect();
        db.save_chunks(&file, &texts, &[]).await.unwrap();
        let chunks = db.chunks_to_embed(file.id, "m", -1, 1000).await.unwrap();
        let vectors: Vec<_> = chunks
            .iter()
            .map(|chunk| (chunk.id, vec![u8::try_from(random() % 100).unwrap(); 1024]))
            .collect();
        db.save_vectors(file.id, "m", &vectors).await.unwrap();
    }
    let question = vec![3; 1024];
    let ids: Vec<_> = db.searchable(&stores).await.unwrap();
    let ids: Vec<_> = ids.iter().map(|file| file.id).collect();
    // In nearly all chunks, in some, in few, and beginnings of a hundred words.
    for words in [
        "word0",
        "word700",
        "word19701",
        "word19*",
        "word0 OR word700 OR word19701 OR word19*",
    ] {
        let start = std::time::Instant::now();
        let found = db
            .chunks_with_words(&stores, &ids, words, 100)
            .await
            .unwrap();
        println!("{words}: {} in {:?}", found.len(), start.elapsed());
    }
    for _ in 0..2 {
        let start = std::time::Instant::now();
        let mut best = f32::MIN;
        let see = |_, data: &[u8]| {
            let likeness = embed::similarity(&question, data);
            best = best.max(likeness.unwrap_or(f32::MIN));
        };
        db.each_vector(&ids, "m", see).await.unwrap();
        println!("vectors: {:?} ({best})", start.elapsed());
    }
}
