//! An end-to-end test with the real `ComfyUI`, started by `make test-e2e-comfyui`. `e2e/comfyui` has
//! its image, with a small model.

use std::{io::Cursor, time::Duration};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use futures::{SinkExt, StreamExt};
use image::{DynamicImage, ImageFormat, Rgba, RgbaImage, imageops::FilterType};
use reqwest::multipart::{Form, Part};
use serde_json::{Value, json};
use testcontainers::{
    ContainerAsync, GenericImage, ImageExt,
    core::{IntoContainerPort, WaitFor},
    runners::AsyncRunner,
};
use tokio::time::{Instant, sleep, timeout};
use tokio_tungstenite::{
    connect_async,
    tungstenite::{Message, client::IntoClientRequest},
};

use super::{
    KEY, Mock, PICTURE, TestServer,
    e2e::{SIZE, check_picture, difference, gradient, json, logged, print_log, ready, step},
    eventually,
};
use crate::{
    auth::api_key,
    config::{Api, Engine, Workflows},
    health,
};

const IMAGE: &str = "llama-lb-e2e-comfyui";
const PORT: u16 = 8188;
const MODEL: &str = "sd15.safetensors";
/// A second API key, which shares the server.
const OTHER: &str = "other";
/// For a few steps without a GPU.
const PATIENCE: Duration = Duration::from_mins(5);
/// The status of a request whose job was cancelled.
const CANCELLED: i64 = 499;

async fn start() -> ContainerAsync<GenericImage> {
    let container = GenericImage::new(IMAGE, "latest")
        .with_exposed_port(PORT.tcp())
        .with_wait_for(WaitFor::Nothing)
        .with_log_consumer(print_log);
    container
        .start()
        .await
        .expect("run `make test-e2e-comfyui`")
}

/// llama-lb with `ComfyUI` as the only backend, of model-a, for two API keys.
async fn server(url: &str) -> TestServer {
    TestServer::start(|c| {
        c.backends.truncate(1);
        let backend = &mut c.backends[0];
        url.clone_into(&mut backend.base_url);
        backend.engine = Engine::ComfyUi;
        backend.slots = 4;
        backend.api_key = None;
        let mut other = c.api_keys[0].clone();
        other.id = OTHER.into();
        other.key_sha256 = api_key::hash(OTHER);
        c.api_keys.push(other);
    })
    .await
}

/// Sends a request such as `GET /queue`.
async fn send(server: &TestServer, key: &str, line: &str, body: &Value) -> reqwest::Response {
    let (method, path) = line.split_once(' ').unwrap();
    let url = server.url(&format!("/comfyui/model-a{path}"));
    let mut request = server.http.request(method.parse().unwrap(), url);
    if !body.is_null() {
        request = request.json(body);
    }
    request.bearer_auth(key).send().await.unwrap()
}

async fn read(server: &TestServer, key: &str, path: &str) -> Value {
    json(
        send(server, key, &format!("GET {path}"), &Value::Null).await,
        200,
    )
    .await
}

/// Changes something, which `ComfyUI` mostly answers without a body.
async fn change(server: &TestServer, key: &str, line: &str, body: Value) {
    let answer = send(server, key, line, &body).await;
    assert_eq!(answer.status(), 200, "{line}");
}

/// Makes a picture from a text. `ComfyUI` only executes what it has not cached, so each needs a new
/// seed.
fn workflow(seed: u32, steps: u32) -> Value {
    json!({
        "3": {"class_type": "KSampler", "inputs": {
            "model": ["4", 0], "seed": seed, "steps": steps, "cfg": 1, "sampler_name": "euler",
            "scheduler": "simple", "positive": ["6", 0], "negative": ["6", 0],
            "latent_image": ["5", 0], "denoise": 1,
        }},
        "4": {"class_type": "CheckpointLoaderSimple", "inputs": {"ckpt_name": MODEL}},
        "5": {"class_type": "EmptyLatentImage", "inputs": {
            "width": SIZE, "height": SIZE, "batch_size": 1,
        }},
        "6": {"class_type": "CLIPTextEncode", "inputs": {
            "text": "a lighthouse at sunset", "clip": ["4", 1],
        }},
        "8": {"class_type": "VAEDecode", "inputs": {"samples": ["3", 0], "vae": ["4", 2]}},
        "9": {"class_type": "SaveImage", "inputs": {"images": ["8", 0], "filename_prefix": "x"}},
    })
}

