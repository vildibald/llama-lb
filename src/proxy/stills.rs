//! Pictures from models that only make videos, for engines that leave this to their clients. The
//! model makes its shortest video, whose frames are the pictures.

use std::io::Cursor;

use axum::http::{HeaderMap, StatusCode};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use image::{DynamicImage, ImageFormat, RgbImage, codecs::jpeg::JpegEncoder};
use openh264::{
    decoder::{DecodeOptions, DecodedYUV, Decoder, Flush},
    formats::YUVSource,
};
use re_mp4::{Mp4, StsdBoxContent, TrackKind};
use reqwest::{Method, Response};
use serde_json::Value;

use super::{
    forward::{SendError, Target, send_request},
    media::{MediaBody, Part},
    videos::{self, ENDPOINT},
    wan2gp::{self, Cancel, Output, count, invalid},
};
use crate::{error::ApiError, health, jobs::POLL_TIMEOUT, router::Choice, state::App};

/// How many pictures a video gives if the client names no number, and at most.
const FRAMES: usize = 5;
/// Engines raise this to the shortest video of the model.
const SECONDS: f64 = 0.001;
const JPEG_QUALITY: u8 = 95;
/// Fields of image requests that have no effect here.
const IGNORED: [&str; 4] = [
    "partial_images",
    "moderation",
    "style",
    "output_compression",
];

/// What a client wants.
struct Wanted {
    output: Output,
    count: Option<usize>,
}

impl Wanted {
    /// Reads a field, and returns whether the engine has to know it.
    fn read(&mut self, name: &str, value: &Value) -> Result<bool, ApiError> {
        if value.is_null() || IGNORED.contains(&name) || self.output.read(name, value)? {
            return Ok(false);
        }
        match name {
            "seconds" => Err(invalid("a picture has no \"seconds\"")),
            "n" => {
                let wanted = count(value)?;
                let known = (1..=FRAMES).zip([1.0, 2.0, 3.0, 4.0, 5.0]);
                let found = known.into_iter().find(|(_, n)| (n - wanted).abs() < 0.5);
                let (found, _) = found.ok_or_else(|| {
                    invalid(format!(
                        "\"n\" can be at most {FRAMES}, because this model makes its pictures out \
                         of one video"
                    ))
                })?;
                self.count = Some(found);
                Ok(false)
            }
            "size" | "quality" | "background" => Ok(value != "auto"),
            _ => Ok(true),
        }
    }
}

/// Turns a request for pictures into one for the shortest video.
fn translate(body: &MediaBody, model: &str) -> Result<(MediaBody, Wanted), ApiError> {
    let mut wanted = Wanted {
        output: Output::new("image_generation"),
        count: None,
    };
    let mut video = match body {
        MediaBody::Json(fields) => {
            let mut kept = serde_json::Map::new();
            for (name, value) in fields {
                if wanted.read(name, value)? {
                    kept.insert(name.clone(), value.clone());
                }
            }
            kept.insert("seconds".to_owned(), SECONDS.into());
            MediaBody::Json(kept)
        }
        MediaBody::Form(parts) => {
            let mut kept = Vec::new();
            for part in parts {
                let name = part.name();
                if part.is_file() {
                    return Err(invalid(format!("this model takes no file {name:?}")));
                }
                let text = std::str::from_utf8(part.data())
                    .map_err(|_| invalid(format!("{name:?} is not a text")))?;
                if wanted.read(name, &text.into())? {
                    kept.push(part.clone());
                }
            }
            kept.push(Part::text("seconds".to_owned(), SECONDS.to_string()));
            MediaBody::Form(kept)
        }
    };
    video.set_model(model);
    Ok((video, wanted))
}

