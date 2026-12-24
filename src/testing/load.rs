//! A load test, started by `make load-test`. It compares llama-lb with the mock backend alone and
//! checks that nothing was lost or counted wrong.

use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use super::{KEY, Mock, TestServer, chat, eventually};

const CLIENTS: usize = 64;
const REQUESTS: usize = 20_000;

/// Far less than any model needs, so llama-lb has much more to do than in real use.
const ANSWER_TIME: Duration = Duration::from_millis(5);

/// Sends the requests from all clients at once and returns how long each took, sorted.
async fn run(url: String, stream: bool) -> (Vec<Duration>, Duration) {
    let http = reqwest::Client::new();
    let sent_by_all = Arc::new(AtomicUsize::new(0));
    let start = Instant::now();
    let clients: Vec<_> = (0..CLIENTS)
        .map(|_| {
            let (http, url) = (http.clone(), url.clone());
            let sent_by_all = Arc::clone(&sent_by_all);
            tokio::spawn(async move {
                let body = chat("model-a", stream);
                let mut times = Vec::new();
                while sent_by_all.fetch_add(1, Ordering::Relaxed) < REQUESTS {
                    let sent = Instant::now();
                    let request = http.post(&url).bearer_auth(KEY).json(&body);
                    let response = request.send().await.unwrap();
                    assert_eq!(response.status(), 200);
                    response.bytes().await.unwrap();
                    times.push(sent.elapsed());
                }
                times
            })
        })
        .collect();
    let mut times = Vec::with_capacity(REQUESTS);
    for client in clients {
        times.extend(client.await.unwrap());
    }
    let took = start.elapsed();
    times.sort_unstable();
    (times, took)
}

fn print(name: &str, (times, took): &(Vec<Duration>, Duration)) {
    let requests = f64::from(u32::try_from(times.len()).unwrap());
    println!(
        "{name:<24} {:>7.0} requests/s   median {:>6.2} ms   p99 {:>6.2} ms",
        requests / took.as_secs_f64(),
        percentile_ms(times, 50),
        percentile_ms(times, 99),
    );
}

/// The `part`-th percentile (0-100) of sorted durations, in milliseconds.
fn percentile_ms(times: &[Duration], part: usize) -> f64 {
    times[times.len() * part / 100].as_secs_f64() * 1000.0
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "takes a while and says something only in a release build: make load-test"]
async fn load_test() {
    let mock = Mock::start().await;
    mock.delays(ANSWER_TIME, Duration::ZERO);
    let server = TestServer::start(|c| {
        for backend in &mut c.backends {
            backend.base_url = mock.url();
            backend.slots = 32;
        }
    })
    .await;
    println!(
        "{REQUESTS} requests from {CLIENTS} clients, 2 backends with 32 slots each, {ANSWER_TIME:?} per answer"
    );
    let path = "/v1/chat/completions";
    for (name, stream) in [("whole answers", false), ("streams", true)] {
        print(
            &format!("{name}, direct"),
            &run(mock.url() + path, stream).await,
        );
        print(
            &format!("{name}, llama-lb"),
            &run(server.url(path), stream).await,
        );
    }

    eventually(|| server.in_flight() == 0).await;
    let logged = i64::try_from(2 * REQUESTS).unwrap();
    let start = Instant::now();
    while server.app.db.count_requests().await < logged {
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "requests are missing in the log"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    crate::metrics::save_slot_usage(&server.app, true).await;
    let minutes = server.app.db.slot_minutes(0, i64::MAX).await.unwrap();
    assert_eq!(minutes.iter().map(|m| m.requests).sum::<i64>(), logged);
    assert!(minutes.iter().all(|m| m.peak <= 32));
    println!("all requests are in the log and in the slot usage, no slot is left in use");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percentile_ms_picks_the_index_for_the_part() {
        let times: Vec<Duration> = (1..=4).map(Duration::from_millis).collect();
        assert_eq!(percentile_ms(&times, 0), 1.0);
        // `4 * 50 / 100` is 2, so the median of four values is the third one.
        assert_eq!(percentile_ms(&times, 50), 3.0);
        // `4 * 99 / 100` is 3, so p99 is the largest value.
        assert_eq!(percentile_ms(&times, 99), 4.0);
    }

    #[test]
    fn percentile_ms_of_a_single_value_is_that_value() {
        let times = [Duration::from_millis(7)];
        assert_eq!(percentile_ms(&times, 50), 7.0);
        assert_eq!(percentile_ms(&times, 99), 7.0);
    }
}
