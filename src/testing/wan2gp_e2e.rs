//! An end-to-end test with the real `WanGP`, started by `make test-e2e`. `e2e/wan2gp` has its image.

use std::{
    io::Cursor,
    time::{Duration, Instant},
};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use image::{ImageFormat, Rgb, RgbImage};
use reqwest::multipart::{Form, Part};
use serde_json::{Value, json};
use testcontainers::{
    ContainerAsync, GenericImage, ImageExt,
    core::{IntoContainerPort, Mount, logs::LogFrame},
    runners::AsyncRunner,
};

use super::{KEY, TestServer};
use crate::{
    auth::api_key,
    config::{Api, Engine, Secret},
    health,
};

const IMAGE: &str = "llama-lb-e2e-wan2gp";
/// Keeps the models between runs.
const VOLUME: &str = "llama-lb-e2e-wan2gp";
const PORT: u16 = 7990;
/// The smallest models that `WanGP` has for pictures, for videos from a text, whose frames are also
/// pictures, and for videos from a picture.
const PICTURES: &str = "stable_diffusion_1_4";
const TEXT_VIDEOS: &str = "t2v_1.3B";
const VIDEOS: &str = "fun_inp_1.3B";
/// Without a GPU, and with a download the first time.
const PATIENCE: Duration = Duration::from_mins(60);
const SIZE: u32 = 256;

async fn start(key: &str) -> ContainerAsync<GenericImage> {
    let plugin = concat!(env!("CARGO_MANIFEST_DIR"), "/integrations/wan2gp");
    let container = GenericImage::new(IMAGE, "latest")
        .with_exposed_port(PORT.tcp())
        .with_env_var("LLAMA_LB_WAN2GP_HOST", "0.0.0.0")
        .with_env_var("LLAMA_LB_WAN2GP_KEY", key)
        .with_mount(
            Mount::bind_mount(plugin, "/wangp/plugins/wan2gp-llama-lb")
                .with_access_mode(testcontainers::core::AccessMode::ReadOnly),
        )
        .with_mount(Mount::volume_mount(VOLUME, "/wangp/ckpts"))
        .with_log_consumer(|frame: &LogFrame| {
            print!("  | {}", String::from_utf8_lossy(frame.bytes()));
        });
    container.start().await.expect("run `make test-e2e`")
}

/// llama-lb in front of `WanGP`: model-a makes pictures, model-b videos from pictures, and model-c
/// videos from texts.
async fn server(url: &str, key: &str) -> TestServer {
    TestServer::start(|c| {
        let mut model = c.models[1].clone();
        model.name = "model-c".into();
        c.models.push(model);
        c.backends[1].model = "model-c".into();
        for (backend, (model, api)) in c.backends.iter_mut().zip([
            (PICTURES, vec![Api::Images, Api::ComfyUi]),
            (TEXT_VIDEOS, vec![Api::Videos]),
            (VIDEOS, vec![Api::Videos]),
        ]) {
            url.clone_into(&mut backend.base_url);
            backend.engine = Engine::Wan2gp;
            backend.api = api;
            backend.slots = 1;
            backend.upstream_model = Some(model.into());
            backend.api_key = Some(Secret::new(key));
        }
    })
    .await
}

async fn json(response: reqwest::Response, status: u16) -> Value {
    let got = response.status();
    let text = response.text().await.unwrap();
    assert_eq!(got, status, "{text}");
    serde_json::from_str(&text).unwrap()
}

/// Broken arithmetic gives a picture of one colour, so there have to be several.
fn check_picture(data: &[u8]) {
    let picture = image::load_from_memory(data).unwrap().to_luma8();
    assert_eq!(picture.dimensions(), (SIZE, SIZE));
    let darkest = picture.iter().min().unwrap();
    let brightest = picture.iter().max().unwrap();
    assert!(brightest - darkest > 20, "{darkest} to {brightest}");
}

fn check_pictures(answer: &Value, count: usize) {
    let pictures = answer["data"].as_array().unwrap();
    assert_eq!(pictures.len(), count);
    for picture in pictures {
        check_picture(
            &STANDARD
                .decode(picture["b64_json"].as_str().unwrap())
                .unwrap(),
        );
    }
}