/// Makes pictures. The answer is in the format of `OpenAI`.
pub async fn generate(
    app: &App,
    choice: &Choice<'_>,
    headers: &HeaderMap,
    body: &MediaBody,
) -> Result<Result<Response, SendError>, ApiError> {
    let target = Target::local(choice.backend, ENDPOINT);
    let (video, mut wanted) = translate(body, target.model)?;
    let card = health::card_url(choice.backend).and_then(|url| choice.slot.pool().card(&url));
    if card.is_some_and(|card| card.capabilities["video_min_frames"] == 1) {
        if wanted.count.is_some_and(|count| count > 1) {
            return Err(invalid(
                "this model makes one picture at a time, so \"n\" must be 1",
            ));
        }
        wanted.count = Some(1);
    }
    let request = video.attach(app.http.post(&target.url))?;
    Ok(run(app, choice, headers, request, &wanted).await)
}

async fn run(
    app: &App,
    choice: &Choice<'_>,
    headers: &HeaderMap,
    request: reqwest::RequestBuilder,
    wanted: &Wanted,
) -> Result<Response, SendError> {
    // Goes on when the client leaves, or nobody could cancel the video.
    let (http, backend, headers) = (app.http.clone(), choice.backend.clone(), headers.clone());
    let start = tokio::spawn(async move {
        let target = Target::local(&backend, ENDPOINT);
        let response = send_request(request, &target, &headers).await?;
        if !response.status().is_success() {
            return Ok(Err(response));
        }
        let state: Value = response.json().await.map_err(lost)?;
        let id = state["id"].as_str().filter(|id| videos::is_plain(id));
        let id = id.ok_or_else(|| SendError::Lost("it did not answer with a video".to_owned()))?;
        let url = format!("{}/{id}", target.url);
        let mut cancel = http.request(Method::DELETE, &url);
        if let Some(key) = target.api_key {
            cancel = cancel.bearer_auth(key.expose());
        }
        Ok(Ok((id.to_owned(), url, Cancel::new(cancel))))
    });
    let started = start
        .await
        .map_err(|error| SendError::Lost(error.to_string()))??;
    let (id, url, cancel) = match started {
        Ok(started) => started,
        Err(refusal) => return Ok(refusal),
    };

    let (target, headers) = (Target::local(choice.backend, ENDPOINT), HeaderMap::new());
    let get = |url: &str| app.http.get(url);
    let ask = || send_request(get(&url).timeout(POLL_TIMEOUT), &target, &headers);
    let end = wan2gp::wait(&id, ask).await?;
    if end["status"] != "completed" {
        let message = end["error"]["message"].as_str();
        let message = message.unwrap_or("the engine did not complete the picture");
        return Ok(failed(message));
    }
    // The first frame is there as a picture, which has not gone through the compression of a video.
    let is_one = wanted.count == Some(1);
    let variant = if is_one { "?variant=thumbnail" } else { "" };
    let content = get(&format!("{url}/content{variant}"));
    let response = send_request(content, &target, &headers).await?;
    if !response.status().is_success() {
        return Ok(failed("the engine did not hand out its picture"));
    }
    let data = response.bytes().await.map_err(lost)?;
    drop(cancel);

    let (format, count) = (wanted.output.format.clone(), wanted.count.unwrap_or(FRAMES));
    let pictures = tokio::task::spawn_blocking(move || {
        if is_one {
            return Ok(vec![convert(&data, &format)?]);
        }
        let frames = frames(&data, count)?;
        let encoded = frames
            .into_iter()
            .map(|frame| encode(&frame.into(), &format));
        encoded.collect::<anyhow::Result<Vec<_>>>()
    });
    let pictures = pictures.await.map_err(anyhow::Error::from).flatten();
    Ok(match pictures {
        Ok(pictures) => {
            let pictures = pictures.iter().map(|data| STANDARD.encode(data)).collect();
            wan2gp::show(pictures, &wanted.output)
        }
        Err(error) => {
            tracing::warn!(
                backend = choice.backend.id,
                "pictures of a video: {error:#}"
            );
            failed("the engine sent a video that cannot be read")
        }
    })
}

fn lost(error: reqwest::Error) -> SendError {
    SendError::Lost(error.without_url().to_string())
}

