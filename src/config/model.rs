use std::{
    collections::BTreeSet,
    net::{Ipv4Addr, SocketAddr},
    path::PathBuf,
    sync::Arc,
    time::Duration,
};

use ipnet::IpNet;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use super::Secret;
use crate::db::{Role, UserRow};

/// The whole configuration, in the shape of the YAML file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default)]
    pub server: Server,
    #[serde(default)]
    pub database: Database,
    pub security: Security,
    /// Single sign-on. Without it, users log in with a password only.
    #[serde(default)]
    pub oidc: Option<Oidc>,
    #[serde(default)]
    pub health: Health,
    #[serde(default)]
    pub routing: Routing,
    #[serde(default)]
    pub retention: Retention,
    #[serde(default)]
    pub clients: Clients,
    #[serde(default)]
    pub web_search: WebSearch,
    #[serde(default)]
    pub files: Files,
    #[serde(default)]
    pub file_search: FileSearch,
    #[serde(default)]
    pub code_interpreter: CodeInterpreter,
    /// Servers whose tools the `mcp` tool of Responses may call.
    #[serde(default)]
    pub mcp_servers: Vec<McpServer>,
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
    /// Only in the database.
    #[serde(skip)]
    pub users: Vec<Arc<User>>,
}

impl Config {
    /// What requests to the backend may contain: its own tags, or else its model's, or else the
    /// engine's.
    pub fn inputs(&self, backend: &Backend) -> BTreeSet<Modality> {
        self.tags(backend, &backend.input, |model| &model.input)
            .unwrap_or_else(Backend::preset_inputs)
    }

    /// What answers of the backend may contain, found like [`Self::inputs`].
    pub fn outputs(&self, backend: &Backend) -> BTreeSet<Modality> {
        self.tags(backend, &backend.output, |model| &model.output)
            .unwrap_or_else(|| backend.preset_outputs())
    }

    /// The backend's own tags or else its model's, if either has any.
    fn tags(
        &self,
        backend: &Backend,
        own: &BTreeSet<Modality>,
        of_model: impl Fn(&Model) -> &BTreeSet<Modality>,
    ) -> Option<BTreeSet<Modality>> {
        let model = self.models.iter().find(|m| m.name == backend.model);
        [Some(own), model.map(of_model)]
            .into_iter()
            .flatten()
            .find(|tags| !tags.is_empty())
            .cloned()
    }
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

/// The OIDC provider where users log in.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Oidc {
    /// As the provider writes it into its tokens.
    pub issuer: String,
    pub client_id: String,
    pub client_secret: Secret,
    /// What the login button says.
    #[serde(default = "default_oidc_name")]
    pub name: String,
    /// The roles in the token that make a user an admin or a standard user.
    #[serde(default = "default_admin_role")]
    pub admin_role: String,
    #[serde(default = "default_standard_role")]
    pub standard_role: String,
    /// Other clients of the provider, like llama-chat, whose ID tokens are accepted in exchange for
    /// a session. They can act for every user who logs in to them.
    #[serde(default)]
    pub token_clients: Vec<String>,
    /// `name$secret`. Lets users with a password move to Rauthy.
    #[serde(default)]
    pub rauthy_api_key: Option<Secret>,
}

impl Oidc {
    /// The API key of Rauthy. An empty one, from an unset variable, is none.
    pub fn rauthy_api_key(&self) -> Option<&Secret> {
        self.rauthy_api_key
            .as_ref()
            .filter(|key| !key.expose().is_empty())
    }

    /// The name of a role at the provider.
    pub fn role_name(&self, role: Role) -> &str {
        match role {
            Role::Admin => &self.admin_role,
            Role::Standard => &self.standard_role,
        }
    }

    /// The role that the roles of a token give, if any. The higher one wins.
    pub fn role(&self, roles: &[String]) -> Option<Role> {
        [Role::Admin, Role::Standard]
            .into_iter()
            .find(|role| roles.iter().any(|name| name == self.role_name(*role)))
    }
}

