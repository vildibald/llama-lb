//! Calls the tools of other MCP servers. llama-lb's own MCP server is in [`super::mcp`].

use std::{
    collections::HashMap,
    fmt,
    sync::atomic::{AtomicUsize, Ordering},
    time::Duration,
};

use axum::http::{HeaderName, HeaderValue};
use rmcp::{
    RoleClient, ServiceExt,
    model::{
        CallToolRequestParams, CallToolResult, ClientCapabilities, ClientConfig, ContentBlock,
        Implementation, ResourceContents, Tool,
    },
    service::{ClientInitializeError, RunningService, ServiceError},
    transport::{
        DynamicTransportError, StreamableHttpClientTransport,
        streamable_http_client::{
            AuthRequiredError, InsufficientScopeError, StreamableHttpClientTransportConfig,
        },
    },
};
use serde_json::{Map, Value, json};
use tokio::{
    sync::{Mutex, MutexGuard},
    time::timeout,
};

use super::responses_chat::object;
use crate::{
    config::{McpServer, Secret},
    state::Caller,
};

/// Longer answers of a server are refused.
const MAX_ANSWER: usize = 16 << 20;
/// How much of a result the model gets.
const MAX_RESULT: usize = 64 << 10;

/// What a client sends to use a server with an account of its own.
#[derive(Clone, Default)]
pub struct Credentials {
    pub token: Option<Secret>,
    pub headers: HashMap<HeaderName, HeaderValue>,
}

/// Headers that belong to the connection. With another host, a request could end at another server
/// behind the same proxy.
const OWN_HEADERS: [&str; 10] = [
    "accept",
    "connection",
    "content-length",
    "content-type",
    "host",
    "last-event-id",
    "mcp-protocol-version",
    "mcp-session-id",
    "transfer-encoding",
    "upgrade",
];

impl Credentials {
    /// Reads those of an `mcp` tool, if it has some.
    fn read(tool: &Value) -> Result<Option<Self>, String> {
        let token = match &tool["authorization"] {
            Value::Null => None,
            Value::String(token) => Some(Secret::new(token.as_str())),
            _ => return Err("`authorization` must be a string".to_owned()),
        };
        let mut headers = HashMap::new();
        match &tool["headers"] {
            Value::Null => {}
            Value::Object(fields) => {
                for (name, value) in fields {
                    let header = HeaderName::try_from(name.as_str()).ok();
                    let header = header.filter(|name| !OWN_HEADERS.contains(&name.as_str()));
                    let value = value.as_str().and_then(|v| HeaderValue::try_from(v).ok());
                    let (Some(header), Some(mut value)) = (header, value) else {
                        return Err(format!("the header {name:?} cannot be sent"));
                    };
                    value.set_sensitive(true);
                    headers.insert(header, value);
                }
            }
            _ => return Err("`headers` must be an object".to_owned()),
        }
        Ok((token.is_some() || !headers.is_empty()).then_some(Self { token, headers }))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// The tool ran and reports a failure.
    Tool(String),
    /// The server refused the request.
    Refused {
        code: i32,
        message: String,
    },
    Unauthorized,
    /// After this many seconds.
    TimedOut(u64),
    /// The reason has internal addresses, so it is only for admins.
    Unreachable(String),
}

/// What clients and models may know.
impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Tool(message) | Self::Refused { message, .. } => f.write_str(message),
            Self::Unauthorized => f.write_str("the MCP server refused the credentials"),
            Self::TimedOut(secs) => write!(f, "the MCP server did not answer within {secs} s"),
            Self::Unreachable(_) => f.write_str("the MCP server could not be reached"),
        }
    }
}

impl Error {
    /// Neither the config nor the client allows the tool.
    pub fn not_allowed() -> Self {
        Self::Refused {
            code: -32602,
            message: "the tool may not be called".to_owned(),
        }
    }

    /// What admins may know.
    pub fn detail(&self) -> String {
        match self {
            Self::Unreachable(reason) => reason.clone(),
            other => other.to_string(),
        }
    }

    fn unreachable(error: impl std::error::Error + Send + Sync + 'static) -> Self {
        Self::Unreachable(format!("{:#}", anyhow::Error::from(error)))
    }

