//! Talks to the sandboxes in which the code of models runs. See `sandbox/manager.py`.
//!
//! Nothing that a sandbox answers can be trusted, as the code in it can answer for it.

use std::time::Duration;

use futures::StreamExt;
use reqwest::{Method, RequestBuilder, StatusCode};
use serde::Deserialize;
use serde_json::{Value, json};
use url::Url;

use crate::config::CodeInterpreter;

/// More is not taken: a file, or what a call printed and drew.
const MAX_ANSWER: usize = 65 << 20;
/// Sandboxes start in about a second, but several at once can take longer.
const START: Duration = Duration::from_secs(45);
const FILE: Duration = Duration::from_secs(45);
/// What the manager takes at most to interrupt code, and as long as the code to wait for its turn.
const GRACE_SECS: u64 = 30;
const MAX_FILES: usize = 1000;
const MAX_PATH: usize = 1024;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Error {
    /// The sandbox does not exist any more, and nothing was done.
    #[error("the container has expired")]
    Gone,
    /// It ended while it worked.
    #[error("{0}")]
    Ended(String),
    #[error("there is no such file")]
    NoFile,
    /// It can be tried again later.
    #[error("{0}")]
    Full(String),
    /// What the caller has asked for is not possible.
    #[error("{0}")]
    Refused(String),
    /// For the log. The client only gets to know that it failed.
    #[error("the sandbox did not answer")]
    Failed,
}

type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Entry {
    /// Relative to `/mnt/data`.
    pub path: String,
    pub bytes: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Completed,
    /// The code has an error.
    Failed,
    /// It took too long and was interrupted.
    Timeout,
    /// The code has ended its Python.
    Ended,
}

/// What came out of a call.
#[derive(Debug, Clone, Deserialize)]
pub struct Ran {
    pub status: Status,
    pub logs: String,
    /// PNG in base64, as the sandbox says.
    pub images: Vec<String>,
    /// Those that are new or have changed.
    pub files: Vec<Entry>,
    /// Whether the variables are gone.
    pub lost_state: bool,
}

#[derive(Debug, Clone)]
pub struct Sandbox {
    http: reqwest::Client,
    url: Url,
    token: String,
}

impl Sandbox {
    /// Nothing if there is none in the settings.
    pub fn new(config: &CodeInterpreter) -> Option<Self> {
        let address = config.url.as_deref()?;
        let mut builder = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .connect_timeout(Duration::from_secs(5));
        let socket = address.strip_prefix("unix:");
        if let Some(path) = socket {
            builder = builder.unix_socket(path);
        }
        let url = socket.map_or(address, |_| "http://sandbox");
        let client = builder
            .build()
            .inspect_err(|error| tracing::error!("no client for the sandbox: {error}"));
        Some(Self {
            http: client.ok()?,
            url: Url::parse(url).ok()?,
            token: config
                .token
                .as_ref()
                .map_or_else(String::new, |token| token.expose().to_owned()),
        })
    }

    fn request(&self, method: Method, container: &str, more: &[&str]) -> RequestBuilder {
        let mut url = self.url.clone();
        if let Ok(mut path) = url.path_segments_mut() {
            path.pop_if_empty().push("containers");
            if !container.is_empty() {
                path.push(container).extend(more);
            }
        }
        self.http.request(method, url).bearer_auth(&self.token)
    }

    /// The body of a good answer.
    async fn send(&self, request: RequestBuilder, timeout: Duration) -> Result<Vec<u8>> {
        let failed = |error: reqwest::Error| {
            // Without the URL, which can have the name of a file.
            let error = anyhow::Error::from(error.without_url());
            tracing::warn!("the sandbox failed: {error:#}");
            Error::Failed
        };
        let response = request.timeout(timeout).send().await.map_err(failed)?;
        let status = response.status();
        let mut body = response.bytes_stream();
        let mut answer = Vec::new();
        while let Some(chunk) = body.next().await {
            let chunk = chunk.map_err(failed)?;
            if answer.len() + chunk.len() > MAX_ANSWER {
                return Err(Error::Refused("the answer is too large".to_owned()));
            }
            answer.extend_from_slice(&chunk);
        }
        if status.is_success() {
            return Ok(answer);
        }
        let error: Value = serde_json::from_slice(&answer).unwrap_or_default();
        let error = error["error"].as_str().unwrap_or_default().to_owned();
        Err(match status {
            StatusCode::GONE => Error::Gone,
            StatusCode::NOT_FOUND => Error::NoFile,
            StatusCode::INTERNAL_SERVER_ERROR => Error::Ended(error),
            StatusCode::SERVICE_UNAVAILABLE => Error::Full(error),
            StatusCode::BAD_REQUEST | StatusCode::PAYLOAD_TOO_LARGE => Error::Refused(error),
            StatusCode::UNAUTHORIZED => {
                tracing::error!("the sandbox does not accept `code_interpreter.token`");
                Error::Failed
            }
            _ => {
                tracing::warn!("the sandbox answered {status}: {error}");
                Error::Failed
            }
        })
    }

    pub async fn create(&self, container: &str, memory_mb: u32, idle_minutes: u32) -> Result<()> {
        let body = json!({
            "id": container, "memory_mb": memory_mb, "idle_secs": u64::from(idle_minutes) * 60,
        });
        let request = self.request(Method::POST, "", &[]).json(&body);
        self.send(request, START).await.map(drop)
    }

    pub async fn delete(&self, container: &str) -> Result<()> {
        let request = self.request(Method::DELETE, container, &[]);
        self.send(request, FILE).await.map(drop)
    }

