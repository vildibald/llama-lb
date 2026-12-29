//! A stand-in for an MCP server.

use std::{
    future::pending,
    sync::{Arc, Mutex},
};

use axum::{
    Router,
    body::Body,
    extract::{Request, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::any,
};
use rmcp::{
    ServerHandler,
    handler::server::wrapper::Parameters,
    model::{CallToolResult, ContentBlock, ServerCapabilities, ServerConfig},
    schemars::{self, JsonSchema},
    tool, tool_handler, tool_router,
    transport::streamable_http_server::{
        StreamableHttpServerConfig, StreamableHttpService, session::never::NeverSessionManager,
    },
};
use serde::Deserialize;
use serde_json::{Value, json};

use super::Served;
use crate::config::{McpServer, testing::config};

#[derive(Default)]
struct Wiki {
    calls: Mutex<Vec<(String, Value)>>,
    headers: Mutex<Vec<HeaderMap>>,
    status: Mutex<Option<StatusCode>>,
    redirect: Mutex<Option<String>>,
}

pub struct McpStandIn {
    served: Served,
    wiki: Arc<Wiki>,
}

impl McpStandIn {
    pub async fn start() -> Self {
        let wiki = Arc::new(Wiki::default());
        let app = Router::new()
            .route("/mcp", any(serve))
            .with_state(Arc::clone(&wiki));
        Self {
            served: Served::start(app).await,
            wiki,
        }
    }

    /// As it is in the config, with a token.
    pub fn server(&self) -> McpServer {
        McpServer {
            url: format!("{}/mcp", self.served.url),
            ..config().mcp_servers[0].clone()
        }
    }

    /// Name and arguments of all calls.
    pub fn calls(&self) -> Vec<(String, Value)> {
        self.wiki.calls.lock().unwrap().clone()
    }

    /// Of all requests.
    pub fn headers(&self) -> Vec<HeaderMap> {
        self.wiki.headers.lock().unwrap().clone()
    }

    /// Answers everything with it from now on.
    pub fn status(&self, status: StatusCode) {
        *self.wiki.status.lock().unwrap() = Some(status);
    }

    pub fn redirect(&self, url: &str) {
        *self.wiki.redirect.lock().unwrap() = Some(url.to_owned());
    }
}

async fn serve(State(wiki): State<Arc<Wiki>>, request: Request) -> Response {
    wiki.headers.lock().unwrap().push(request.headers().clone());
    let status = *wiki.status.lock().unwrap();
    if let Some(status) = status {
        return status.into_response();
    }
    let redirect = wiki.redirect.lock().unwrap().clone();
    if let Some(url) = redirect {
        return (StatusCode::TEMPORARY_REDIRECT, [(header::LOCATION, url)]).into_response();
    }
    let service = StreamableHttpService::new(
        move || Ok(Tools(Arc::clone(&wiki))),
        Arc::new(NeverSessionManager::default()),
        StreamableHttpServerConfig::default().with_legacy_session_mode(false),
    );
    service.handle(request).await.map(Body::new).into_response()
}

#[derive(Clone)]
struct Tools(Arc<Wiki>);

#[derive(Debug, Deserialize, JsonSchema)]
struct Page {
    /// Of the page.
    title: String,
}

#[tool_router]
impl Tools {
    fn called(&self, tool: &str, arguments: Value) {
        self.0
            .calls
            .lock()
            .unwrap()
            .push((tool.to_owned(), arguments));
    }

    /// Returns the text of a page.
    #[tool(annotations(read_only_hint = true))]
    async fn read_page(&self, Parameters(page): Parameters<Page>) -> String {
        self.called("read_page", json!({"title": page.title}));
        format!("The page {}.", page.title)
    }

    /// Returns the text of all pages.
    #[tool(annotations(read_only_hint = true))]
    async fn read_all(&self) -> String {
        "ž".repeat(100_000)
    }

    /// Writes a page.
    #[tool]
    async fn write_page(&self, Parameters(page): Parameters<Page>) -> String {
        self.called("write_page", json!({"title": page.title}));
        "Saved.".to_owned()
    }

    /// Deletes a page.
    #[tool]
    async fn delete_page(&self) -> CallToolResult {
        self.called("delete_page", json!({}));
        CallToolResult::error(vec![ContentBlock::text("The page is protected.")])
    }

    /// Draws a picture.
    #[tool]
    async fn draw(&self) -> CallToolResult {
        let picture = ContentBlock::image("AAAA", "image/png");
        CallToolResult::success(vec![picture, ContentBlock::text("A cat.")])
    }

    /// Never answers.
    #[tool]
    async fn wait(&self) -> String {
        self.called("wait", json!({}));
        pending().await
    }
}

#[allow(
    clippy::unused_async_trait_impl,
    reason = "the macro writes such functions"
)]
#[tool_handler]
impl ServerHandler for Tools {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
    }
}