fn default_oidc_name() -> String {
    "Single sign-on".to_owned()
}

fn default_admin_role() -> String {
    "llama-lb:admin".to_owned()
}

fn default_standard_role() -> String {
    "llama-lb:standard".to_owned()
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

/// The `web_search` tool of Responses, for backends that do not have it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct WebSearch {
    /// Address of a `SearXNG` instance; unset means no searches.
    pub url: Option<String>,
    /// How many results of a search the model gets.
    pub max_results: u32,
    pub timeout_secs: u64,
    /// How many searches one response may take.
    pub max_searches: u32,
}

impl Default for WebSearch {
    fn default() -> Self {
        Self {
            url: None,
            max_results: 5,
            timeout_secs: 10,
            max_searches: 10,
        }
    }
}

/// Files that clients upload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Files {
    pub max_file_mb: u32,
    /// For all files of an API key, or of a user, unless they have a limit of their own.
    pub max_storage_mb: u32,
}

impl Default for Files {
    fn default() -> Self {
        Self {
            max_file_mb: 32,
            max_storage_mb: 1024,
        }
    }
}

/// Searching in vector stores, and the `file_search` tool of Responses for backends that do not have
/// it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct FileSearch {
    /// The model to search by meaning with; unset means that only words are searched for.
    pub embedding_model: Option<String>,
    /// What the model wants to have in front of questions.
    pub query_prefix: String,
    /// What the model wants to have in front of texts to be found.
    pub document_prefix: String,
    /// How many chunks the model gets for a search if the client does not say.
    pub max_results: u32,
    /// How many searches one response may take.
    pub max_searches: u32,
}

impl Default for FileSearch {
    fn default() -> Self {
        Self {
            embedding_model: None,
            query_prefix: String::new(),
            document_prefix: String::new(),
            max_results: 8,
            max_searches: 10,
        }
    }
}

/// The sandbox for the `code_interpreter` tool of Responses.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CodeInterpreter {
    /// Address of the sandbox, or `unix:` with the path of its socket; unset means that no code runs.
    pub url: Option<String>,
    /// What the sandbox has as `SANDBOX_TOKEN`.
    pub token: Option<Secret>,
    /// How long one call may take.
    pub timeout_secs: u64,
    /// How many calls one response may take.
    pub max_calls: u32,
    /// How much memory a container may have.
    pub max_memory_mb: u32,
    /// How many containers an API key may have at once.
    pub max_containers: u32,
}

impl Default for CodeInterpreter {
    fn default() -> Self {
        Self {
            url: None,
            token: None,
            timeout_secs: 60,
            max_calls: 20,
            max_memory_mb: 1024,
            max_containers: 4,
        }
    }
}

/// How much space there is for files, in MiB.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Storage {
    /// For the files of the key alone.
    pub key: Option<u32>,
    /// The id of a user, and the space for the files of all their keys together.
    pub user: Option<(i64, u32)>,
}