/// Would take hours.
fn endless(seed: u32) -> Value {
    workflow(seed, 10_000)
}

/// Queues a workflow and returns the id of the prompt.
async fn queue(server: &TestServer, key: &str, workflow: Value) -> String {
    let body = json!({"prompt": workflow});
    let answer = json(send(server, key, "POST /prompt", &body).await, 200).await;
    answer["prompt_id"].as_str().unwrap().to_owned()
}

/// Waits until a prompt has ended, and returns its entry in the history.
async fn ended(server: &TestServer, key: &str, id: &str) -> Value {
    let begin = Instant::now();
    loop {
        let mut history = read(server, key, &format!("/history/{id}")).await;
        if let Some(entry) = history.get_mut(id) {
            return entry.take();
        }
        assert!(begin.elapsed() < PATIENCE, "{id} does not end");
        sleep(Duration::from_millis(100)).await;
    }
}

/// Waits until `ComfyUI` executes a prompt.
async fn running(server: &TestServer, key: &str, id: &str) {
    let begin = Instant::now();
    while prompts(server, key).await.0 != [id] {
        assert!(begin.elapsed() < PATIENCE, "{id} does not start");
        sleep(Duration::from_millis(100)).await;
    }
}

/// The running and the waiting prompts in the queue, as a key sees them.
async fn prompts(server: &TestServer, key: &str) -> (Vec<String>, Vec<String>) {
    let queue = read(server, key, "/queue").await;
    let ids = |part: &str| {
        let entries = queue[part].as_array().unwrap().iter();
        entries
            .map(|entry| entry[1].as_str().unwrap().to_owned())
            .collect()
    };
    (ids("queue_running"), ids("queue_pending"))
}

/// Returns the picture that the workflow makes.
async fn run(server: &TestServer, workflow: Value, last: &mut Option<i64>) -> Vec<u8> {
    let id = queue(server, KEY, workflow).await;
    assert_eq!(server.in_flight(), 1);
    let entry = ended(server, KEY, &id).await;
    assert_eq!(entry["status"]["status_str"], "success", "{entry}");
    let log = logged(server, last).await;
    assert_eq!(log.status, 200, "{log:?}");
    assert_eq!(log.client_api, "comfyui");
    assert_eq!(server.in_flight(), 0);
    let name = entry["outputs"]["9"]["images"][0]["filename"].as_str();
    let line = format!("GET /view?filename={}&type=output", name.unwrap());
    let picture = send(server, KEY, &line, &Value::Null).await;
    assert_eq!(picture.headers()["content-type"], "image/png");
    let picture = picture.bytes().await.unwrap();
    check_picture(&picture);
    picture.to_vec()
}

/// Uploads a file and returns the name that `ComfyUI` gives it.
async fn upload(server: &TestServer, name: &'static str, data: Vec<u8>) -> Value {
    let form = Form::new().part("image", Part::bytes(data).file_name(name));
    let request = server
        .http
        .post(server.url("/comfyui/model-a/upload/image"));
    let answer = request.bearer_auth(KEY).multipart(form).send().await;
    json(answer.unwrap(), 200).await["name"].clone()
}

async fn is_healthy(server: &TestServer) {
    let snapshot = server.app.live.snapshot();
    for (backend, pool) in snapshot.backends() {
        health::check(&server.app, backend, pool).await;
        assert!(!pool.health.is_down());
    }
    let models = json(server.get("/v1/models").await, 200).await;
    assert!(!models.to_string().contains("model-a"), "{models}");
}