    fn of_transport(error: &DynamicTransportError) -> Self {
        let mut source: Option<&(dyn std::error::Error + 'static)> = Some(error.error.as_ref());
        let mut reasons = Vec::new();
        while let Some(current) = source {
            if current.is::<AuthRequiredError>() || current.is::<InsufficientScopeError>() {
                return Self::Unauthorized;
            }
            reasons.push(current.to_string());
            source = current.source();
        }
        // Most texts have those of their sources at the end already.
        reasons.dedup_by(|next, kept| kept.contains(next.as_str()));
        let reason = reasons.join(": ");
        if reason.contains("HTTP 401") || reason.contains("HTTP 403") {
            return Self::Unauthorized;
        }
        Self::Unreachable(reason)
    }
}

impl From<ClientInitializeError> for Error {
    fn from(error: ClientInitializeError) -> Self {
        match error {
            ClientInitializeError::TransportError { error, .. } => Self::of_transport(&error),
            ClientInitializeError::LegacyFallbackFailed { fallback, .. } => Self::from(*fallback),
            ClientInitializeError::JsonRpcError(error) => Self::Refused {
                code: error.code.0,
                message: error.message.into_owned(),
            },
            error => Self::unreachable(error),
        }
    }
}

impl From<ServiceError> for Error {
    fn from(error: ServiceError) -> Self {
        match error {
            ServiceError::McpError(error) => Self::Refused {
                code: error.code.0,
                message: error.message.into_owned(),
            },
            ServiceError::TransportSend(error) => Self::of_transport(&error),
            error => Self::unreachable(error),
        }
    }
}

/// The servers that a request may use.
pub struct Servers {
    list: Vec<Server>,
    /// How many tools were called, whatever came out of that.
    called: AtomicUsize,
}

struct Server {
    label: String,
    config: McpServer,
    credentials: Option<Credentials>,
    /// Opened when it is needed for the first time.
    connection: Mutex<Option<Connection>>,
}

impl Servers {
    /// Finds the configured servers of all `mcp` tools of a request.
    ///
    /// # Errors
    ///
    /// Tells why the tools cannot be used, but not whether a server exists that the key may not use.
    pub fn find(caller: &Caller, request: &Map<String, Value>) -> Result<Self, String> {
        let configured = &caller.snapshot.config().mcp_servers;
        let tools = request.get("tools").and_then(Value::as_array);
        let mut list = Vec::new();
        for tool in tools.into_iter().flatten().filter(|t| t["type"] == "mcp") {
            let label = tool["server_label"].as_str().unwrap_or_default();
            let url = tool["server_url"].as_str();
            let mut usable = configured
                .iter()
                .filter(|server| server.enabled && caller.key.may_use_mcp(&server.id));
            let server =
                usable.find(|server| url.map_or(server.id == label, |url| server.url == url));
            let Some(server) = server else {
                return Err(format!(
                    "the MCP server {:?} is not set up here, or the API key may not use it",
                    url.unwrap_or(label)
                ));
            };
            list.push(Server {
                label: label.to_owned(),
                config: server.clone(),
                credentials: Credentials::read(tool)?,
                connection: Mutex::default(),
            });
        }
        Ok(Self {
            list,
            called: AtomicUsize::new(0),
        })
    }

    pub fn called(&self) -> usize {
        self.called.load(Ordering::Relaxed)
    }

    /// The tools of a server that its config allows, as they are in an `mcp_list_tools`.
    pub async fn tools(&self, label: &str) -> Result<Vec<Value>, Error> {
        let server = self.named(label)?;
        let connection = server.connected().await?;
        let tools = match connection.as_ref() {
            Some(connection) => connection.tools().await?,
            None => Vec::new(),
        };
        drop(connection);
        let tools = tools.into_iter().filter(|t| server.config.allows(&t.name));
        Ok(tools
            .map(|tool| {
                json!({
                    "name": tool.name, "description": tool.description,
                    "input_schema": *tool.input_schema, "annotations": tool.annotations,
                })
            })
            .collect())
    }

    /// Calls a tool if the config allows it. A call is never repeated, because it may have changed
    /// something even if there was no answer.
    pub async fn call(&self, label: &str, tool: &str, arguments: &str) -> Result<String, Error> {
        let server = self.named(label)?;
        if !server.config.allows(tool) {
            return Err(Error::not_allowed());
        }
        let Some(arguments) = object(arguments) else {
            return Err(Error::Refused {
                code: -32602,
                message: "the arguments are not a JSON object".to_owned(),
            });
        };
        let mut connection = server.connected().await?;
        self.called.fetch_add(1, Ordering::Relaxed);
        let result = match connection.as_ref() {
            Some(connection) => connection.call(tool, arguments).await,
            None => Err(Error::Unreachable("there is no connection".to_owned())),
        };
        if let Err(Error::Unreachable(reason)) = &result {
            tracing::warn!(
                server = server.config.id,
                "a call of an MCP server failed: {reason}"
            );
            *connection = None;
        }
        drop(connection);
        result
    }