/// What the client setup scripts choose.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Clients {
    /// Name of the model that the scripts make the default. Unset: the first one the key may use.
    pub main_model: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Model {
    /// The name clients send; also the model's id.
    pub name: String,
    /// What people see instead of the name. Clients cannot request it.
    #[serde(default)]
    pub display_name: Option<String>,
    #[serde(default)]
    pub aliases: Vec<String>,
    /// Models to fall back to, in order. Empty: any other model, most free slots first.
    #[serde(default)]
    pub fallback_order: Vec<String>,
    /// What requests to its backends may contain, for those without tags of their own.
    #[serde(default)]
    pub input: BTreeSet<Modality>,
    /// What answers of its backends may contain, for those without tags of their own.
    #[serde(default)]
    pub output: BTreeSet<Modality>,
    /// A disabled model is not offered to clients. Its names are free for other models.
    #[serde(default = "yes")]
    pub enabled: bool,
    /// Largest context window, for client setup scripts. Unset: clients use their default.
    #[serde(default)]
    pub context_window: Option<u32>,
    /// Largest output, for client setup scripts. Unset: clients use their default.
    #[serde(default)]
    pub max_output_tokens: Option<u32>,
    /// Reasoning efforts a client may ask for, e.g. `none`, `low`, `high`, `xhigh`, `max`.
    /// `/v1/models` lists them. Empty: setup scripts leave reasoning to the client.
    #[serde(default)]
    pub reasoning_efforts: Vec<String>,
    /// The effort clients and setup scripts choose by default, also in `/v1/models`; must be in
    /// [`Self::reasoning_efforts`].
    #[serde(default)]
    pub default_reasoning_effort: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Backend {
    pub id: String,
    /// What people see instead of the id.
    #[serde(default)]
    pub display_name: Option<String>,
    pub model: String,
    pub base_url: String,
    /// Written into `model` when forwarding; the model's name when unset.
    #[serde(default)]
    pub upstream_model: Option<String>,
    #[serde(default = "all_apis")]
    pub api: Vec<Api>,
    /// What requests may contain; empty means the default, see [`Config::inputs`].
    #[serde(default)]
    pub input: BTreeSet<Modality>,
    /// What answers may contain; empty means the default, see [`Config::outputs`].
    #[serde(default)]
    pub output: BTreeSet<Modality>,
    pub slots: u32,
    #[serde(default)]
    pub api_key: Option<Secret>,
    #[serde(default = "default_health_path")]
    pub health_path: String,
    #[serde(default)]
    pub engine: Engine,
    /// What a `ComfyUI` server executes for requests in the format of `OpenAI`.
    #[serde(default)]
    pub workflows: Workflows,
    #[serde(default = "yes")]
    pub enabled: bool,
}

/// Workflows in the API format of `ComfyUI`, with placeholders for the fields of requests.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Workflows {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub generations: Option<Map<String, Value>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub edits: Option<Map<String, Value>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub videos: Option<Map<String, Value>>,
}

/// What a workflow is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Purpose {
    Generations,
    Edits,
    Videos,
}

impl Purpose {
    pub const ALL: [Self; 3] = [Self::Generations, Self::Edits, Self::Videos];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Generations => "generations",
            Self::Edits => "edits",
            Self::Videos => "videos",
        }
    }
}

impl Workflows {
    pub const fn get(&self, purpose: Purpose) -> Option<&Map<String, Value>> {
        match purpose {
            Purpose::Generations => self.generations.as_ref(),
            Purpose::Edits => self.edits.as_ref(),
            Purpose::Videos => self.videos.as_ref(),
        }
    }

    /// The formats of requests that the workflows are for.
    fn formats(&self) -> impl Iterator<Item = Api> + use<> {
        let images = self.generations.is_some() || self.edits.is_some();
        let videos = self.videos.is_some();
        [(images, Api::Images), (videos, Api::Videos)]
            .into_iter()
            .filter_map(|(is_there, api)| is_there.then_some(api))
    }
}

/// A kind of content that goes into or comes out of a model.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Modality {
    Text,
    Image,
    Audio,
    Video,
}

impl Modality {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Image => "image",
            Self::Audio => "audio",
            Self::Video => "video",
        }
    }
}

/// A wire format.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Api {
    #[serde(rename = "openai")]
    OpenAi,
    Anthropic,
    Responses,
    /// Vectors of texts: `/v1/embeddings`.
    Embeddings,
    /// Image generation: `/v1/images/*`.
    Images,
    /// Video generation: `/v1/videos`.
    Videos,
    /// `ComfyUI`'s own API, below `/comfyui/{model}`. The engine brings it, so it is not set in
    /// [`Backend::api`].
    ComfyUi,
}