async fn answers_known_paths_only(server: &TestServer) {
    let node = read(server, KEY, "/object_info/KSampler").await;
    assert!(node["KSampler"]["input"].is_object(), "{node}");
    let models = read(server, KEY, "/models/checkpoints").await;
    assert_eq!(models, json!([MODEL]));
    let system = read(server, KEY, "/api/system_stats").await;
    assert_eq!(system["devices"][0]["type"], "cpu", "{system}");
    for line in ["POST /free", "GET /internal/logs", "GET /extensions"] {
        let status = send(server, KEY, line, &json!({})).await.status();
        assert_eq!(status, 403, "{line}");
    }
}

/// Only those of the client's own prompt.
async fn sends_events(server: &TestServer, last: &mut Option<i64>) {
    let url = server.url("/comfyui/model-a/ws?clientId=me");
    let mut request = url.replacen("http", "ws", 1).into_client_request().unwrap();
    let key = format!("Bearer {KEY}").parse().unwrap();
    request.headers_mut().insert("authorization", key);
    let (mut socket, _) = connect_async(request).await.unwrap();
    let flags = json!({"type": "feature_flags", "data": {}});
    socket.send(Message::text(flags.to_string())).await.unwrap();

    // It has no client_id, and ComfyUI would send its events to everyone.
    let foreign = queue(server, OTHER, workflow(20, 1)).await;
    ended(server, OTHER, &foreign).await;
    logged(server, last).await;

    let body = json!({"prompt": workflow(21, 2), "client_id": "me"});
    let answer = json(send(server, KEY, "POST /prompt", &body).await, 200).await;
    let id = &answer["prompt_id"];
    let mut kinds = Vec::new();
    loop {
        let message = timeout(PATIENCE, socket.next()).await.unwrap();
        let Message::Text(text) = message.unwrap().unwrap() else {
            continue;
        };
        let event: Value = serde_json::from_str(&text).unwrap();
        let data = &event["data"];
        if let Some(prompt) = data.get("prompt_id") {
            assert_eq!(prompt, id, "{event}");
        }
        kinds.push(event["type"].as_str().unwrap().to_owned());
        // ComfyUI's own interface takes this for the end.
        if event["type"] == "executing" && data["node"].is_null() {
            break;
        }
    }
    for kind in ["feature_flags", "status", "progress", "executed"] {
        assert!(kinds.iter().any(|k| k == kind), "{kind}: {kinds:?}");
    }
    assert_eq!(logged(server, last).await.status, 200);
}

/// With a low strength, the result has to look like the picture.
async fn starts_from_a_picture(server: &TestServer, last: &mut Option<i64>) {
    let name = upload(server, "start.png", gradient(SIZE)).await;
    let mut workflow = workflow(30, 4);
    let without = run(server, workflow.clone(), last).await;
    workflow["1"] = json!({"class_type": "LoadImage", "inputs": {"image": name}});
    workflow["5"] = json!({"class_type": "VAEEncode", "inputs": {
        "pixels": ["1", 0], "vae": ["4", 2],
    }});
    workflow["3"]["inputs"]["denoise"] = json!(0.25);
    let with = run(server, workflow, last).await;
    let [without, with] = [without, with].map(|picture| difference(&gradient(SIZE), &picture));
    println!("difference: {with:.1}, without the picture {without:.1}");
    assert!(with < 30.0 && with < without / 2.0, "{with}, {without}");
}

async fn passes_on_errors(server: &TestServer, last: &mut Option<i64>) {
    let mut unknown = workflow(40, 1);
    unknown["4"]["inputs"]["ckpt_name"] = json!("missing.safetensors");
    let body = json!({"prompt": unknown});
    let answer = json(send(server, KEY, "POST /prompt", &body).await, 400).await;
    assert!(answer["node_errors"]["4"].is_object(), "{answer}");
    assert_eq!(logged(server, last).await.status, 400);

    // ComfyUI notices only when it reads the file.
    let name = upload(server, "broken.png", b"not a picture".to_vec()).await;
    let broken = json!({
        "1": {"class_type": "LoadImage", "inputs": {"image": name}},
        "9": {"class_type": "SaveImage", "inputs": {"images": ["1", 0], "filename_prefix": "x"}},
    });
    let id = queue(server, KEY, broken).await;
    let entry = ended(server, KEY, &id).await;
    assert_eq!(entry["status"]["status_str"], "error", "{entry}");
    let log = logged(server, last).await;
    assert_eq!(log.status, 500, "{log:?}");
    // The reason, and not only that it failed.
    assert!(log.error.as_ref().unwrap().contains("image"), "{log:?}");
    assert_eq!(server.in_flight(), 0);
}