    fn named(&self, label: &str) -> Result<&Server, Error> {
        let mut servers = self.list.iter();
        servers
            .find(|server| server.label == label)
            .ok_or_else(Error::not_allowed)
    }
}

impl Server {
    /// The connection, which is there unless this fails.
    async fn connected(&self) -> Result<MutexGuard<'_, Option<Connection>>, Error> {
        let mut connection = self.connection.lock().await;
        if connection.as_ref().is_none_or(Connection::is_closed) {
            let opened = Connection::open(&self.config, self.credentials.as_ref()).await;
            if let Err(error) = &opened {
                let reason = error.detail();
                tracing::warn!(
                    server = self.config.id,
                    "could not connect to an MCP server: {reason}"
                );
            }
            *connection = Some(opened?);
        }
        Ok(connection)
    }
}

/// Ends when it is dropped.
pub struct Connection {
    service: RunningService<RoleClient, ClientConfig>,
    secs: u64,
}

impl Connection {
    /// The credentials replace the token of the config, so that nobody uses the account of the
    /// admin together with headers of their own.
    pub async fn open(
        server: &McpServer,
        credentials: Option<&Credentials>,
    ) -> Result<Self, Error> {
        let token = credentials.map_or(server.api_key.as_ref(), |own| own.token.as_ref());
        let mut config = StreamableHttpClientTransportConfig::with_uri(server.url.as_str())
            .max_sse_event_size(MAX_ANSWER)
            .max_json_response_size(MAX_ANSWER);
        if let Some(token) = token {
            config = config.auth_header(token.expose());
        }
        if let Some(own) = credentials {
            config = config.custom_headers(own.headers.clone());
        }
        // It follows redirects within the same origin only.
        let transport = StreamableHttpClientTransport::from_config(config);
        let us = ClientConfig::new(
            ClientCapabilities::default(),
            Implementation::new(env!("CARGO_PKG_NAME"), env!("CARGO_PKG_VERSION")),
        );
        let service = within(server.timeout_secs, Box::pin(us.serve(transport))).await?;
        Ok(Self {
            service,
            secs: server.timeout_secs,
        })
    }

    fn is_closed(&self) -> bool {
        self.service.is_closed() || self.service.is_transport_closed()
    }

    pub async fn tools(&self) -> Result<Vec<Tool>, Error> {
        within(self.secs, self.service.list_all_tools()).await
    }

    /// Returns the result as text.
    pub async fn call(&self, tool: &str, arguments: Map<String, Value>) -> Result<String, Error> {
        let params = CallToolRequestParams::new(tool.to_owned()).with_arguments(arguments);
        let result = within(self.secs, self.service.call_tool(params)).await?;
        let is_error = result.is_error == Some(true);
        let text = text(result);
        if is_error {
            Err(Error::Tool(text))
        } else {
            Ok(text)
        }
    }
}

async fn within<T, E: Into<Error>>(
    secs: u64,
    work: impl Future<Output = Result<T, E>>,
) -> Result<T, Error> {
    let result = timeout(Duration::from_secs(secs), work).await;
    result.map_or(Err(Error::TimedOut(secs)), |result| {
        result.map_err(Into::into)
    })
}

/// Only text goes to the model; the rest is mentioned.
fn text(result: CallToolResult) -> String {
    let mentioned = |what: &str| format!("[{what}, which cannot be shown]");
    let mut parts: Vec<String> = Vec::new();
    for block in result.content {
        parts.push(match block {
            ContentBlock::Text(text) => text.text,
            ContentBlock::Image(image) => mentioned(&image.mime_type),
            ContentBlock::Audio(audio) => mentioned(&audio.mime_type),
            ContentBlock::Resource(resource) => match resource.resource {
                ResourceContents::TextResourceContents { text, .. } => text,
                ResourceContents::BlobResourceContents { uri, .. } => mentioned(&uri),
                _ => mentioned("a resource"),
            },
            ContentBlock::ResourceLink(link) => format!("[{}]", link.uri),
            _ => mentioned("content of an unknown kind"),
        });
    }
    if parts.is_empty() {
        parts.extend(result.structured_content.map(|value| value.to_string()));
    }
    let mut text = parts.join("\n");
    if text.len() > MAX_RESULT {
        text.truncate(text.floor_char_boundary(MAX_RESULT));
        text.push_str("\n[The rest was cut off.]");
    }
    text
}