impl Api {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::OpenAi => "openai",
            Self::Anthropic => "anthropic",
            Self::Responses => "responses",
            Self::Embeddings => "embeddings",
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
    /// Whether the backend takes requests in this format.
    pub fn serves(&self, api: Api) -> bool {
        if api == Api::ComfyUi {
            self.engine.has_comfyui_api()
        } else if self.engine == Engine::ComfyUi {
            self.workflows.formats().any(|format| format == api)
        } else {
            self.api.contains(&api) || (api == Api::Images && self.makes_stills())
        }
    }

    /// Whether llama-lb answers `/v1/responses` for the backend by asking it for a chat.
    pub fn emulates_responses(&self) -> bool {
        !self.engine.has_comfyui_api()
            && self.api.contains(&Api::OpenAi)
            && !self.api.contains(&Api::Responses)
    }

    /// Whether pictures come out of a model that only makes videos, as frames of a short one.
    pub fn makes_stills(&self) -> bool {
        matches!(self.engine, Engine::Radiance | Engine::Wan2gp)
            && self.api.contains(&Api::Videos)
            && !self.api.contains(&Api::Images)
    }

    /// Whether the backend changes given pictures. Models that only make videos cannot do that.
    pub fn edits(&self) -> bool {
        self.serves(Api::Images) && !self.makes_stills() && self.is_prepared_for(Purpose::Edits)
    }

    /// Whether a `ComfyUI` server has the workflow. Other engines need none.
    pub const fn is_prepared_for(&self, purpose: Purpose) -> bool {
        !matches!(self.engine, Engine::ComfyUi) || self.workflows.get(purpose).is_some()
    }

    /// The formats of [`Self::api`] that count. Those of a `ComfyUI` server come from its workflows.
    pub fn formats(&self) -> impl Iterator<Item = Api> {
        let (set, of_workflows) = if self.engine == Engine::ComfyUi {
            (&[][..], Some(self.workflows.formats()))
        } else {
            (&self.api[..], None)
        };
        // Older configurations name `comfyui` there.
        let set = set.iter().copied().filter(|api| *api != Api::ComfyUi);
        set.chain(of_workflows.into_iter().flatten())
    }

    pub fn serves_media(&self) -> bool {
        self.engine.has_comfyui_api() || self.formats().any(Api::is_media)
    }

    /// The input tags of every engine.
    fn preset_inputs() -> BTreeSet<Modality> {
        BTreeSet::from([Modality::Text, Modality::Image])
    }

    /// The output tags of the engine. Engines that serve several kinds of models go by the formats.
    fn preset_outputs(&self) -> BTreeSet<Modality> {
        // Without formats, a workflow may make either.
        if self.engine.has_comfyui_api() && self.formats().next().is_none() {
            return BTreeSet::from([Modality::Image, Modality::Video]);
        }
        let stills = self.makes_stills().then_some(Modality::Image);
        self.formats()
            .filter_map(|api| match api {
                Api::Images => Some(Modality::Image),
                Api::Videos => Some(Modality::Video),
                Api::OpenAi | Api::Anthropic | Api::Responses | Api::ComfyUi => {
                    Some(Modality::Text)
                }
                // Vectors are none of them.
                Api::Embeddings => None,
            })
            .chain(stills)
            .collect()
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
#[expect(
    clippy::enum_variant_names,
    reason = "`QEngine` is the name of the product"
)]
pub enum Engine {
    Radiance,
    Basalt,
    Strata,
    QEngine,
    ComfyUi,
    /// `WanGP` with the plugin in `integrations/wan2gp`.
    Wan2gp,
    /// llama.cpp's `llama-server`.
    LlamaCpp,
    Vllm,
    SgLang,
    #[default]
    Generic,
}

impl Engine {
    /// `ComfyUI` servers have it, and llama-lb imitates it for `WanGP`.
    pub const fn has_comfyui_api(self) -> bool {
        matches!(self, Self::ComfyUi | Self::Wan2gp)
    }