async fn separates_keys(server: &TestServer, last: &mut Option<i64>) {
    change(server, KEY, "POST /history", json!({"clear": true})).await;
    assert_eq!(read(server, KEY, "/history").await, json!({}));
    let theirs = read(server, OTHER, "/history").await;
    assert!(!theirs.as_object().unwrap().is_empty(), "{theirs}");

    let foreign = [
        queue(server, OTHER, endless(50)).await,
        queue(server, OTHER, endless(51)).await,
    ];
    running(server, OTHER, &foreign[0]).await;
    let mine = queue(server, KEY, workflow(52, 1)).await;
    assert_eq!(prompts(server, KEY).await, (vec![], vec![mine.clone()]));
    let jobs = read(server, KEY, "/api/jobs").await;
    assert_eq!(jobs["pagination"]["total"], 1, "{jobs}");
    assert_eq!(jobs["jobs"][0]["id"], json!(mine));
    let line = format!("GET /api/jobs/{}", foreign[0]);
    let status = send(server, KEY, &line, &Value::Null).await.status();
    assert_eq!(status, 404);

    for (line, body) in [
        ("POST /interrupt", json!({})),
        ("POST /interrupt", json!({"prompt_id": foreign[0]})),
        ("POST /queue", json!({"delete": foreign})),
        ("POST /api/jobs/cancel", json!({"job_ids": foreign})),
    ] {
        change(server, KEY, line, body).await;
    }
    // Interrupting takes until the next step.
    sleep(Duration::from_secs(5)).await;
    let [first, second] = foreign;
    let all = (vec![first], vec![second]);
    assert_eq!(prompts(server, OTHER).await, all);
    assert_eq!(server.in_flight(), 3);

    // Clears only what is their own, too.
    change(server, OTHER, "POST /queue", json!({"clear": true})).await;
    assert_eq!(logged(server, last).await.status, CANCELLED);
    change(server, OTHER, "POST /interrupt", Value::Null).await;
    let entry = ended(server, KEY, &mine).await;
    assert_eq!(entry["status"]["status_str"], "success", "{entry}");
    eventually(|| server.in_flight() == 0).await;
}

/// `ComfyUI` has to be ready for the next prompt, instead of finishing the long one.
async fn stops_prompts(server: &TestServer, last: &mut Option<i64>) {
    for (seed, line, body) in [
        (60, "POST /interrupt", json!({"prompt_id": "ID"})),
        (61, "POST /api/jobs/ID/cancel", Value::Null),
    ] {
        let id = queue(server, KEY, endless(seed)).await;
        running(server, KEY, &id).await;
        let waiting = queue(server, KEY, endless(seed + 10)).await;
        change(server, KEY, "POST /queue", json!({"delete": [waiting]})).await;
        let log = logged(server, last).await;
        assert_eq!(log.status, CANCELLED, "{log:?}");
        assert_eq!(server.in_flight(), 1);

        let body = serde_json::from_str(&body.to_string().replace("ID", &id)).unwrap();
        change(server, KEY, &line.replace("ID", &id), body).await;
        ended(server, KEY, &id).await;
        let log = logged(server, last).await;
        assert_eq!(log.status, CANCELLED, "{line}: {log:?}");
        run(server, workflow(seed + 20, 1), last).await;
    }
}

const GENERATIONS: &str = "/v1/images/generations";
const EDITS: &str = "/v1/images/edits";
/// The mask of edits without one. It lets everything change.
const NO_MASK: &str = "everything.png";
const VIDEOS: &str = "/v1/videos";
/// The frames of a video.
const FRAMES: u32 = 5;