fn failed(message: &str) -> Response {
    wan2gp::failure(StatusCode::INTERNAL_SERVER_ERROR, message)
}

/// A picture in another format.
fn convert(data: &[u8], format: &str) -> anyhow::Result<Vec<u8>> {
    let is_same = image::guess_format(data)? == format_of(format);
    if is_same {
        return Ok(data.to_vec());
    }
    encode(&image::load_from_memory(data)?, format)
}

fn format_of(name: &str) -> ImageFormat {
    match name {
        "jpeg" => ImageFormat::Jpeg,
        "webp" => ImageFormat::WebP,
        _ => ImageFormat::Png,
    }
}

pub fn encode(picture: &DynamicImage, format: &str) -> anyhow::Result<Vec<u8>> {
    let picture = picture.to_rgb8();
    let mut data = Vec::new();
    match format_of(format) {
        ImageFormat::Jpeg => {
            picture.write_with_encoder(JpegEncoder::new_with_quality(&mut data, JPEG_QUALITY))?;
        }
        format => picture.write_to(&mut Cursor::new(&mut data), format)?,
    }
    Ok(data)
}

/// Pictures spread evenly over an H.264 video, with the first and the last one. A shorter video
/// gives all it has.
pub fn frames(file: &[u8], count: usize) -> anyhow::Result<Vec<RgbImage>> {
    let mp4 = Mp4::read_bytes(file)?;
    let mut tracks = mp4.tracks().values();
    let track = tracks
        .find(|track| track.kind == Some(TrackKind::Video))
        .ok_or_else(|| anyhow::anyhow!("no video track"))?;
    let StsdBoxContent::Avc1(description) = &track.trak(&mp4).mdia.minf.stbl.stsd.contents else {
        anyhow::bail!("not H.264");
    };
    let config = &description.avcc;
    let length_size = usize::from(config.length_size_minus_one) + 1;
    let total = track.samples.len();
    let count = count.min(total);
    let wanted: Vec<_> = (0..count)
        .map(|index| index * (total - 1) / (count - 1).max(1))
        .collect();

    let mut packet = Vec::new();
    let parameters = config.sequence_parameter_sets.iter();
    for unit in parameters.chain(&config.picture_parameter_sets) {
        push_unit(&mut packet, &unit.bytes);
    }
    let mut decoder = Decoder::new()?;
    let (mut found, mut seen) = (Vec::new(), 0);
    let mut take = |frame: &DecodedYUV<'_>| {
        if wanted.contains(&seen) {
            found.push(to_rgb(frame));
        }
        seen += 1;
    };
    for sample in &track.samples {
        let start = usize::try_from(sample.offset)?;
        let end = start.saturating_add(usize::try_from(sample.size)?);
        let mut rest = file
            .get(start..end)
            .ok_or_else(|| anyhow::anyhow!("the file is cut off"))?;
        while let Some((length, after)) = rest.split_at_checked(length_size) {
            let length = length.iter().fold(0, |sum, b| sum << 8 | usize::from(*b));
            let Some((unit, after)) = after.split_at_checked(length) else {
                anyhow::bail!("the video is damaged");
            };
            push_unit(&mut packet, unit);
            rest = after;
        }
        // Frames come out in the order in which they are shown, some of them later.
        let options = DecodeOptions::new().flush_after_decode(Flush::NoFlush);
        if let Some(frame) = decoder.decode_with_options(&packet, options)? {
            take(&frame);
        }
        packet.clear();
    }
    for frame in decoder.flush_remaining()? {
        take(&frame);
    }
    anyhow::ensure!(!found.is_empty(), "no frames");
    Ok(found)
}

/// Adds a unit of H.264 the way decoders want it, behind a start code.
fn push_unit(packet: &mut Vec<u8>, unit: &[u8]) {
    packet.extend([0, 0, 0, 1]);
    packet.extend(unit);
}

