//! What the end-to-end tests with real engines share.

use std::time::{Duration, Instant};

use serde_json::Value;
use testcontainers::{ContainerAsync, GenericImage, core::logs::LogFrame};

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

/// Waits until the engine in the container is healthy, and returns its URL.
pub async fn ready(container: &ContainerAsync<GenericImage>, port: u16, key: &str) -> String {
    let port = container.get_host_port_ipv4(port).await.unwrap();
    let url = format!("http://127.0.0.1:{port}");
    let http = reqwest::Client::new();
    let begin = Instant::now();
    while !http
        .get(format!("{url}/health"))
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
