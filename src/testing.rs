//! A running llama-lb for tests.

mod basalt_e2e;
mod comfy;
mod comfyui_e2e;
mod e2e;
mod embedder;
pub mod files;
mod llamacpp_e2e;
mod load;
mod mcp;
mod mock;
mod oidc;
mod qengine_e2e;
mod radiance_e2e;
mod sandbox;
mod searxng;
mod strata_e2e;
mod text_e2e;
mod wan2gp;
mod wan2gp_e2e;

use std::{fs, net::SocketAddr, sync::Arc, time::Duration};

use axum::Router;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::{net::TcpListener, sync::oneshot, task::JoinHandle};

use crate::{
    config::{Config, testing::config},
    db::Db,
    live::Live,
    metrics::{Metrics, write_log},
    server::{self, without_delay},
    state::App,
};

pub use comfy::ComfyMock;
pub use embedder::Embedder;
pub use mcp::McpStandIn;
pub use mock::{Mock, PICTURE};
pub use oidc::OidcMock;
pub use sandbox::{PLOT, SANDBOX_TOKEN, SandboxMock};
pub use searxng::{SearXng, Searcher};
pub use wan2gp::Wan2gpMock;

/// The API key of the test config.
pub const KEY: &str = "test";

/// Serves until it is dropped.
struct Served {
    url: String,
    task: JoinHandle<()>,
}

impl Served {
    async fn start(app: Router) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self { url, task }
    }
}

impl Drop for Served {
    fn drop(&mut self) {
        self.task.abort();
    }
}

pub struct TestServer {
    pub app: Arc<App>,
    pub http: reqwest::Client,
    addr: SocketAddr,
    task: JoinHandle<()>,
    indexer: JoinHandle<()>,
    _stop: oneshot::Sender<()>,
    dir: TempDir,
}

impl TestServer {
    /// The bytes of the whole database.
    pub fn stored(&self) -> Vec<u8> {
        let files = fs::read_dir(self.dir.path()).unwrap();
        let files = files.map(|file| file.unwrap().path());
        let files = files.filter(|path| path.to_string_lossy().contains(".sqlite"));
        files.flat_map(|path| fs::read(path).unwrap()).collect()
    }

    pub async fn start(edit: impl FnOnce(&mut Config)) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.yaml");
        let mut file = config();
        edit(&mut file);
        assert_eq!(file.problems(), Vec::<String>::new());
        fs::write(&path, include_str!("../tests/fixtures/config.yaml")).unwrap();
        let db = Db::open(&dir.path().join("test.sqlite")).await.unwrap();
        let live = Arc::new(Live::load(&path, file, db.clone()).await.unwrap());
        let (metrics, records) = Metrics::new();
        // Never fires, so the writer runs as long as the test.
        let (stop, stopped) = oneshot::channel();
        tokio::spawn(write_log(db.clone(), records, stopped));
        let app = Arc::new(App::new(live, db, metrics).unwrap());
        let indexer = tokio::spawn(crate::proxy::run_indexer(Arc::clone(&app)));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let service =
            server::app(Arc::clone(&app)).into_make_service_with_connect_info::<SocketAddr>();
        let task =
            tokio::spawn(
                async move { axum::serve(without_delay(listener), service).await.unwrap() },
            );
        Self {
            app,
            http: reqwest::Client::new(),
            addr,
            task,
            indexer,
            _stop: stop,
            dir,
        }
    }

    pub fn url(&self, path: &str) -> String {
        format!("http://{}{path}", self.addr)
    }

    /// A request with the test key.
    pub async fn get(&self, path: &str) -> reqwest::Response {
        let request = self.http.get(self.url(path)).bearer_auth(KEY);
        request.send().await.unwrap()
    }

    pub async fn post(&self, path: &str, body: &Value) -> reqwest::Response {
        let request = self.http.post(self.url(path)).bearer_auth(KEY).json(body);
        request.send().await.unwrap()
    }

    /// Slots in use on all backends.
    pub fn in_flight(&self) -> u32 {
        let snapshot = self.app.live.snapshot();
        snapshot.backends().map(|(_, pool)| pool.in_flight()).sum()
    }
}

impl Drop for TestServer {
    fn drop(&mut self) {
        self.task.abort();
        self.indexer.abort();
    }
}

/// Waits for something that happens in another task.
pub async fn eventually(condition: impl Fn() -> bool) {
    for _ in 0..500 {
        if condition() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("did not happen within 5 seconds");
}

/// A URL where nothing listens.
pub async fn dead_url() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    format!("http://{}", listener.local_addr().unwrap())
}

/// The data URL of a PNG of a size, without any pixels.
pub fn screenshot(width: u32, height: u32) -> String {
    let mut png = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
    png.extend(width.to_be_bytes());
    png.extend(height.to_be_bytes());
    png.extend([8, 2, 0, 0, 0, 0, 0, 0, 0]);
    format!("data:image/png;base64,{}", STANDARD.encode(png))
}

pub fn chat(model: &str, stream: bool) -> Value {
    json!({"model": model, "stream": stream, "messages": [{"role": "user", "content": "hi"}]})
}