/// The same model for clients of `OpenAI`'s API: a picture from a text or another picture, and a
/// video whose frames are pictures that have nothing to do with each other.
fn workflows() -> Workflows {
    let mut pictures = workflow(0, 1);
    let sampler = &mut pictures["3"]["inputs"];
    sampler["seed"] = json!("{{seed}}");
    sampler["steps"] = json!("{{num_inference_steps=1}}");
    pictures["4"]["inputs"]["ckpt_name"] = json!("{{model}}");
    pictures["6"]["inputs"]["text"] = json!("a photo of {{prompt}}");
    let latent = &mut pictures["5"]["inputs"];
    latent["width"] = json!("{{width=512}}");
    latent["height"] = json!("{{height=512}}");
    latent["batch_size"] = json!("{{n}}");

    let mut edits = pictures.clone();
    edits["1"] = json!({"class_type": "LoadImage", "inputs": {"image": "{{image}}"}});
    let mask = format!("{{{{mask={NO_MASK}}}}}");
    edits["2"] = json!({"class_type": "LoadImageMask", "inputs": {
        "image": mask, "channel": "alpha",
    }});
    // As in docs/media.md. Without a size, the picture keeps its own.
    edits["11"] = json!({"class_type": "ImageScale", "inputs": {
        "image": ["1", 0], "upscale_method": "lanczos", "crop": "disabled",
        "width": "{{width=0}}", "height": "{{height=0}}",
    }});
    edits["10"] = json!({"class_type": "VAEEncode", "inputs": {
        "pixels": ["11", 0], "vae": ["4", 2],
    }});
    edits["12"] = json!({"class_type": "RepeatLatentBatch", "inputs": {
        "samples": ["10", 0], "amount": "{{n}}",
    }});
    edits["5"] = json!({"class_type": "SetLatentNoiseMask", "inputs": {
        "samples": ["12", 0], "mask": ["2", 0],
    }});
    edits["3"]["inputs"]["denoise"] = json!("{{strength=0.25}}");

    let mut videos = pictures.clone();
    videos["5"]["inputs"]["batch_size"] = json!("{{frames=2}}");
    videos["9"] = json!({"class_type": "SaveVideo", "inputs": {
        "video": ["10", 0], "filename_prefix": "x", "format": "mp4", "codec": "h264",
    }});
    videos["10"] = json!({"class_type": "CreateVideo", "inputs": {
        "images": ["8", 0], "fps": "{{fps=8}}",
    }});
    let [generations, edits, videos] =
        [pictures, edits, videos].map(|workflow| workflow.as_object().cloned());
    Workflows {
        generations,
        edits,
        videos,
    }
}

/// llama-lb with an engine that knows `OpenAI`'s API, if it is given, and `ComfyUI` as a1 and a2.
async fn translating(url: &str, native: Option<String>, model: &str) -> TestServer {
    TestServer::start(|c| {
        c.backends.truncate(2);
        for backend in &mut c.backends {
            backend.api = vec![Api::Images];
            backend.slots = 1;
            backend.api_key = None;
        }
        let comfyui = &mut c.backends[1];
        url.clone_into(&mut comfyui.base_url);
        comfyui.engine = Engine::ComfyUi;
        comfyui.upstream_model = Some(model.into());
        comfyui.workflows = workflows();
        match native {
            Some(url) => c.backends[0].base_url = url,
            None => c.backends[0].enabled = false,
        }
    })
    .await
}

fn request(seed: u32) -> Value {
    json!({
        "model": "model-a", "prompt": "a lighthouse at sunset", "seed": seed,
        "size": format!("{SIZE}x{SIZE}"),
    })
}

fn contents(answer: &Value) -> Vec<Vec<u8>> {
    let pictures = answer["data"].as_array().unwrap().iter();
    pictures
        .map(|picture| STANDARD.decode(picture["b64_json"].as_str().unwrap()))
        .map(Result::unwrap)
        .collect()
}

fn decode(answer: &Value) -> Vec<Vec<u8>> {
    let pictures = contents(answer);
    for picture in &pictures {
        check_picture(picture);
    }
    pictures
}

async fn describes_the_workflows(server: &TestServer) {
    let models = json(server.get("/v1/models").await, 200).await;
    let mut models = models["data"].as_array().unwrap().iter();
    let model = models.find(|model| model["id"] == "model-a").unwrap();
    assert_eq!(model["output_modalities"], json!(["image", "video"]));
    for ability in ["image_generation", "image_edit", "mask", "video_generation"] {
        assert_eq!(model["capabilities"][ability], true, "{model}");
    }
}