    /// Whether it serves OpenAI's `/v1/completions`.
    pub const fn has_completions(self) -> bool {
        !matches!(self, Self::Strata | Self::QEngine)
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Radiance => "radiance",
            Self::Basalt => "basalt",
            Self::Strata => "strata",
            Self::QEngine => "qengine",
            Self::ComfyUi => "comfyui",
            Self::Wan2gp => "wan2gp",
            Self::LlamaCpp => "llamacpp",
            Self::Vllm => "vllm",
            Self::SgLang => "sglang",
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
    /// Makes the embeddings for models that no backend makes them for; unset means none does.
    pub embedding_model: Option<String>,
}

impl Default for OpenRouter {
    fn default() -> Self {
        Self {
            base_url: "https://openrouter.ai/api/v1".to_owned(),
            accounts: Vec::new(),
            default_account: None,
            embedding_model: Some("baai/bge-m3".to_owned()),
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

/// A server whose tools models may call through the `mcp` tool of Responses.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct McpServer {
    pub id: String,
    /// Address of its Streamable HTTP endpoint.
    pub url: String,
    /// Sent as bearer token, unless the client brings one of its own.
    #[serde(default)]
    pub api_key: Option<Secret>,
    /// Names of the tools that may be called; `*` allows all.
    #[serde(default = "any")]
    pub allowed_tools: Vec<String>,
    /// How long connecting, listing the tools or a call may take.
    #[serde(default = "mcp_timeout_secs")]
    pub timeout_secs: u64,
    #[serde(default = "yes")]
    pub enabled: bool,
}

impl McpServer {
    pub fn allows(&self, tool: &str) -> bool {
        any_or_named(&self.allowed_tools, tool)
    }
}

const fn mcp_timeout_secs() -> u64 {
    60
}

/// A group of client routes. The admin API is not among them, because it takes no API keys.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Scope {
    /// All groups, also future ones.
    #[serde(rename = "*")]
    Any,
    /// Chat and text completions, in the formats of `OpenAI` and Anthropic.
    Chat,
    /// Responses and conversations.
    Responses,
    Embeddings,
    Images,
    Videos,
    ComfyUi,
    /// The MCP server with all its tools, whatever they make.
    Mcp,
}

impl Scope {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Any => "*",
            Self::Chat => "chat",
            Self::Responses => "responses",
            Self::Embeddings => "embeddings",
            Self::Images => "images",
            Self::Videos => "videos",
            Self::ComfyUi => "comfyui",
            Self::Mcp => "mcp",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
// Every one is a switch of its own in the config.
#[allow(clippy::struct_excessive_bools)]
pub struct ApiKey {
    pub id: String,
    #[serde(default)]
    pub name: String,
    /// Hex SHA-256 of the key; the key itself is never stored.
    pub key_sha256: String,
    /// Names of the models the key may use; `*` allows all.
    #[serde(default = "any")]
    pub models: Vec<String>,
    #[serde(default)]
    pub openrouter_account: Option<String>,
    /// Overrides the account's default model.
    #[serde(default)]
    pub openrouter_model: Option<String>,
    #[serde(default = "yes")]
    pub openrouter_fallback: bool,
    /// Whether the key's queries may go to a search engine.
    #[serde(default)]
    pub web_search: bool,
    /// Whether the key may upload files.
    #[serde(default)]
    pub files: bool,
    /// Whether models may run code in the sandbox for the key.
    #[serde(default)]
    pub code_interpreter: bool,
    /// How much space its files may take; unset means the global limit.
    #[serde(default)]
    pub max_storage_mb: Option<u32>,
    /// Ids of the MCP servers that the key may use; `*` allows all.
    #[serde(default)]
    pub mcp_servers: Vec<String>,
    /// Whether another local model may serve the key's requests.
    #[serde(default = "yes")]
    pub allow_model_fallback: bool,
    /// How many local slots the key may hold at once; unset means no limit.
    #[serde(default)]
    pub max_slots: Option<u32>,
    /// The routes the key may use.
    #[serde(default = "any_scope")]
    pub scopes: Vec<Scope>,
    /// From when on the key is refused, in Unix milliseconds; unset means never.
    #[serde(default)]
    pub expires_at: Option<i64>,
    #[serde(default = "yes")]
    pub enabled: bool,
    /// Who issued the key. It can never do more than this user may, whatever its own fields say.
    #[serde(skip)]
    pub user: Option<Arc<User>>,
}

/// What a key may do. The fields alone do not tell, because the limits of its user apply too.
impl ApiKey {
    pub fn is_enabled(&self) -> bool {
        self.enabled && self.user.as_ref().is_none_or(|user| user.enabled)
    }

