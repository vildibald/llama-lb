//! What the end-to-end tests with real engines share.

use std::{
    io::Cursor,
    time::{Duration, Instant},
};

use image::{ImageFormat, Rgb, RgbImage};
use serde_json::Value;
use testcontainers::{ContainerAsync, GenericImage, core::logs::LogFrame};
use tokio::time::sleep;

use super::TestServer;
use crate::db::{LogEntry, LogFilter};

/// The width and height of the pictures.
pub const SIZE: u32 = 256;

/// Runs a step of a test and prints how long it took.
macro_rules! step {
    ($name:literal, $step:expr) => {
        let begin = std::time::Instant::now();
        println!("{}...", $name);
        $step.await;
        println!("ok: {} ({:.0?})", $name, begin.elapsed());
    };
}
pub(super) use step;

pub fn print_log(frame: &LogFrame) {
    print!("  | {}", String::from_utf8_lossy(frame.bytes()));
}

/// Waits until the engine in the container answers 200 at `path`, and returns its URL.
pub async fn ready(
    container: &ContainerAsync<GenericImage>,
    port: u16,
    path: &str,
    key: &str,
) -> String {
    let port = container.get_host_port_ipv4(port).await.unwrap();
    let url = format!("http://127.0.0.1:{port}");
    let http = reqwest::Client::new();
    let begin = Instant::now();
    while !http
        .get(format!("{url}{path}"))
        .bearer_auth(key)
        .send()
        .await
        .is_ok_and(|answer| answer.status() == 200)
    {
        let running = container.is_running().await.unwrap();
        assert!(running, "the engine has ended");
        assert!(begin.elapsed() < Duration::from_mins(5), "no answer");
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    println!("ok: the engine starts ({:.0?})", begin.elapsed());
    url
}

pub async fn json(response: reqwest::Response, status: u16) -> Value {
    let got = response.status();
    let text = response.text().await.unwrap();
    assert_eq!(got, status, "{text}");
    serde_json::from_str(&text).unwrap()
}

/// Waits for the log entry of the only request since the last call.
pub async fn logged(server: &TestServer, last: &mut Option<i64>) -> LogEntry {
    let filter = LogFilter {
        after: *last,
        ..LogFilter::default()
    };
    let begin = Instant::now();
    loop {
        let mut entries = server.app.db.requests(&filter, 10).await.unwrap();
        assert!(entries.len() < 2, "{entries:?}");
        if let Some(entry) = entries.pop() {
            *last = Some(entry.id);
            return entry;
        }
        assert!(begin.elapsed() < Duration::from_secs(10), "not logged");
        sleep(Duration::from_millis(50)).await;
    }
}

/// Broken arithmetic gives a picture of one colour, so there have to be several.
pub fn check_picture(data: &[u8]) {
    let picture = image::load_from_memory(data).unwrap().to_luma8();
    assert_eq!(picture.dimensions(), (SIZE, SIZE));
    let darkest = picture.iter().min().unwrap();
    let brightest = picture.iter().max().unwrap();
    assert!(brightest - darkest > 20, "{darkest} to {brightest}");
}

/// The mean difference between two pictures, of 255 at most.
pub fn difference(a: &[u8], b: &[u8]) -> f64 {
    let [a, b] = [a, b].map(|data| image::load_from_memory(data).unwrap().to_rgb8());
    assert_eq!(a.dimensions(), b.dimensions());
    let sum: u32 = a
        .iter()
        .zip(b.iter())
        .map(|(a, b)| u32::from(a.abs_diff(*b)))
        .sum();
    f64::from(sum) / f64::from(SIZE * SIZE * 3)
}

/// A picture to start from.
pub fn gradient(size: u32) -> Vec<u8> {
    let shade = |value: u32| u8::try_from(value * 256 / size).unwrap();
    let picture = RgbImage::from_fn(size, size, |x, y| Rgb([shade(x), shade(y), 128]));
    let mut png = Cursor::new(Vec::new());
    picture.write_to(&mut png, ImageFormat::Png).unwrap();
    png.into_inner()
}
