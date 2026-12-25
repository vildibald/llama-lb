use std::{
    net::{Ipv4Addr, SocketAddr},
    path::PathBuf,
    time::Duration,
};

use ipnet::IpNet;
use serde::{Deserialize, Serialize};

use super::Secret;

/// The whole configuration, in the shape of the YAML file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default)]
    pub server: Server,
    #[serde(default)]
    pub database: Database,
    pub security: Security,
    #[serde(default)]
    pub health: Health,
    #[serde(default)]
    pub routing: Routing,
    #[serde(default)]
    pub retention: Retention,
    #[serde(default)]
    pub models: Vec<Model>,
    #[serde(default)]
    pub backends: Vec<Backend>,
    #[serde(default)]
    pub openrouter: OpenRouter,
    #[serde(default)]
    pub comfyui: ComfyUi,
    #[serde(default)]
    pub api_keys: Vec<ApiKey>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Server {
    pub listen: SocketAddr,
    /// Path the reverse proxy serves llama-lb under, when it is not the root.
    pub public_base_path: String,
    /// The address clients use, for links. Without it, they lead where the request came to.
    pub public_url: Option<String>,
    /// Peers whose `X-Forwarded-For` is believed.
    pub trusted_proxies: Vec<IpNet>,
    /// Longest time an upstream may stay silent, before and between response bytes.
    pub request_timeout_secs: u64,
    pub max_body_mb: usize,
    pub log_format: LogFormat,
}