    /// Whether the key works at this time, in Unix milliseconds.
    pub fn is_valid(&self, now: i64) -> bool {
        self.is_enabled() && self.expires_at.is_none_or(|end| now < end)
    }

    /// Whether the key has one of these scopes. Routes for every key need none.
    pub fn has_scope(&self, needs: &[Scope]) -> bool {
        needs.is_empty()
            || self
                .scopes
                .iter()
                .any(|scope| *scope == Scope::Any || needs.contains(scope))
    }

    pub fn allows(&self, model: &str) -> bool {
        any_or_named(&self.models, model) && self.limits().is_none_or(|limits| limits.allows(model))
    }

    /// Whether the key may use every model, also those that llama-lb does not know.
    pub fn allows_all(&self) -> bool {
        // No model has this name.
        self.allows("*")
    }

    pub fn may_fall_back(&self) -> bool {
        self.allow_model_fallback
            && self
                .limits()
                .is_none_or(|limits| limits.allow_model_fallback)
    }

    pub fn may_use_openrouter(&self) -> bool {
        self.openrouter_fallback
            && self
                .limits()
                .is_none_or(|limits| limits.openrouter_fallback)
    }

    pub fn may_search_web(&self) -> bool {
        self.web_search && self.limits().is_none_or(|limits| limits.web_search)
    }

    pub fn may_use_files(&self) -> bool {
        self.files && self.limits().is_none_or(|limits| limits.files)
    }

    pub fn may_run_code(&self) -> bool {
        self.code_interpreter && self.limits().is_none_or(|limits| limits.code_interpreter)
    }

    /// A standard user would get more space with every new key otherwise.
    pub fn storage(&self, files: &Files) -> Storage {
        let user = self.user.as_ref();
        let user = user.and_then(|user| Some((user.id, user.limits()?.max_storage_mb)));
        let user = user.map(|(id, limit)| (id, limit.unwrap_or(files.max_storage_mb)));
        let own = self.max_storage_mb;
        Storage {
            key: own.or_else(|| user.is_none().then_some(files.max_storage_mb)),
            user,
        }
    }

    pub fn may_use_mcp(&self, server: &str) -> bool {
        any_or_named(&self.mcp_servers, server)
            && self
                .limits()
                .is_none_or(|limits| limits.may_use_mcp(server))
    }

    pub fn openrouter_account(&self) -> Option<&String> {
        self.limits()
            .map_or(&self.openrouter_account, |limits| {
                &limits.openrouter_account
            })
            .as_ref()
    }

    pub fn openrouter_model(&self) -> Option<&String> {
        self.limits()
            .map_or(&self.openrouter_model, |limits| &limits.openrouter_model)
            .as_ref()
    }

    fn limits(&self) -> Option<&Limits> {
        self.user.as_ref()?.limits()
    }
}

/// A user of the web UI, as far as their API keys are concerned.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct User {
    pub id: i64,
    pub username: String,
    pub role: Role,
    pub enabled: bool,
    pub limits: Limits,
}

impl User {
    /// The limits that apply; there are none for an admin.
    pub fn limits(&self) -> Option<&Limits> {
        (self.role == Role::Standard).then_some(&self.limits)
    }
}

impl TryFrom<&UserRow> for User {
    type Error = serde_json::Error;