/// Colours of BT.709 in the limited range, which is what engines write.
fn to_rgb(frame: &DecodedYUV<'_>) -> RgbImage {
    let (width, height) = frame.dimensions();
    let (y_stride, u_stride, v_stride) = frame.strides();
    let side = |length: usize| u32::try_from(length).unwrap_or(0);
    RgbImage::from_fn(side(width), side(height), |x, y| {
        let (x, y) = (x as usize, y as usize);
        let half = |plane: &[u8], stride: usize| i32::from(plane[y / 2 * stride + x / 2]) - 128;
        let light = (i32::from(frame.y()[y * y_stride + x]) - 16) * 298;
        let (u, v) = (half(frame.u(), u_stride), half(frame.v(), v_stride));
        let colour = |sum: i32| u8::try_from(((sum + 128) >> 8).clamp(0, 255)).unwrap_or(0);
        image::Rgb([
            colour(light + 459 * v),
            colour(light - 55 * u - 136 * v),
            colour(light + 541 * u),
        ])
    })
}

#[cfg(test)]
mod tests {
    use reqwest::multipart::Form;
    use serde_json::json;

    use super::*;
    use crate::{
        config::{Api, Config, Engine, Modality},
        testing::{KEY, Mock, TestServer, eventually},
    };

    const GENERATIONS: &str = "/v1/images/generations";
    /// 17 frames of 64x32, some of them B-frames: red on the left, and on the right a grey that gets
    /// lighter by 12 with every frame. It also has sound.
    const CLIP: &[u8] = include_bytes!("../../tests/fixtures/frames.mp4");

    /// Only a1 is there, which makes videos, one at a time.
    async fn server(mock: &Mock, edit: impl FnOnce(&mut Config)) -> TestServer {
        let url = mock.url();
        TestServer::start(|c| {
            for backend in &mut c.backends {
                backend.base_url.clone_from(&url);
                backend.engine = Engine::Radiance;
                backend.api = vec![Api::Videos];
                backend.slots = 1;
                backend.upstream_model = Some("org/upstream".into());
            }
            c.backends[1].enabled = false;
            c.backends[2].enabled = false;
            edit(c);
        })
        .await
    }

    /// What the engine shows as the first frame, unlike anything in the clip.
    fn blue() -> Vec<u8> {
        let picture = RgbImage::from_pixel(64, 32, image::Rgb([0, 0, 255]));
        encode(&picture.into(), "webp").unwrap()
    }

    async fn check_health(server: &TestServer) {
        let snapshot = server.app.live.snapshot();
        let (backend, pool) = snapshot.backends().next().unwrap();
        health::check(&server.app, backend, pool).await;
    }

    fn pictures(answer: &Value) -> Vec<(ImageFormat, RgbImage)> {
        let data = answer["data"].as_array().unwrap().iter();
        data.map(|item| {
            let data = STANDARD.decode(item["b64_json"].as_str().unwrap()).unwrap();
            let picture = image::load_from_memory(&data).unwrap().to_rgb8();
            (image::guess_format(&data).unwrap(), picture)
        })
        .collect()
    }

    fn assert_colour(picture: &RgbImage, x: u32, expected: [u8; 3]) {
        let found = picture.get_pixel(x, 16).0;
        let is_close = found.iter().zip(expected).all(|(a, b)| a.abs_diff(b) <= 6);
        assert!(is_close, "{found:?} instead of {expected:?}");
    }

    #[test]
    fn frames_are_spread_over_the_video_in_order() {
        for (count, greys) in [
            (5, vec![0, 48, 96, 144, 192]),
            (2, vec![0, 192]),
            (1, vec![0]),
        ] {
            let found = frames(CLIP, count).unwrap();
            assert_eq!(found.len(), greys.len());
            for (frame, grey) in found.iter().zip(greys) {
                assert_eq!(frame.dimensions(), (64, 32));
                assert_colour(frame, 10, [255, 0, 0]);
                assert_colour(frame, 50, [grey; 3]);
            }
        }
        assert_eq!(frames(CLIP, 100).unwrap().len(), 17);
        assert!(frames(b"no video", 5).is_err());
        assert!(frames(&CLIP[..CLIP.len() / 2], 5).is_err());
    }