    pub async fn run(&self, container: &str, code: &str, timeout_secs: u64) -> Result<Ran> {
        let body = json!({"code": code, "timeout_secs": timeout_secs});
        let request = self.request(Method::POST, container, &["run"]).json(&body);
        let timeout =
            Duration::from_secs(timeout_secs.saturating_mul(2).saturating_add(GRACE_SECS));
        let answer = self.send(request, timeout).await?;
        let mut ran: Ran = serde_json::from_slice(&answer).map_err(|error| {
            tracing::warn!("the sandbox gave no valid answer: {error}");
            Error::Failed
        })?;
        ran.files = checked(ran.files);
        Ok(ran)
    }

    pub async fn files(&self, container: &str) -> Result<Vec<Entry>> {
        #[derive(Deserialize)]
        struct Files {
            files: Vec<Entry>,
        }
        let request = self.request(Method::GET, container, &["files"]);
        let answer = self.send(request, FILE).await?;
        let files: Files = serde_json::from_slice(&answer).map_err(|_| Error::Failed)?;
        Ok(checked(files.files))
    }

    /// `path` is relative to `/mnt/data`.
    fn file(&self, method: Method, container: &str, path: &str) -> RequestBuilder {
        let segments: Vec<_> = std::iter::once("files").chain(path.split('/')).collect();
        self.request(method, container, &segments)
    }

    pub async fn get(&self, container: &str, path: &str) -> Result<Vec<u8>> {
        let request = self.file(Method::GET, container, path);
        self.send(request, FILE).await
    }

    pub async fn put(&self, container: &str, path: &str, data: Vec<u8>) -> Result<()> {
        let request = self.file(Method::PUT, container, path).body(data);
        self.send(request, FILE).await.map(drop)
    }

    pub async fn remove(&self, container: &str, path: &str) -> Result<()> {
        let request = self.file(Method::DELETE, container, path);
        self.send(request, FILE).await.map(drop)
    }
}

/// Without files whose names could confuse a model, a terminal or a URL.
fn checked(files: Vec<Entry>) -> Vec<Entry> {
    let mut files = files;
    files.retain(|file| {
        let is_good = |part: &str| !matches!(part, "" | "." | "..");
        file.bytes >= 0
            && file.path.len() <= MAX_PATH
            && !file.path.chars().any(char::is_control)
            && file.path.split('/').all(is_good)
    });
    files.truncate(MAX_FILES);
    files
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        config::Secret,
        testing::{SANDBOX_TOKEN, SandboxMock},
    };

    #[test]
    fn addresses_have_encoded_paths() {
        let mut config = CodeInterpreter::default();
        assert!(Sandbox::new(&config).is_none());
        for (address, base) in [
            ("unix:/run/sandbox.sock", "http://sandbox"),
            ("http://10.0.0.5:80/x/", "http://10.0.0.5/x"),
        ] {
            config.url = Some(address.to_owned());
            let sandbox = Sandbox::new(&config).unwrap();
            let url = |request: RequestBuilder| request.build().unwrap().url().to_string();
            let request = sandbox.file(Method::GET, "cntr_1", "a/č ?#.csv");
            let path = "containers/cntr_1/files/a/%C4%8D%20%3F%23.csv";
            assert_eq!(url(request), format!("{base}/{path}"));
            let request = sandbox.request(Method::POST, "", &[]);
            assert_eq!(url(request), format!("{base}/containers"));
        }
    }

    #[test]
    fn strange_files_are_left_out() {
        let entry = |path: &str, bytes| Entry {
            path: path.to_owned(),
            bytes,
        };
        let files = [
            "a.csv",
            "../a",
            "a//b",
            "a/../../b",
            "/etc",
            "x\u{1b}[31m",
            "",
        ];
        let mut files: Vec<_> = files.iter().map(|path| entry(path, 1)).collect();
        files.push(entry("negative", -1));
        files.push(entry("dir/č.csv", 0));
        assert_eq!(checked(files), [entry("a.csv", 1), entry("dir/č.csv", 0)]);
    }

    #[tokio::test]
    async fn speaks_through_a_socket_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sandbox.sock");
        let _mock = SandboxMock::at(&path);
        let mut config = CodeInterpreter {
            url: Some(format!("unix:{}", path.display())),
            token: Some(Secret::new(SANDBOX_TOKEN)),
            ..CodeInterpreter::default()
        };
        let sandbox = Sandbox::new(&config).unwrap();
        sandbox.create("cntr_1", 512, 20).await.unwrap();
        let data = b"1,2".to_vec();
        sandbox.put("cntr_1", "a b/č.csv", data).await.unwrap();
        let ran = sandbox.run("cntr_1", "read a b/č.csv", 5).await.unwrap();
        assert_eq!((ran.status, &ran.logs[..]), (Status::Completed, "1,2"));
        let files = sandbox.files("cntr_1").await.unwrap();
        assert_eq!((&files[0].path[..], files[0].bytes), ("a b/č.csv", 3));
        sandbox.remove("cntr_1", "a b/č.csv").await.unwrap();
        let read = sandbox.get("cntr_1", "a b/č.csv").await;
        assert_eq!(read, Err(Error::NoFile));
        sandbox.delete("cntr_1").await.unwrap();
        assert_eq!(sandbox.files("cntr_1").await, Err(Error::Gone));

        config.token = None;
        let sandbox = Sandbox::new(&config).unwrap();
        let created = sandbox.create("cntr_2", 512, 20).await;
        assert_eq!(created, Err(Error::Failed));
    }
}