/// A picture to start a video from.
fn first_frame() -> Part {
    let shade = |value: u32| u8::try_from(value).unwrap();
    let picture = RgbImage::from_fn(SIZE, SIZE, |x, y| Rgb([shade(x), shade(y), 128]));
    let mut png = Cursor::new(Vec::new());
    picture.write_to(&mut png, ImageFormat::Png).unwrap();
    Part::bytes(png.into_inner()).file_name("start.png")
}

/// Starts a video and returns its path.
async fn video(server: &TestServer, steps: u32) -> String {
    let form = Form::new()
        .text("model", "model-b")
        .text("prompt", "waves on a beach")
        .text("size", format!("{SIZE}x{SIZE}"))
        .text("seconds", "0.3")
        .text("num_inference_steps", steps.to_string())
        .text("guidance_scale", "1")
        .part("first_frame", first_frame());
    let request = server.http.post(server.url("/v1/videos")).bearer_auth(KEY);
    let answer = json(request.multipart(form).send().await.unwrap(), 200).await;
    format!("/v1/videos/{}", answer["id"].as_str().unwrap())
}

/// Asks until the answer is the wanted one.
async fn wait(server: &TestServer, path: &str, done: impl Fn(&Value) -> bool) -> Value {
    let start = Instant::now();
    loop {
        let answer = json(server.get(path).await, 200).await;
        if done(&answer) {
            return answer;
        }
        assert_ne!(answer["status"], "failed", "{answer}");
        assert!(start.elapsed() < PATIENCE, "{answer}");
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

async fn describes_its_models(server: &TestServer) {
    let snapshot = server.app.live.snapshot();
    for (backend, pool) in snapshot.backends() {
        health::check(&server.app, backend, pool).await;
    }
    let models = json(server.get("/v1/models").await, 200).await;
    let of = |name: &str| {
        let mut models = models["data"].as_array().unwrap().iter();
        models.find(|m| m["id"] == name).unwrap()["capabilities"].clone()
    };
    let pictures = of("model-a");
    assert_eq!(pictures["image_generation"], true, "{pictures}");
    assert_eq!(pictures["image_edit"], false, "{pictures}");
    assert_eq!(pictures["default_size"], "512x512", "{pictures}");
    let videos = of("model-b");
    assert_eq!(videos["video_generation"], true, "{videos}");
    assert_eq!(videos["first_frame"], true, "{videos}");
    assert_eq!(videos["text_to_video"], false, "{videos}");
    assert_eq!(videos["image_from_video"], false, "{videos}");
    assert_eq!(videos["fps"], 16, "{videos}");
    let videos = of("model-c");
    assert_eq!(videos["text_to_video"], true, "{videos}");
    assert_eq!(videos["first_frame"], false, "{videos}");
    assert_eq!(videos["image_from_video"], true, "{videos}");
}

async fn makes_pictures(server: &TestServer, model: &str, count: usize) {
    let body = json!({
        "model": model, "prompt": "a lighthouse at sunset", "n": count, "seed": 1,
        "size": format!("{SIZE}x{SIZE}"), "num_inference_steps": 2, "guidance_scale": 1,
    });
    let answer = server.post("/v1/images/generations", &body).await;
    check_pictures(&json(answer, 200).await, count);
}

async fn makes_a_video_from_a_picture(server: &TestServer) {
    let path = video(server, 1).await;
    wait(server, &path, |video| video["status"] == "completed").await;
    let content = server.get(&format!("{path}/content")).await;
    assert_eq!(content.status(), 200);
    assert_eq!(&content.bytes().await.unwrap()[4..8], b"ftyp");
    let thumbnail = format!("{path}/content?variant=thumbnail");
    check_picture(&server.get(&thumbnail).await.bytes().await.unwrap());
}

/// `WanGP` has to be ready for the next job at once, instead of finishing the long one.
async fn stops_a_cancelled_video(server: &TestServer) {
    let path = video(server, 1000).await;
    // Not while it still loads the model.
    wait(server, &path, |video| video["phase"] == "inference").await;
    let request = server.http.delete(server.url(&path)).bearer_auth(KEY);
    assert_eq!(request.send().await.unwrap().status(), 200);
    makes_pictures(server, "model-a", 1).await;
}

async fn runs_a_workflow_of_comfyui(server: &TestServer) {
    let workflow = json!({
        "3": {"class_type": "KSampler", "inputs": {
            "model": ["4", 0], "seed": 7, "steps": 2, "cfg": 1, "sampler_name": "euler",
            "scheduler": "simple", "positive": ["6", 0], "negative": ["6", 0],
            "latent_image": ["5", 0], "denoise": 1,
        }},
        "4": {"class_type": "CheckpointLoaderSimple", "inputs": {"ckpt_name": PICTURES}},
        "5": {"class_type": "EmptyLatentImage", "inputs": {
            "width": SIZE, "height": SIZE, "batch_size": 1,
        }},
        "6": {"class_type": "CLIPTextEncode", "inputs": {"text": "a cat", "clip": ["4", 1]}},
        "8": {"class_type": "VAEDecode", "inputs": {"samples": ["3", 0], "vae": ["4", 2]}},
        "9": {"class_type": "SaveImage", "inputs": {"images": ["8", 0], "filename_prefix": "x"}},
    });
    let base = "/comfyui/model-a";
    let body = json!({"prompt": workflow});
    let answer = server.post(&format!("{base}/prompt"), &body).await;
    let id = json(answer, 200).await["prompt_id"].clone();
    let id = id.as_str().unwrap();
    let history = wait(server, &format!("{base}/history/{id}"), |history| {
        history.get(id).is_some()
    })
    .await;
    let entry = &history[id];
    assert_eq!(entry["status"]["status_str"], "success", "{entry}");
    let name = entry["outputs"]["9"]["images"][0]["filename"].as_str();
    let path = format!("{base}/view?filename={}&type=output", name.unwrap());
    check_picture(&server.get(&path).await.bytes().await.unwrap());
}

async fn refuses_what_it_cannot_do(server: &TestServer, url: &str) {
    let path = "/v1/images/generations";
    let body = json!({"model": "model-a", "prompt": "x", "strength": 1});
    json(server.post(path, &body).await, 400).await;
    // Only WanGP knows these limits.
    for (field, value) in [("n", json!(17)), ("loras", json!([{"name": "missing"}]))] {
        let body = json!({"model": "model-a", "prompt": "x", field: value});
        json(server.post(path, &body).await, 400).await;
    }
    let body = json!({"model": "model-b", "prompt": "x"});
    json(server.post("/v1/videos", &body).await, 400).await;
    let form = Form::new()
        .text("model", "model-a")
        .text("prompt", "x")
        .part("image", first_frame());
    let request = server.http.post(server.url("/v1/images/edits"));
    let answer = request.bearer_auth(KEY).multipart(form).send().await;
    json(answer.unwrap(), 400).await;

    let wrong = "a-wrong-key-0123456789";
    let server = self::server(url, wrong).await;
    let body = json!({"model": "model-a", "prompt": "x"});
    let answer = json(server.post(path, &body).await, 502).await;
    assert!(!answer.to_string().contains(wrong), "{answer}");
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs Docker, gigabytes of models and a lot of time: make test-e2e"]
async fn wan2gp_e2e() {
    let key = api_key::generate();
    let container = start(&key).await;
    let port = container.get_host_port_ipv4(PORT).await.unwrap();
    let url = format!("http://127.0.0.1:{port}");
    let http = reqwest::Client::new();
    let health = format!("{url}/health");
    let begin = Instant::now();
    while !http
        .get(&health)
        .bearer_auth(&key)
        .send()
        .await
        .is_ok_and(|answer| answer.status() == 200)
    {
        assert!(container.is_running().await.unwrap(), "WanGP has ended");
        assert!(begin.elapsed() < Duration::from_mins(5), "no answer");
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    assert_eq!(http.get(&health).send().await.unwrap().status(), 401);
    println!("ok: WanGP starts with the plugin ({:.0?})", begin.elapsed());

    let server = server(&url, &key).await;
    macro_rules! step {
        ($name:literal, $step:expr) => {
            let begin = Instant::now();
            println!("{}...", $name);
            $step.await;
            println!("ok: {} ({:.0?})", $name, begin.elapsed());
        };
    }
    step!("the models are described", describes_its_models(&server));
    step!(
        "requests are refused",
        refuses_what_it_cannot_do(&server, &url)
    );
    step!("pictures", makes_pictures(&server, "model-a", 2));
    step!("a ComfyUI workflow", runs_a_workflow_of_comfyui(&server));
    step!(
        "a video from a picture",
        makes_a_video_from_a_picture(&server)
    );
    step!(
        "pictures of a video model",
        makes_pictures(&server, "model-c", 2)
    );
    step!("a cancelled video", stops_a_cancelled_video(&server));
}