#[cfg(test)]
mod tests {
    use axum::http::StatusCode;
    use serde_json::json;

    use super::*;
    use crate::testing::{McpStandIn, Mock};

    fn arguments(value: Value) -> Map<String, Value> {
        serde_json::from_value(value).unwrap()
    }

    #[tokio::test]
    async fn lists_and_calls_tools_with_the_token_of_the_config() {
        let mcp = McpStandIn::start().await;
        let connection = Connection::open(&mcp.server(), None).await.unwrap();
        let tools = connection.tools().await.unwrap();
        let page = tools.iter().find(|tool| tool.name == "read_page").unwrap();
        assert_eq!(
            page.annotations.as_ref().unwrap().read_only_hint,
            Some(true)
        );
        let call = async |tool, given| connection.call(tool, arguments(given)).await;

        let page = call("read_page", json!({"title": "Rust"})).await.unwrap();
        assert_eq!(page, "The page Rust.");
        assert_eq!(
            mcp.calls(),
            [("read_page".to_owned(), json!({"title": "Rust"}))]
        );
        for headers in mcp.headers() {
            assert_eq!(headers["authorization"], "Bearer wiki-token-0123456789");
        }

        let long = call("read_all", json!({})).await.unwrap();
        assert!(long.len() < MAX_RESULT + 100 && long.ends_with("cut off.]"));
        assert_eq!(
            call("draw", json!({})).await.unwrap(),
            "[image/png, which cannot be shown]\nA cat."
        );
        let broken = call("delete_page", json!({})).await.unwrap_err();
        assert_eq!(broken, Error::Tool("The page is protected.".to_owned()));
        let unknown = call("nope", json!({})).await.unwrap_err();
        assert!(matches!(unknown, Error::Refused { .. }), "{unknown:?}");
        drop(connection);
    }

    #[tokio::test]
    async fn credentials_of_the_client_replace_the_token() {
        let mcp = McpStandIn::start().await;
        let own = Credentials {
            token: Some(Secret::new("own-token")),
            headers: HashMap::new(),
        };
        let key = HeaderName::from_static("x-api-key");
        let header = Credentials {
            token: None,
            headers: HashMap::from([(key, HeaderValue::from_static("own-key"))]),
        };
        Connection::open(&mcp.server(), Some(&own)).await.unwrap();
        assert_ne!(mcp.headers().len(), 0);
        for headers in mcp.headers() {
            assert_eq!(headers["authorization"], "Bearer own-token");
        }
        let before = mcp.headers().len();
        Connection::open(&mcp.server(), Some(&header))
            .await
            .unwrap();
        for headers in &mcp.headers()[before..] {
            assert!(!headers.contains_key("authorization"));
            assert_eq!(headers["x-api-key"], "own-key");
        }
    }

    #[tokio::test]
    async fn failures_do_not_tell_clients_the_address() {
        let mcp = McpStandIn::start().await;
        let mut server = mcp.server();
        mcp.status(StatusCode::UNAUTHORIZED);
        let refused = Connection::open(&server, None).await.err().unwrap();
        assert_eq!(refused, Error::Unauthorized);
        mcp.status(StatusCode::BAD_GATEWAY);
        let broken = Connection::open(&server, None).await.err().unwrap();
        assert!(broken.detail().contains("502"), "{}", broken.detail());

        server.url = "http://127.0.0.1:9/mcp".to_owned();
        let gone = Connection::open(&server, None).await.err().unwrap();
        assert_eq!(gone.to_string(), "the MCP server could not be reached");
        assert!(gone.detail().contains("127.0.0.1:9"), "{}", gone.detail());
    }

    #[tokio::test]
    async fn slow_tools_are_given_up() {
        let mcp = McpStandIn::start().await;
        let mut server = mcp.server();
        server.timeout_secs = 1;
        let connection = Connection::open(&server, None).await.unwrap();
        let slow = connection.call("wait", Map::new()).await.unwrap_err();
        assert_eq!(slow, Error::TimedOut(1));
        // The connection still works.
        assert!(connection.tools().await.is_ok());
        drop(connection);
    }

    #[tokio::test]
    async fn redirects_to_other_servers_are_not_followed() {
        let (mcp, other) = (McpStandIn::start().await, Mock::start().await);
        mcp.redirect(&other.url());
        assert!(Connection::open(&mcp.server(), None).await.is_err());
        assert!(other.requests().is_empty());
    }
}