async fn makes_pictures(server: &TestServer, last: &mut Option<i64>) {
    let mut body = request(100);
    body["n"] = json!(2);
    let both = decode(&json(server.post(GENERATIONS, &body).await, 200).await);
    assert_eq!(both.len(), 2);
    let log = logged(server, last).await;
    assert_eq!((log.status, log.client_api.as_str()), (200, "images"));
    assert_eq!(server.in_flight(), 0);

    // ComfyUI answers this from its cache, with the same picture.
    let again = decode(&json(server.post(GENERATIONS, &body).await, 200).await);
    logged(server, last).await;
    assert!(difference(&both[0], &again[0]) < 1.0);

    body["seed"] = json!(101);
    body["output_format"] = json!("jpeg");
    let other = decode(&json(server.post(GENERATIONS, &body).await, 200).await);
    logged(server, last).await;
    assert!(other[0].starts_with(&[0xff, 0xd8]));
    assert!(difference(&both[0], &other[0]) > 5.0);
}

/// With a low strength, the result has to look like the picture.
async fn edits_a_picture(server: &TestServer, last: &mut Option<i64>) {
    let mut form = Form::new().part(
        "image",
        Part::bytes(gradient(SIZE)).file_name("../start.png"),
    );
    for (name, value) in [
        ("model", "model-a"),
        ("prompt", "a lighthouse at sunset"),
        ("seed", "110"),
        ("num_inference_steps", "4"),
    ] {
        form = form.text(name, value);
    }
    let request = server.http.post(server.url(EDITS));
    let answer = request.bearer_auth(KEY).multipart(form).send().await;
    let edited = decode(&json(answer.unwrap(), 200).await);
    logged(server, last).await;
    let mut body = self::request(110);
    body["num_inference_steps"] = json!(4);
    let without = decode(&json(server.post(GENERATIONS, &body).await, 200).await);
    logged(server, last).await;
    let [with, without] = [&edited[0], &without[0]].map(|p| difference(&gradient(SIZE), p));
    println!("difference: {with:.1}, without the picture {without:.1}");
    assert!(with < 30.0 && with < without / 2.0, "{with}, {without}");
}

/// A picture whose left half is transparent, or all of it.
fn mask(all: bool) -> Vec<u8> {
    let mask = RgbaImage::from_fn(SIZE, SIZE, |x, _| {
        let alpha = if all || x < SIZE / 2 { 0 } else { 255 };
        Rgba([0, 0, 0, alpha])
    });
    let mut png = Cursor::new(Vec::new());
    DynamicImage::from(mask)
        .write_to(&mut png, ImageFormat::Png)
        .unwrap();
    png.into_inner()
}

/// How much each half differs from the picture that the edit began with.
fn differences(picture: &[u8]) -> [f64; 2] {
    let halves = |picture: &[u8]| {
        let picture = image::load_from_memory(picture).unwrap();
        [0, SIZE / 2].map(|x| {
            let mut png = Cursor::new(Vec::new());
            let half = picture.crop_imm(x, 0, SIZE / 2, SIZE);
            half.write_to(&mut png, ImageFormat::Png).unwrap();
            png.into_inner()
        })
    };
    let ([left, right], [new_left, new_right]) = (halves(&gradient(SIZE)), halves(picture));
    [difference(&left, &new_left), difference(&right, &new_right)]
}