impl Default for Server {
    fn default() -> Self {
        Self {
            listen: SocketAddr::from((Ipv4Addr::UNSPECIFIED, 8080)),
            public_base_path: "/".to_owned(),
            public_url: None,
            trusted_proxies: Vec::new(),
            request_timeout_secs: 600,
            max_body_mb: 32,
            log_format: LogFormat::Json,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LogFormat {
    Json,
    Pretty,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Database {
    pub path: PathBuf,
}

impl Default for Database {
    fn default() -> Self {
        Self {
            path: "/data/llama-lb.sqlite".into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Security {
    /// At least 32 random bytes, base64. Signs JWTs and encrypts keys at rest.
    pub secret: Secret,
    #[serde(default = "default_jwt_ttl_hours")]
    pub jwt_ttl_hours: u32,
}

const fn default_jwt_ttl_hours() -> u32 {
    12
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Health {
    pub interval_secs: u64,
    pub dead_interval_secs: u64,
    pub timeout_secs: u64,
    pub mark_dead_on_connect_error: bool,
}

impl Default for Health {
    fn default() -> Self {
        Self {
            interval_secs: 60,
            dead_interval_secs: 10,
            timeout_secs: 5,
            mark_dead_on_connect_error: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Routing {
    /// How many backends a request is tried on when connecting fails.
    pub max_attempts: u32,
    /// How long to wait for a free slot before falling back to OpenRouter.
    pub queue_wait_ms: u64,
    /// Whether the requests of a session go to the same backend while it is up.
    pub session_affinity: bool,
    /// How long a session waits for a free slot on its own backend before it uses another one.
    pub affinity_wait_ms: u64,
    pub model_fallback: bool,
    pub openrouter_fallback: bool,
}

impl Default for Routing {
    fn default() -> Self {
        Self {
            max_attempts: 3,
            queue_wait_ms: 0,
            session_affinity: true,
            affinity_wait_ms: 30_000,
            model_fallback: true,
            openrouter_fallback: true,
        }
    }
}

impl Routing {
    pub const fn queue_wait(&self) -> Duration {
        Duration::from_millis(self.queue_wait_ms)
    }

    pub const fn affinity_wait(&self) -> Duration {
        Duration::from_millis(self.affinity_wait_ms)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Retention {
    pub request_log_days: u32,
    /// Terminal Responses, their conversations and items, and detached
    /// conversation items; active Responses never expire. The Serde name is
    /// part of the public configuration and admin UI schema.
    #[serde(rename = "responses_days")]
    pub responses: u32,
    /// Per-minute performance and slot usage.
    pub stats_days: u32,
}

impl Default for Retention {
    fn default() -> Self {
        Self {
            request_log_days: 14,
            responses: 30,
            stats_days: 90,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Model {
    /// The name clients send; also the model's id.
    pub name: String,
    #[serde(default)]
    pub aliases: Vec<String>,
    /// Models to fall back to, in order. Empty: any other model, most free slots first.
    #[serde(default)]
    pub fallback_order: Vec<String>,
    /// A disabled model is not offered to clients. Its names are free for other models.
    #[serde(default = "yes")]
    pub enabled: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Backend {
    pub id: String,
    pub model: String,
    pub base_url: String,
    /// Written into `model` when forwarding; the model's name when unset.
    #[serde(default)]
    pub upstream_model: Option<String>,
    #[serde(default = "all_apis")]
    pub api: Vec<Api>,
    pub slots: u32,
    #[serde(default)]
    pub api_key: Option<Secret>,
    #[serde(default = "default_health_path")]
    pub health_path: String,
    #[serde(default)]
    pub engine: Engine,
    #[serde(default = "yes")]
    pub enabled: bool,
}

/// A wire format.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Api {
    #[serde(rename = "openai")]
    OpenAi,
    Anthropic,
    Responses,
    /// Image generation: `/v1/images/*`.
    Images,
    /// Video generation: `/v1/videos`.
    Videos,
    /// `ComfyUI`'s own API, below `/comfyui/{model}`.
    ComfyUi,
}

impl Api {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::OpenAi => "openai",
            Self::Anthropic => "anthropic",
            Self::Responses => "responses",
            Self::Images => "images",
            Self::Videos => "videos",
            Self::ComfyUi => "comfyui",
        }
    }

    /// Whether this format carries media rather than text. Models are not interchangeable there.
    pub const fn is_media(self) -> bool {
        matches!(self, Self::Images | Self::Videos | Self::ComfyUi)
    }
}

impl Backend {
    pub fn serves_media(&self) -> bool {
        self.api.iter().any(|api| api.is_media())
    }
}

fn all_apis() -> Vec<Api> {
    vec![Api::OpenAi, Api::Anthropic]
}

fn default_health_path() -> String {
    "/health".to_owned()
}

const fn yes() -> bool {
    true
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Engine {
    Radiance,
    Basalt,
    Strata,
    ComfyUi,
    /// `WanGP` with the plugin in `integrations/wan2gp`.
    Wan2gp,
    #[default]
    Generic,
}

impl Engine {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Radiance => "radiance",
            Self::Basalt => "basalt",
            Self::Strata => "strata",
            Self::ComfyUi => "comfyui",
            Self::Wan2gp => "wan2gp",
            Self::Generic => "generic",
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ComfyUi {
    /// Beginnings of paths that clients may use besides the usual API, for custom nodes.
    pub allowed_paths: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct OpenRouter {
    pub base_url: String,
    pub accounts: Vec<OpenRouterAccount>,
    /// Used by API keys that name no account.
    pub default_account: Option<String>,
}

impl Default for OpenRouter {
    fn default() -> Self {
        Self {
            base_url: "https://openrouter.ai/api/v1".to_owned(),
            accounts: Vec::new(),
            default_account: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OpenRouterAccount {
    pub id: String,
    #[serde(default)]
    pub api_key: Option<Secret>,
    pub default_model: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApiKey {
    pub id: String,
    #[serde(default)]
    pub name: String,
    /// Hex SHA-256 of the key; the key itself is never stored.
    pub key_sha256: String,
    /// Names of the models the key may use; `*` allows all.
    #[serde(default = "any_model")]
    pub models: Vec<String>,
    #[serde(default)]
    pub openrouter_account: Option<String>,
    /// Overrides the account's default model.
    #[serde(default)]
    pub openrouter_model: Option<String>,
    #[serde(default = "yes")]
    pub openrouter_fallback: bool,
    /// Whether another local model may serve the key's requests.
    #[serde(default = "yes")]
    pub allow_model_fallback: bool,
    /// How many local slots the key may hold at once; unset means no limit.
    #[serde(default)]
    pub max_slots: Option<u32>,
    #[serde(default = "yes")]
    pub enabled: bool,
}

impl ApiKey {
    pub fn allows(&self, model: &str) -> bool {
        self.models.iter().any(|m| m == "*" || m == model)
    }
}

fn any_model() -> Vec<String> {
    vec!["*".to_owned()]
}