    #[tokio::test]
    async fn a_video_model_gives_five_pictures() {
        let mock = Mock::start().await;
        mock.clip(&blue(), CLIP);
        let server = server(&mock, |_| {}).await;
        for (format, expected) in [
            ("png", ImageFormat::Png),
            ("jpeg", ImageFormat::Jpeg),
            ("webp", ImageFormat::WebP),
        ] {
            let body = json!({
                "model": "default", "prompt": "a lighthouse", "size": "64x32", "seed": 7,
                "quality": "auto", "user": null, "output_format": format,
                "response_format": "b64_json",
            });
            let response = server.post(GENERATIONS, &body).await;
            assert_eq!(response.status(), 200);
            assert_eq!(response.headers()["x-llama-lb-target"], "a1");
            let answer: Value = response.json().await.unwrap();
            assert_eq!(answer["output_format"], format);
            let pictures = pictures(&answer);
            assert_eq!(pictures.len(), 5);
            for ((format, picture), grey) in pictures.iter().zip([0, 48, 96, 144, 192]) {
                assert_eq!(*format, expected);
                assert_colour(picture, 50, [grey; 3]);
            }
        }
        let seen = &mock.requests()[0];
        assert_eq!(seen.path, "/v1/videos");
        assert_eq!(
            seen.body,
            json!({
                "model": "org/upstream", "prompt": "a lighthouse", "size": "64x32", "seed": 7,
                "seconds": 0.001,
            })
        );
        eventually(|| mock.video_ids().is_empty() && server.in_flight() == 0).await;
        // It was never a video of the client.
        let list: Value = server.get("/v1/videos").await.json().await.unwrap();
        assert_eq!(list["data"], json!([]));
    }

    #[tokio::test]
    async fn one_picture_is_the_first_frame_of_the_engine() {
        let mock = Mock::start().await;
        mock.clip(&blue(), CLIP);
        let server = server(&mock, |_| {}).await;
        let mut body = json!({"model": "default", "prompt": "x", "n": 1});
        let is_blue = |answer: &Value| {
            let pictures = pictures(answer);
            assert_eq!(pictures.len(), 1);
            assert_eq!(pictures[0].0, ImageFormat::Png);
            assert_colour(&pictures[0].1, 50, [0, 0, 255]);
        };
        is_blue(&server.post(GENERATIONS, &body).await.json().await.unwrap());

        // Without a number, the model decides.
        body["n"] = Value::Null;
        mock.capabilities(json!({"video_min_frames": 1}));
        check_health(&server).await;
        is_blue(&server.post(GENERATIONS, &body).await.json().await.unwrap());
        body["n"] = 2.into();
        assert_eq!(server.post(GENERATIONS, &body).await.status(), 400);
        mock.capabilities(json!({"video_min_frames": 17}));
        check_health(&server).await;
        let answer = server.post(GENERATIONS, &body).await.json().await.unwrap();
        assert_eq!(pictures(&answer).len(), 2);
    }

    #[tokio::test]
    async fn forms_and_streams_work_too() {
        let mock = Mock::start().await;
        mock.clip(&blue(), CLIP);
        let server = server(&mock, |_| {}).await;
        let form = Form::new()
            .text("model", "default")
            .text("prompt", "größer")
            .text("n", "3")
            .text("stream", "true");
        let request = server.http.post(server.url(GENERATIONS)).bearer_auth(KEY);
        let response = request.multipart(form).send().await.unwrap();
        assert_eq!(response.headers()["content-type"], "text/event-stream");
        let text = response.text().await.unwrap();
        assert_eq!(
            text.matches("event: image_generation.completed\n").count(),
            3
        );
        let body = mock.requests()[0].body.clone();
        let sent: Vec<_> = body
            .as_array()
            .unwrap()
            .iter()
            .map(|p| &p["name"])
            .collect();
        assert_eq!(sent, ["model", "prompt", "seconds"]);
    }