    fn try_from(row: &UserRow) -> Result<Self, Self::Error> {
        Ok(Self {
            id: row.id,
            username: row.username.clone(),
            role: row.role,
            enabled: !row.disabled,
            limits: serde_json::from_value(row.limits.clone().into())?,
        })
    }
}

/// What the keys of a standard user may do at most.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
// Every one is a switch of its own.
#[allow(clippy::struct_excessive_bools)]
pub struct Limits {
    /// Names of models; `*` allows all.
    #[serde(default = "any")]
    pub models: Vec<String>,
    /// How many local slots all keys of the user may hold together; unset means no limit.
    #[serde(default)]
    pub max_slots: Option<u32>,
    #[serde(default = "yes")]
    pub allow_model_fallback: bool,
    #[serde(default = "yes")]
    pub openrouter_fallback: bool,
    #[serde(default)]
    pub web_search: bool,
    #[serde(default)]
    pub files: bool,
    #[serde(default)]
    pub code_interpreter: bool,
    /// How much space the files of all keys of the user may take; unset means the global limit.
    #[serde(default)]
    pub max_storage_mb: Option<u32>,
    /// Ids of MCP servers; `*` allows all.
    #[serde(default)]
    pub mcp_servers: Vec<String>,
    #[serde(default)]
    pub openrouter_account: Option<String>,
    #[serde(default)]
    pub openrouter_model: Option<String>,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            models: any(),
            max_slots: None,
            allow_model_fallback: true,
            openrouter_fallback: true,
            web_search: false,
            files: false,
            code_interpreter: false,
            max_storage_mb: None,
            mcp_servers: Vec::new(),
            openrouter_account: None,
            openrouter_model: None,
        }
    }
}

impl Limits {
    pub fn allows(&self, model: &str) -> bool {
        any_or_named(&self.models, model)
    }

    pub fn may_use_mcp(&self, server: &str) -> bool {
        any_or_named(&self.mcp_servers, server)
    }
}

fn any_or_named(names: &[String], name: &str) -> bool {
    names.iter().any(|n| n == "*" || n == name)
}

fn any() -> Vec<String> {
    vec!["*".to_owned()]
}

