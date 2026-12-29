//! The process that reads files. Unit tests cannot start it, because they are another program.

#[allow(dead_code)]
#[path = "../src/testing/files.rs"]
mod files;

use std::{
    fs,
    io::{Read, Write},
    net::TcpListener,
    process::{Child, Command, Output, Stdio},
    time::{Duration, Instant},
};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde_json::{Value, json};

const PROGRAM: &str = env!("CARGO_BIN_EXE_llama-lb");

fn extract(kind: &str) -> Child {
    let mut command = Command::new(PROGRAM);
    command.args(["extract", kind]).env_clear().current_dir("/");
    let pipes = command.stdin(Stdio::piped()).stdout(Stdio::piped());
    pipes.stderr(Stdio::null()).spawn().unwrap()
}

fn text(kind: &str, data: &[u8]) -> Output {
    let mut child = extract(kind);
    // It may end before it has read everything.
    let _ = child.stdin.take().unwrap().write_all(data);
    child.wait_with_output().unwrap()
}

#[test]
fn reads_files_without_a_config() {
    let word = files::docx("<w:p><w:r><w:t>Žltý kôň</w:t></w:r></w:p>");
    for (kind, data, expected) in [
        ("pdf", files::pdf(&["Hello"]), "Hello"),
        ("office", word, "Žltý kôň"),
        ("html", b"<p>a &amp; b".to_vec(), "a & b"),
    ] {
        let output = text(kind, &data);
        assert_eq!(output.status.code(), Some(0), "{kind}");
        assert_eq!(String::from_utf8(output.stdout).unwrap(), expected);
    }
    let output = text("office", &files::zip(&[("xl/workbook.xml", "")]));
    assert_eq!(output.status.code(), Some(3));
    assert!(String::from_utf8(output.stdout).unwrap().contains("CSV"));
}

#[cfg(target_os = "linux")]
#[test]
fn limits_itself() {
    let mut child = extract("pdf");
    let path = format!("/proc/{}/limits", child.id());
    let start = Instant::now();
    let has = |limits: &str, name: &str, value: &str| {
        let mut lines = limits.lines().filter(|line| line.starts_with(name));
        lines.any(|line| {
            line[name.len()..]
                .split_whitespace()
                .take(2)
                .all(|v| v == value)
        })
    };
    // It waits for the file by then.
    loop {
        let limits = fs::read_to_string(&path).unwrap();
        if has(&limits, "Max address space", "1073741824")
            && has(&limits, "Max cpu time", "90")
            && has(&limits, "Max file size", "0")
        {
            break;
        }
        assert!(start.elapsed() < Duration::from_secs(10), "{limits}");
        std::thread::sleep(Duration::from_millis(10));
    }
    child.kill().unwrap();
    child.wait().unwrap();
}

#[cfg(target_os = "linux")]
#[test]
fn too_much_data_only_ends_the_process() {
    let mut child = extract("html");
    let mut stdin = child.stdin.take().unwrap();
    let part = vec![b'a'; 16 << 20];
    let written = (0..80).take_while(|_| stdin.write_all(&part).is_ok());
    assert!(written.count() < 64);
    drop(stdin);
    assert_ne!(child.wait().unwrap().code(), Some(0));
}

struct Server(Child);

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Answers one request like an engine, and returns its body.
fn engine(listener: &TcpListener) -> Value {
    let (mut stream, _) = listener.accept().unwrap();
    let mut data = Vec::new();
    let mut part = [0; 4096];
    loop {
        let count = stream.read(&mut part).unwrap();
        data.extend_from_slice(&part[..count]);
        let Some(end) = data.windows(4).position(|bytes| bytes == b"\r\n\r\n") else {
            continue;
        };
        let head = String::from_utf8_lossy(&data[..end]).to_ascii_lowercase();
        let length = head
            .lines()
            .find_map(|line| line.strip_prefix("content-length: "));
        let length: usize = length.map_or(0, |length| length.parse().unwrap());
        if data.len() < end + 4 + length {
            continue;
        }
        let answer = json!({
            "id": "1", "object": "chat.completion", "created": 1, "model": "m",
            "choices": [{"index": 0, "finish_reason": "stop",
                "message": {"role": "assistant", "content": "ok"}}],
            "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2},
        })
        .to_string();
        let head = "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\nconnection: close";
        write!(
            stream,
            "{head}\r\ncontent-length: {}\r\n\r\n{answer}",
            answer.len()
        )
        .unwrap();
        if length > 0 {
            return serde_json::from_slice(&data[end + 4..]).unwrap();
        }
        // The health check.
        return Value::Null;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_server_starts_it() {
    let dir = tempfile::tempdir().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let free = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = free.local_addr().unwrap();
    drop(free);
    let secret = STANDARD.encode([7; 32]);
    // The key is "test".
    let config = format!(
        "server: {{listen: \"{address}\"}}
database: {{path: \"{}\"}}
security: {{secret: {secret}}}
models: [{{name: m}}]
backends: [{{id: a, model: m, base_url: \"http://{}\", slots: 1}}]
api_keys:
  - id: test
    key_sha256: 9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08
",
        dir.path().join("db.sqlite").display(),
        listener.local_addr().unwrap()
    );
    let path = dir.path().join("config.yaml");
    fs::write(&path, config).unwrap();
    let server = Command::new(PROGRAM)
        .args(["--config", path.to_str().unwrap(), "serve"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let _server = Server(server);
    let http = reqwest::Client::new();
    let start = Instant::now();
    while http
        .get(format!("http://{address}/healthz"))
        .send()
        .await
        .is_err()
    {
        assert!(
            start.elapsed() < Duration::from_secs(20),
            "it does not start"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let asked = tokio::task::spawn_blocking(move || {
        loop {
            let body = engine(&listener);
            if !body.is_null() {
                return body;
            }
        }
    });
    let data = STANDARD.encode(files::pdf(&["Revenue was 42"]));
    let part = json!({"type": "input_file", "filename": "a.pdf", "file_data": data});
    let body = json!({"model": "m", "input": [{"role": "user", "content": [part]}]});
    let request = http.post(format!("http://{address}/v1/responses"));
    let response = request.bearer_auth("test").json(&body).send().await;
    let response = response.unwrap();
    let status = response.status();
    let answer = response.text().await.unwrap();
    assert_eq!(status, 200, "{answer}");
    let asked = asked.await.unwrap();
    let content = &asked["messages"][0]["content"];
    assert_eq!(
        *content,
        "\n\n[File: a.pdf]\nRevenue was 42\n[End of file]\n\n"
    );
}