    #[tokio::test]
    async fn what_a_video_model_cannot_do_is_refused() {
        let mock = Mock::start().await;
        let server = server(&mock, |_| {}).await;
        for (field, value) in [
            ("n", json!(6)),
            ("n", json!(0)),
            ("seconds", json!(5)),
            ("response_format", json!("url")),
            ("output_format", json!("gif")),
        ] {
            let body = json!({"model": "default", "prompt": "x", field: value});
            let response = server.post(GENERATIONS, &body).await;
            assert_eq!(response.status(), 400, "{body}");
            let text = response.text().await.unwrap();
            assert!(text.contains(field), "{text}");
        }
        let body = json!({"model": "default", "prompt": "x"});
        for path in ["/v1/images/edits", "/v1/images/mask"] {
            let response = server.post(path, &body).await;
            assert_eq!(response.status(), 400);
            let text = response.text().await.unwrap();
            assert!(text.contains("edits pictures"), "{text}");
        }
        assert_eq!(mock.requests().len(), 0);

        // The engine knows best what else is wrong.
        mock.status(400);
        let response = server.post(GENERATIONS, &body).await;
        assert_eq!(response.status(), 400);
        assert_eq!(response.text().await.unwrap(), "mock error");
        assert_eq!(server.in_flight(), 0);
    }

    #[tokio::test]
    async fn the_tags_turn_it_off() {
        let mock = Mock::start().await;
        let server = server(&mock, |c| {
            c.backends[0].output = [Modality::Video].into();
        })
        .await;
        let body = json!({"model": "default", "prompt": "x"});
        assert_eq!(server.post(GENERATIONS, &body).await.status(), 400);
        assert_eq!(mock.requests().len(), 0);
    }

    #[tokio::test]
    async fn failed_and_unreadable_videos_are_errors_and_are_removed() {
        let mock = Mock::start().await;
        let server = server(&mock, |_| {}).await;
        let body = json!({"model": "default", "prompt": "x"});
        let fail = async {
            eventually(|| mock.video_ids().len() == 1).await;
            assert_eq!(server.in_flight(), 1);
            mock.videos("failed");
        };
        let (response, ()) = tokio::join!(server.post(GENERATIONS, &body), fail);
        assert_eq!(response.status(), 500);
        mock.clip(b"no picture", b"no video");
        for n in [json!(1), json!(null)] {
            let body = json!({"model": "default", "prompt": "x", "n": n});
            let response = server.post(GENERATIONS, &body).await;
            assert_eq!(response.status(), 500);
            let text = response.text().await.unwrap();
            assert!(text.contains("cannot be read"), "{text}");
        }
        eventually(|| mock.video_ids().is_empty() && server.in_flight() == 0).await;
    }

    #[tokio::test]
    async fn a_client_that_leaves_cancels_the_video() {
        let mock = Mock::start().await;
        let server = server(&mock, |_| {}).await;
        let body = json!({"model": "default", "prompt": "x"});
        tokio::select! {
            _ = server.post(GENERATIONS, &body) => panic!("the video has not ended"),
            () = eventually(|| mock.video_ids().len() == 1) => {}
        }
        eventually(|| mock.video_ids().is_empty() && server.in_flight() == 0).await;

        // Also when the engine has not even named the video yet.
        mock.hold(true);
        tokio::select! {
            _ = server.post(GENERATIONS, &body) => panic!("the mock was held"),
            () = eventually(|| mock.requests().len() == 2) => {}
        }
        eventually(|| server.in_flight() == 0).await;
        mock.hold(false);
        eventually(|| mock.removed_videos() == 2).await;
        assert_eq!(mock.video_ids(), Vec::<String>::new());
    }
}