/// Only the transparent part of the mask may change, also with another size and several pictures.
async fn edits_with_a_mask(server: &TestServer, last: &mut Option<i64>) {
    let (wide, high) = (SIZE * 2, SIZE);
    let size = format!("{wide}x{high}");
    let scaled = [("size", size.as_str()), ("n", "2")];
    for (more, count, expected) in [(&[][..], 1, (SIZE, SIZE)), (&scaled[..], 2, (wide, high))] {
        let mut form = Form::new()
            .part("image", Part::bytes(gradient(SIZE)).file_name("start.png"))
            .part("mask", Part::bytes(mask(false)).file_name("mask.png"));
        let fields = [
            ("model", "model-a"),
            ("prompt", "a lighthouse at sunset"),
            ("seed", "111"),
            ("num_inference_steps", "4"),
            ("strength", "1"),
        ];
        for (name, value) in fields.iter().chain(more) {
            form = form.text((*name).to_owned(), (*value).to_owned());
        }
        let request = server.http.post(server.url(EDITS));
        let answer = request.bearer_auth(KEY).multipart(form).send().await;
        let edited = contents(&json(answer.unwrap(), 200).await);
        logged(server, last).await;
        assert_eq!(edited.len(), count);
        for picture in edited {
            let picture = image::load_from_memory(&picture).unwrap();
            assert_eq!((picture.width(), picture.height()), expected);
            let mut png = Cursor::new(Vec::new());
            let picture = picture.resize_exact(SIZE, SIZE, FilterType::Triangle);
            picture.write_to(&mut png, ImageFormat::Png).unwrap();
            let [left, right] = differences(&png.into_inner());
            println!("difference: {left:.1} in the mask, {right:.1} outside");
            assert!(right < 30.0 && right < left / 2.0, "{left}, {right}");
        }
    }
}

/// Starts a video, and returns its path.
async fn video(server: &TestServer, seed: u32, steps: u32) -> String {
    let mut body = request(seed);
    body["num_inference_steps"] = json!(steps);
    body["seconds"] = json!(f64::from(FRAMES - 1) / 8.0);
    let answer = json(server.post(VIDEOS, &body).await, 200).await;
    format!("{VIDEOS}/{}", answer["id"].as_str().unwrap())
}

async fn wait(server: &TestServer, path: &str, status: &str) {
    let begin = Instant::now();
    loop {
        let video = json(server.get(path).await, 200).await;
        if video["status"] == status {
            return;
        }
        assert_ne!(video["status"], "failed", "{video}");
        assert!(begin.elapsed() < PATIENCE, "{video}");
        sleep(Duration::from_millis(100)).await;
    }
}

async fn delete(server: &TestServer, path: &str) {
    let request = server.http.delete(server.url(path)).bearer_auth(KEY);
    assert_eq!(request.send().await.unwrap().status(), 200);
    assert_eq!(server.get(path).await.status(), 404);
}

async fn makes_a_video(server: &TestServer, last: &mut Option<i64>) {
    let path = video(server, 120, 1).await;
    wait(server, &path, "completed").await;
    let log = logged(server, last).await;
    assert_eq!((log.status, log.client_api.as_str()), (200, "videos"));
    let videos = json(server.get(VIDEOS).await, 200).await;
    assert!(path.ends_with(videos["data"][0]["id"].as_str().unwrap()));
    let content = server.get(&format!("{path}/content")).await;
    assert_eq!(content.headers()["content-type"], "video/mp4");
    let content = content.bytes().await.unwrap();
    assert_eq!(&content[4..8], b"ftyp");
    let frames = crate::proxy::frames(&content, 100).unwrap();
    assert_eq!(frames.len(), FRAMES as usize);
    let thumbnail = format!("{path}/content?variant=thumbnail");
    check_picture(&server.get(&thumbnail).await.bytes().await.unwrap());
    delete(server, &path).await;
}

/// `ComfyUI` has to be ready for the next request, instead of finishing the long ones.
async fn stops_what_nobody_wants(server: &TestServer, last: &mut Option<i64>) {
    let path = video(server, 130, 10_000).await;
    wait(server, &path, "in_progress").await;
    delete(server, &path).await;
    assert_eq!(logged(server, last).await.status, CANCELLED);

    let mut body = request(131);
    body["num_inference_steps"] = json!(10_000);
    let left = timeout(Duration::from_secs(3), server.post(GENERATIONS, &body)).await;
    assert!(left.is_err());
    assert_eq!(logged(server, last).await.status, CANCELLED);
    json(server.post(GENERATIONS, &request(132)).await, 200).await;
    logged(server, last).await;
}