fn any_scope() -> Vec<Scope> {
    vec![Scope::Any]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::testing::config;

    #[test]
    fn the_engine_brings_the_comfyui_api_and_presets_the_tags() {
        use Modality::{Image, Text, Video};
        let config = config();
        let mut backend = config.backends[0].clone();
        for (engine, api, serves_comfyui, outputs) in [
            (Engine::Generic, Api::OpenAi, false, vec![Text]),
            (Engine::Strata, Api::OpenAi, false, vec![Text]),
            (Engine::QEngine, Api::OpenAi, false, vec![Text]),
            (Engine::Basalt, Api::OpenAi, false, vec![Text]),
            (Engine::LlamaCpp, Api::OpenAi, false, vec![Text]),
            (Engine::LlamaCpp, Api::Embeddings, false, vec![]),
            (Engine::Vllm, Api::OpenAi, false, vec![Text]),
            (Engine::SgLang, Api::OpenAi, false, vec![Text]),
            (Engine::Radiance, Api::Images, false, vec![Image]),
            (Engine::Radiance, Api::Videos, false, vec![Image, Video]),
            (Engine::Generic, Api::Videos, false, vec![Video]),
            (Engine::ComfyUi, Api::OpenAi, true, vec![Image, Video]),
            (Engine::Wan2gp, Api::Images, true, vec![Image]),
            (Engine::Wan2gp, Api::Videos, true, vec![Image, Video]),
        ] {
            backend.engine = engine;
            backend.api = vec![api];
            // The configuration names engines as `as_str` does.
            assert_eq!(serde_json::json!(engine), engine.as_str());
            assert_eq!(backend.serves(Api::ComfyUi), serves_comfyui, "{engine:?}");
            assert_eq!(backend.serves(api), engine != Engine::ComfyUi, "{engine:?}");
            assert_eq!(config.inputs(&backend), [Text, Image].into(), "{engine:?}");
            assert_eq!(
                config.outputs(&backend),
                outputs.into_iter().collect(),
                "{engine:?}"
            );
            // Pictures of a video model are no format of its own.
            let formats = usize::from(engine != Engine::ComfyUi);
            assert_eq!(backend.formats().count(), formats, "{engine:?}");
        }
    }

    #[test]
    fn tags_come_from_the_backend_then_the_model_then_the_engine() {
        use Modality::{Audio, Image, Text};
        let mut config = config();
        config.models[0].input = [Text, Audio].into();
        let backend = config.backends[0].clone();
        assert_eq!(backend.model, config.models[0].name);
        assert_eq!(config.inputs(&backend), [Text, Audio].into());
        // Each of the two is looked up on its own.
        assert_eq!(config.outputs(&backend), [Text].into());

        config.models[0].output = [Text, Audio].into();
        let mut tagged = backend.clone();
        tagged.input = [Image].into();
        assert_eq!(config.inputs(&tagged), [Image].into());
        assert_eq!(config.outputs(&tagged), [Text, Audio].into());

        // Other models keep their engine's.
        let mut other = backend;
        other.model.clone_from(&config.models[1].name);
        assert_eq!(config.inputs(&other), [Text, Image].into());
        assert_eq!(config.outputs(&other), [Text].into());
    }

    #[test]
    fn a_key_is_open_for_all_models_only_if_its_user_is_too() {
        let mut key = config().api_keys.remove(0);
        let limited = |models: Vec<String>, role| {
            Some(Arc::new(User {
                id: 1,
                username: "someone".into(),
                role,
                enabled: true,
                limits: Limits {
                    models,
                    ..Limits::default()
                },
            }))
        };
        assert!(key.allows_all());
        key.user = limited(any(), Role::Standard);
        assert!(key.allows_all());
        key.user = limited(vec!["model-a".into()], Role::Standard);
        assert!(!key.allows_all());
        // The limits do not apply to an admin.
        key.user = limited(vec!["model-a".into()], Role::Admin);
        assert!(key.allows_all());
        key.models = vec!["model-a".into()];
        assert!(!key.allows_all());
    }

    #[test]
    fn keys_of_a_user_share_their_space_for_files() {
        let files = Files::default();
        let mut key = config().api_keys.remove(0);
        let storage = |key, user| Storage { key, user };
        assert_eq!(key.storage(&files), storage(Some(1024), None));
        key.max_storage_mb = Some(5);
        assert_eq!(key.storage(&files), storage(Some(5), None));
        let owner = |role, max_storage_mb| {
            Some(Arc::new(User {
                id: 7,
                username: "someone".into(),
                role,
                enabled: true,
                limits: Limits {
                    max_storage_mb,
                    ..Limits::default()
                },
            }))
        };
        key.user = owner(Role::Standard, None);
        assert_eq!(key.storage(&files), storage(Some(5), Some((7, 1024))));
        key.max_storage_mb = None;
        key.user = owner(Role::Standard, Some(9));
        assert_eq!(key.storage(&files), storage(None, Some((7, 9))));
        key.user = owner(Role::Admin, Some(9));
        assert_eq!(key.storage(&files), storage(Some(1024), None));
    }

    #[test]
    fn video_models_of_known_engines_make_pictures_too() {
        let mut backend = config().backends.remove(0);
        for (engine, api, stills, images) in [
            (Engine::Radiance, vec![Api::Videos], true, true),
            (Engine::Wan2gp, vec![Api::Videos], true, true),
            (Engine::Generic, vec![Api::Videos], false, false),
            (Engine::Radiance, vec![Api::Images], false, true),
            (
                Engine::Radiance,
                vec![Api::Images, Api::Videos],
                false,
                true,
            ),
            (Engine::Radiance, vec![Api::OpenAi], false, false),
        ] {
            backend.engine = engine;
            backend.api = api;
            assert_eq!(backend.makes_stills(), stills, "{backend:?}");
            assert_eq!(backend.serves(Api::Images), images, "{backend:?}");
        }
    }
}