/// Prompts for these requests belong to nobody who uses `ComfyUI`'s API, whatever the key.
async fn hides_the_prompts(server: &TestServer) {
    let path = video(server, 140, 10_000).await;
    wait(server, &path, "in_progress").await;
    assert_eq!(prompts(server, KEY).await, (vec![], vec![]));
    assert_eq!(read(server, KEY, "/history").await, json!({}));
    delete(server, &path).await;
    eventually(|| server.in_flight() == 0).await;
}

async fn refuses_what_does_not_fit(server: &TestServer, url: &str) {
    let mut body = request(150);
    body["quality"] = json!("high");
    let answer = json(server.post(GENERATIONS, &body).await, 400).await;
    let message = answer["error"]["message"].as_str().unwrap();
    assert!(message.contains("quality"), "{message}");

    // Only ComfyUI knows its models.
    let server = translating(url, None, "missing.safetensors").await;
    for path in [GENERATIONS, VIDEOS] {
        let answer = json(server.post(path, &request(151)).await, 400).await;
        let message = answer["error"]["message"].as_str().unwrap();
        assert!(message.contains("ckpt_name"), "{message}");
    }
    eventually(|| server.in_flight() == 0).await;
}

/// The other engine is only a mock, but the one that stands in is real.
async fn stands_in_for_a_full_engine(url: &str) {
    let native = Mock::start().await;
    let server = translating(url, Some(native.url()), MODEL).await;
    let (path, body) = (GENERATIONS, request(160));
    let answer = server.post(path, &body).await;
    assert_eq!(answer.headers()["x-llama-lb-target"], "a1");
    assert_eq!(
        json(answer, 200).await["data"][0]["b64_json"],
        json!(PICTURE)
    );
    native.hold(true);
    let first = server.post(path, &body);
    let second = async {
        eventually(|| server.in_flight() == 1).await;
        let answer = server.post(path, &body).await;
        assert_eq!(answer.headers()["x-llama-lb-target"], "a2");
        decode(&json(answer, 200).await);
        native.hold(false);
    };
    let (first, ()) = tokio::join!(first, second);
    assert_eq!(first.headers()["x-llama-lb-target"], "a1");
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs Docker and gigabytes for a model: make test-e2e-comfyui"]
async fn comfyui_e2e() {
    let container = start().await;
    let url = ready(&container, PORT, "/system_stats", "").await;
    let server = server(&url).await;
    let mut last = None;
    step!("health", is_healthy(&server));
    step!("known paths", answers_known_paths_only(&server));
    step!("a workflow", run(&server, workflow(10, 2), &mut last));
    step!("events", sends_events(&server, &mut last));
    step!(
        "a picture to start from",
        starts_from_a_picture(&server, &mut last)
    );
    step!("errors", passes_on_errors(&server, &mut last));
    step!("stopped prompts", stops_prompts(&server, &mut last));
    // The last one with this server, because it does not read all of its log entries.
    step!("two API keys", separates_keys(&server, &mut last));

    let server = translating(&url, None, MODEL).await;
    let mut last = None;
    step!(
        "the workflows are described",
        describes_the_workflows(&server)
    );
    step!("OpenAI: pictures", makes_pictures(&server, &mut last));
    // The default of the workflow, which whoever writes it puts into the folder of ComfyUI.
    let file = Part::bytes(mask(true)).file_name(NO_MASK);
    let upload = reqwest::Client::new().post(format!("{url}/upload/image"));
    let answer = upload.multipart(Form::new().part("image", file)).send();
    assert_eq!(json(answer.await.unwrap(), 200).await["name"], NO_MASK);
    step!("OpenAI: an edit", edits_a_picture(&server, &mut last));
    step!("OpenAI: a mask", edits_with_a_mask(&server, &mut last));
    step!("OpenAI: a video", makes_a_video(&server, &mut last));
    step!(
        "OpenAI: stopped requests",
        stops_what_nobody_wants(&server, &mut last)
    );
    step!("OpenAI: hidden prompts", hides_the_prompts(&server));
    step!("OpenAI: refusals", refuses_what_does_not_fit(&server, &url));
    step!("OpenAI: a full engine", stands_in_for_a_full_engine(&url));
}
