use std::collections::HashSet;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use url::{Host, Url};

use super::{Api, Backend, Config, Engine, Oidc, OpenRouter, Purpose, Workflows};
use crate::proxy::comfyui::template;

const MIN_SECRET_BYTES: usize = 32;

/// A file is in memory as a whole while it is sent, and in one row of the database.
const MAX_FILE_MB: u32 = 512;

/// The same as clients can ask for.
const MAX_CHUNKS: u32 = 50;

/// Less is not enough to start Python with its packages, as the sandbox knows too.
const MIN_SANDBOX_MB: u32 = 128;

impl Config {
    /// Every problem found, as messages for the operator. Empty when the config is usable.
    pub fn problems(&self) -> Vec<String> {
        let mut out = Vec::new();
        self.check_globals(&mut out);
        self.check_models(&mut out);
        self.check_clients(&mut out);
        self.check_backends(&mut out);
        self.check_openrouter(&mut out);
        self.check_api_keys(&mut out);
        if let Some(url) = &self.web_search.url {
            check_url("web_search.url", url, &mut out);
        }
        self.check_code_interpreter(&mut out);
        if self.files.max_file_mb > MAX_FILE_MB {
            out.push(format!("files.max_file_mb: must be at most {MAX_FILE_MB}"));
        }
        if self.file_search.max_results > MAX_CHUNKS {
            out.push(format!(
                "file_search.max_results: must be at most {MAX_CHUNKS}"
            ));
        }
        // Another name can be one that OpenRouter makes the embeddings for.
        if self.file_search.embedding_model.as_deref() == Some("") {
            out.push("file_search.embedding_model: must not be empty".to_owned());
        }
        self.check_mcp_servers(&mut out);
        self.check_users(&mut out);
        if let Some(oidc) = &self.oidc {
            oidc.check(self.server.public_url.as_deref(), &mut out);
        }
        for path in &self.comfyui.allowed_paths {
            // One segment at least, or everything would be allowed.
            if !path.starts_with('/') || path.trim_matches('/').is_empty() {
                out.push(format!(
                    "comfyui.allowed_paths: {path:?} must start with / and name a path"
                ));
            }
        }
        out
    }

    fn check_globals(&self, out: &mut Vec<String>) {
        match STANDARD.decode(self.security.secret.expose()) {
            Err(_) => out.push("security.secret: not valid base64".to_owned()),
            Ok(bytes) if bytes.len() < MIN_SECRET_BYTES => out.push(format!(
                "security.secret: needs at least {MIN_SECRET_BYTES} bytes, has {}",
                bytes.len()
            )),
            Ok(_) => {}
        }
        if !self.server.public_base_path.starts_with('/') {
            out.push("server.public_base_path: must start with /".to_owned());
        }
        if let Some(url) = &self.server.public_url
            && !url.starts_with("http://")
            && !url.starts_with("https://")
        {
            out.push("server.public_url: must start with http:// or https://".to_owned());
        }
        let positive = [
            (
                "server.request_timeout_secs",
                self.server.request_timeout_secs,
            ),
            ("server.max_body_mb", self.server.max_body_mb as u64),
            (
                "security.jwt_ttl_hours",
                u64::from(self.security.jwt_ttl_hours),
            ),
            ("health.interval_secs", self.health.interval_secs),
            ("health.dead_interval_secs", self.health.dead_interval_secs),
            ("health.timeout_secs", self.health.timeout_secs),
            ("routing.max_attempts", u64::from(self.routing.max_attempts)),
            (
                "retention.request_log_days",
                u64::from(self.retention.request_log_days),
            ),
            (
                "retention.responses_days",
                u64::from(self.retention.responses),
            ),
            ("retention.stats_days", u64::from(self.retention.stats_days)),
            (
                "web_search.max_results",
                u64::from(self.web_search.max_results),
            ),
            ("web_search.timeout_secs", self.web_search.timeout_secs),
            (
                "web_search.max_searches",
                u64::from(self.web_search.max_searches),
            ),
            ("files.max_file_mb", u64::from(self.files.max_file_mb)),
            ("files.max_storage_mb", u64::from(self.files.max_storage_mb)),
            (
                "file_search.max_results",
                u64::from(self.file_search.max_results),
            ),
            (
                "file_search.max_searches",
                u64::from(self.file_search.max_searches),
            ),
            (
                "code_interpreter.timeout_secs",
                self.code_interpreter.timeout_secs,
            ),
            (
                "code_interpreter.max_calls",
                u64::from(self.code_interpreter.max_calls),
            ),
            (
                "code_interpreter.max_containers",
                u64::from(self.code_interpreter.max_containers),
            ),
        ];
        for (field, value) in positive {
            if value == 0 {
                out.push(format!("{field}: must be at least 1"));
            }
        }
    }

    fn check_code_interpreter(&self, out: &mut Vec<String>) {
        let config = &self.code_interpreter;
        match &config.url {
            Some(url) if url.starts_with("unix:/") => {}
            Some(url) if url.starts_with("unix:") => {
                out.push("code_interpreter.url: the path after unix: must start with /".to_owned());
            }
            Some(url) => check_url("code_interpreter.url", url, out),
            None => {}
        }
        if config.max_memory_mb < MIN_SANDBOX_MB {
            out.push(format!(
                "code_interpreter.max_memory_mb: must be at least {MIN_SANDBOX_MB}"
            ));
        }
    }

    fn check_models(&self, out: &mut Vec<String>) {
        check_ids("models", self.models.iter().map(|m| m.name.as_str()), out);
        self.check_model_names(out);
        let names = self.models.iter();
        check_display_names(
            "models",
            &names
                .map(|m| (m.name.as_str(), m.display_name.as_deref()))
                .collect::<Vec<_>>(),
            out,
        );
        for model in &self.models {
            let at = format!("models.{}", model.name);
            for target in &model.fallback_order {
                if !self.has_model(target) {
                    out.push(format!("{at}.fallback_order: unknown model {target:?}"));
                }
            }
            if model.context_window.is_some_and(|window| window == 0) {
                out.push(format!("{at}.context_window: must be at least 1"));
            }
            if model.max_output_tokens.is_some_and(|tokens| tokens == 0) {
                out.push(format!("{at}.max_output_tokens: must be at least 1"));
            }
            if model.reasoning_efforts.iter().any(String::is_empty) {
                out.push(format!("{at}.reasoning_efforts: empty effort"));
            }
            for effort in &model.reasoning_efforts {
                if !effort.is_empty() && !crate::proxy::effort::LEVELS.contains(&effort.as_str()) {
                    out.push(format!("{at}.reasoning_efforts: unknown effort {effort:?}"));
                }
            }
            if let Some(effort) = &model.default_reasoning_effort
                && !model.reasoning_efforts.contains(effort)
            {
                out.push(format!(
                    "{at}.default_reasoning_effort: {effort:?} is not in reasoning_efforts"
                ));
            }
            let mut seen = HashSet::new();
            for effort in &model.reasoning_efforts {
                if !seen.insert(effort) {
                    out.push(format!(
                        "{at}.reasoning_efforts: {effort:?} is used more than once"
                    ));
                }
            }
        }
    }

    fn check_clients(&self, out: &mut Vec<String>) {
        if let Some(name) = &self.clients.main_model
            && !self.has_model(name)
        {
            out.push(format!("clients.main_model: unknown model {name:?}"));
        }
    }

    /// Names and aliases share one namespace, since clients send both as `model`. Only enabled
    /// models are in it, so a disabled one can wait with the names of another.
    fn check_model_names(&self, out: &mut Vec<String>) {
        let mut names = HashSet::new();
        for model in &self.models {
            if model.aliases.iter().any(String::is_empty) {
                out.push(format!("models.{}.aliases: empty alias", model.name));
            }
        }
        for model in self.models.iter().filter(|m| m.enabled) {
            // A name that two models have is reported above.
            if self.models.iter().filter(|m| m.name == model.name).count() == 1
                && !names.insert(&model.name)
            {
                out.push(shared_name(&model.name));
            }
        }
        for alias in self
            .models
            .iter()
            .filter(|m| m.enabled)
            .flat_map(|m| &m.aliases)
            .filter(|alias| !alias.is_empty())
        {
            if !names.insert(alias) {
                out.push(shared_name(alias));
            }
        }
    }

    fn check_backends(&self, out: &mut Vec<String>) {
        check_ids("backends", self.backends.iter().map(|b| b.id.as_str()), out);
        let names = self.backends.iter();
        check_display_names(
            "backends",
            &names
                .map(|b| (b.id.as_str(), b.display_name.as_deref()))
                .collect::<Vec<_>>(),
            out,
        );
        for backend in &self.backends {
            let at = format!("backends.{}", backend.id);
            // Stored responses tell OpenRouter's answers apart by this.
            if backend.id.starts_with("openrouter:") {
                out.push(format!("{at}: an id must not start with \"openrouter:\""));
            }
            if !self.has_model(&backend.model) {
                out.push(format!("{at}.model: unknown model {:?}", backend.model));
            }
            check_url(&format!("{at}.base_url"), &backend.base_url, out);
            if backend.slots == 0 {
                out.push(format!("{at}.slots: must be at least 1"));
            }
            if !backend.engine.has_comfyui_api() {
                if backend.api.contains(&Api::ComfyUi) {
                    out.push(format!(
                        "{at}.api: comfyui is not a format, set engine: comfyui"
                    ));
                } else if backend.api.is_empty() {
                    out.push(format!("{at}.api: needs at least one format"));
                }
            }
            if !backend.health_path.starts_with('/') {
                out.push(format!("{at}.health_path: must start with /"));
            }
            check_workflows(&at, backend, out);
            if backend.engine == Engine::Wan2gp {
                for api in backend.formats().filter(|api| !api.is_media()) {
                    out.push(format!("{at}.api: WanGP has no {}", api.as_str()));
                }
                // A workflow for one of them does not work on the other.
                if self
                    .backends
                    .iter()
                    .any(|other| other.engine == Engine::ComfyUi && other.model == backend.model)
                {
                    out.push(format!(
                        "{at}.model: needs another model than that of ComfyUI servers"
                    ));
                }
            }
        }
    }

    fn check_openrouter(&self, out: &mut Vec<String>) {
        let openrouter = &self.openrouter;
        check_url("openrouter.base_url", &openrouter.base_url, out);
        check_ids(
            "openrouter.accounts",
            openrouter.accounts.iter().map(|a| a.id.as_str()),
            out,
        );
        for account in &openrouter.accounts {
            if account.api_key.is_none() {
                out.push(format!(
                    "openrouter.accounts.{}.api_key: missing",
                    account.id
                ));
            }
        }
        if let Some(id) = &openrouter.default_account {
            openrouter.check_account("openrouter.default_account", id, out);
        }
        if openrouter.embedding_model.as_deref() == Some("") {
            out.push("openrouter.embedding_model: must not be empty".to_owned());
        }
    }

    fn check_mcp_servers(&self, out: &mut Vec<String>) {
        let servers = &self.mcp_servers;
        check_ids("mcp_servers", servers.iter().map(|s| s.id.as_str()), out);
        for server in servers {
            let at = format!("mcp_servers.{}", server.id);
            check_url(&format!("{at}.url"), &server.url, out);
            if server.timeout_secs == 0 {
                out.push(format!("{at}.timeout_secs: must be at least 1"));
            }
        }
    }

    fn check_api_keys(&self, out: &mut Vec<String>) {
        check_ids("api_keys", self.api_keys.iter().map(|k| k.id.as_str()), out);
        let mut hashes = HashSet::new();
        for key in &self.api_keys {
            let at = format!("api_keys.{}", key.id);
            if key.key_sha256.len() != 64 || !key.key_sha256.bytes().all(|b| b.is_ascii_hexdigit())
            {
                out.push(format!("{at}.key_sha256: must be 64 hex digits"));
            } else if !hashes.insert(key.key_sha256.to_ascii_lowercase()) {
                out.push(format!("{at}.key_sha256: used by another key"));
            }
            if let Some(id) = &key.openrouter_account {
                self.openrouter
                    .check_account(&format!("{at}.openrouter_account"), id, out);
            }
            if key.max_slots.is_some_and(|limit| limit == 0) {
                out.push(format!("{at}.max_slots: must be at least 1"));
            }
            if key.max_storage_mb.is_some_and(|limit| limit == 0) {
                out.push(format!("{at}.max_storage_mb: must be at least 1"));
            }
            // A time in the past is fine: the server has to start with expired keys too.
            if key.expires_at.is_some_and(|end| end <= 0) {
                out.push(format!(
                    "{at}.expires_at: must be a time in Unix milliseconds"
                ));
            }
        }
    }

    fn check_users(&self, out: &mut Vec<String>) {
        for user in &self.users {
            let at = format!("users.{}", user.username);
            if let Some(id) = &user.limits.openrouter_account {
                self.openrouter
                    .check_account(&format!("{at}.openrouter_account"), id, out);
            }
            if user.limits.max_slots.is_some_and(|limit| limit == 0) {
                out.push(format!("{at}.max_slots: must be at least 1"));
            }
            if user.limits.max_storage_mb.is_some_and(|limit| limit == 0) {
                out.push(format!("{at}.max_storage_mb: must be at least 1"));
            }
        }
    }

    fn has_model(&self, name: &str) -> bool {
        self.models.iter().any(|m| m.name == name)
    }
}

impl Oidc {
    fn check(&self, public_url: Option<&str>, out: &mut Vec<String>) {
        match Url::parse(&self.issuer) {
            Ok(url) if url.scheme() == "https" => {}
            // Without TLS, anyone on the way could log in as anyone.
            Ok(url) if url.scheme() == "http" && is_loopback(&url) => {}
            Ok(_) => out.push("oidc.issuer: must be an https URL".to_owned()),
            Err(error) => out.push(format!("oidc.issuer: {error}")),
        }
        if public_url.is_none() {
            out.push("server.public_url: needed for oidc, which sends users back there".to_owned());
        }
        let needed = [
            ("client_id", self.client_id.as_str()),
            ("client_secret", self.client_secret.expose()),
            ("admin_role", &self.admin_role),
            ("standard_role", &self.standard_role),
        ];
        for (field, value) in needed {
            if value.is_empty() {
                out.push(format!("oidc.{field}: must not be empty"));
            }
        }
        if self.admin_role == self.standard_role {
            out.push("oidc.standard_role: must differ from admin_role".to_owned());
        }
        if self.token_clients.iter().any(String::is_empty) {
            out.push("oidc.token_clients: empty id".to_owned());
        }
        // Its tokens belong to the login here, which also checks the nonce.
        if self.token_clients.contains(&self.client_id) {
            out.push("oidc.token_clients: must not contain client_id".to_owned());
        }
        if let Some(key) = self.rauthy_api_key()
            && !key.expose().contains('$')
        {
            out.push("oidc.rauthy_api_key: must look like name$secret".to_owned());
        }
    }
}

fn check_workflows(at: &str, backend: &Backend, out: &mut Vec<String>) {
    if backend.engine != Engine::ComfyUi {
        if backend.workflows != Workflows::default() {
            out.push(format!("{at}.workflows: only for engine: comfyui"));
        }
        return;
    }
    for purpose in Purpose::ALL {
        let Some(workflow) = backend.workflows.get(purpose) else {
            continue;
        };
        for problem in template::problems(purpose, workflow) {
            let purpose = purpose.as_str();
            out.push(format!("{at}.workflows: {purpose}: {problem}"));
        }
    }
}

fn is_loopback(url: &Url) -> bool {
    match url.host() {
        Some(Host::Domain(name)) => name == "localhost",
        Some(Host::Ipv4(ip)) => ip.is_loopback(),
        Some(Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    }
}

impl OpenRouter {
    fn check_account(&self, field: &str, id: &str, out: &mut Vec<String>) {
        if !self.accounts.iter().any(|a| a.id == id) {
            out.push(format!("{field}: unknown account {id:?}"));
        }
    }
}

fn check_ids<'a>(field: &str, ids: impl Iterator<Item = &'a str>, out: &mut Vec<String>) {
    let mut seen = HashSet::new();
    for id in ids {
        if id.is_empty() {
            out.push(format!("{field}: empty id"));
        } else if !seen.insert(id) {
            out.push(format!("{field}: {id:?} is used more than once"));
        }
    }
}

/// Entries that look the same could not be told apart. `entries` are ids with their display names.
fn check_display_names(field: &str, entries: &[(&str, Option<&str>)], out: &mut Vec<String>) {
    for (i, (id, name)) in entries.iter().enumerate() {
        let Some(name) = name else { continue };
        let at = format!("{field}.{id}.display_name");
        if name.trim().is_empty() {
            out.push(format!("{at}: must not be empty"));
            continue;
        }
        let is_taken = entries.iter().enumerate().any(|(j, (other, shown))| {
            // Of two equal display names, only the second one is reported.
            other != id && (other == name || (j < i && shown.as_ref() == Some(name)))
        });
        if is_taken {
            out.push(format!("{at}: {name:?} is already the name of another one"));
        }
    }
}

fn shared_name(name: &str) -> String {
    format!("models: {name:?} names more than one enabled model")
}

fn check_url(field: &str, value: &str, out: &mut Vec<String>) {
    match Url::parse(value) {
        Ok(url) if matches!(url.scheme(), "http" | "https") => {}
        Ok(_) => out.push(format!("{field}: must be an http or https URL")),
        Err(error) => out.push(format!("{field}: {error}")),
    }
}

#[cfg(test)]
mod tests {
    use crate::config::{Config, Oidc, Secret, yaml::parse};

    const VALID: &str = include_str!("../../tests/fixtures/config.yaml");

    /// Turns on single sign-on, with one thing changed.
    fn oidc(edit: impl FnOnce(&mut Oidc)) -> impl FnOnce(&mut Config) {
        |config| {
            let mut oidc = Oidc {
                issuer: "https://auth.example/auth/v1/".into(),
                client_id: "llama-lb".into(),
                client_secret: Secret::new("secret"),
                name: "SSO".into(),
                admin_role: "llama-lb:admin".into(),
                standard_role: "llama-lb:standard".into(),
                token_clients: vec!["llama-chat".into()],
                rauthy_api_key: Some(Secret::new("")),
            };
            edit(&mut oidc);
            config.oidc = Some(oidc);
            config.server.public_url = Some("https://ai.example".into());
        }
    }

    #[test]
    fn accepts_single_sign_on() {
        assert_eq!(problems(oidc(|_| {})), Vec::<String>::new());
        for issuer in [
            "http://localhost:8080/auth/v1/",
            "http://127.0.0.1:1",
            "http://[::1]:1",
        ] {
            assert_eq!(
                problems(oidc(|o| o.issuer = issuer.into())),
                Vec::<String>::new()
            );
        }
    }

    fn problems(edit: impl FnOnce(&mut Config)) -> Vec<String> {
        let mut config = parse(VALID, |_| None).unwrap();
        assert_eq!(config.problems(), Vec::<String>::new());
        edit(&mut config);
        config.problems()
    }

    macro_rules! rejects {
        ($($name:ident: $edit:expr => $($message:expr),+;)*) => {$(
            #[test]
            fn $name() {
                assert_eq!(problems($edit), [$($message),+]);
            }
        )*};
    }

    rejects! {
        secret_not_base64: |c| c.security.secret = crate::config::Secret::new("%%%")
            => "security.secret: not valid base64";
        secret_too_short: |c| c.security.secret = crate::config::Secret::new("c2hvcnQ=")
            => "security.secret: needs at least 32 bytes, has 5";
        public_url_without_scheme: |c| c.server.public_url = Some("ai.example".into())
            => "server.public_url: must start with http:// or https://";
        oidc_issuer_without_tls: oidc(|o| o.issuer = "http://localhost.evil.example".into())
            => "oidc.issuer: must be an https URL";
        oidc_without_public_url: |c| { oidc(|_| {})(c); c.server.public_url = None; }
            => "server.public_url: needed for oidc, which sends users back there";
        oidc_without_secret: oidc(|o| o.client_secret = Secret::new(""))
            => "oidc.client_secret: must not be empty";
        oidc_with_equal_roles: oidc(|o| o.standard_role = o.admin_role.clone())
            => "oidc.standard_role: must differ from admin_role";
        oidc_with_an_empty_token_client: oidc(|o| o.token_clients.push(String::new()))
            => "oidc.token_clients: empty id";
        oidc_with_itself_as_token_client: oidc(|o| o.token_clients.push("llama-lb".into()))
            => "oidc.token_clients: must not contain client_id";
        oidc_with_half_an_api_key: oidc(|o| o.rauthy_api_key = Some(Secret::new("secret")))
            => "oidc.rauthy_api_key: must look like name$secret";
        relative_base_path: |c| c.server.public_base_path = "llm".into()
            => "server.public_base_path: must start with /";
        empty_display_name: |c| c.backends[0].display_name = Some(" ".into())
            => "backends.a1.display_name: must not be empty";
        display_name_of_another_backend: |c| {
            c.backends[0].display_name = Some("GPU box".into());
            c.backends[1].display_name = Some("GPU box".into());
        } => "backends.a2.display_name: \"GPU box\" is already the name of another one";
        display_name_like_another_id: |c| c.backends[0].display_name = Some("a2".into())
            => "backends.a1.display_name: \"a2\" is already the name of another one";
        display_name_like_another_model: |c| c.models[0].display_name = Some("model-b".into())
            => "models.model-a.display_name: \"model-b\" is already the name of another one";
        zero_interval: |c| c.health.interval_secs = 0
            => "health.interval_secs: must be at least 1";
        search_without_scheme: |c| c.web_search.url = Some("ftp://10.0.0.5".into())
            => "web_search.url: must be an http or https URL";
        mcp_server_without_scheme: |c| c.mcp_servers[0].url = "10.0.0.5/mcp".into()
            => "mcp_servers.wiki.url: relative URL without a base";
        mcp_server_without_time: |c| c.mcp_servers[0].timeout_secs = 0
            => "mcp_servers.wiki.timeout_secs: must be at least 1";
        no_search_results: |c| c.web_search.max_results = 0
            => "web_search.max_results: must be at least 1";
        zero_response_retention: |c| c.retention.responses = 0
            => "retention.responses_days: must be at least 1";
        duplicate_model: |c| c.models.push(crate::config::Model { aliases: vec![], ..c.models[0].clone() })
            => "models: \"model-a\" is used more than once";
        alias_equal_to_a_name: |c| c.models[0].aliases.push("model-b".into())
            => "models: \"model-b\" names more than one enabled model";
        unknown_fallback: |c| c.models[1].fallback_order.push("nope".into())
            => "models.model-b.fallback_order: unknown model \"nope\"";
        unknown_main_model: |c| c.clients.main_model = Some("nope".into())
            => "clients.main_model: unknown model \"nope\"";
        an_alias_as_main_model: |c| c.clients.main_model = Some("default".into())
            => "clients.main_model: unknown model \"default\"";
        zero_context_window: |c| c.models[0].context_window = Some(0)
            => "models.model-a.context_window: must be at least 1";
        zero_max_output_tokens: |c| c.models[0].max_output_tokens = Some(0)
            => "models.model-a.max_output_tokens: must be at least 1";
        empty_reasoning_effort: |c| c.models[0].reasoning_efforts.push(String::new())
            => "models.model-a.reasoning_efforts: empty effort";
        unknown_reasoning_effort: |c| c.models[0].reasoning_efforts.push("hgih".into())
            => "models.model-a.reasoning_efforts: unknown effort \"hgih\"";
        duplicate_reasoning_effort: |c| {
            c.models[0].reasoning_efforts = vec!["high".into(), "high".into()];
        }
            => "models.model-a.reasoning_efforts: \"high\" is used more than once";
        default_effort_not_listed: |c| {
            c.models[0].reasoning_efforts = vec!["high".into()];
            c.models[0].default_reasoning_effort = Some("max".into());
        }
            => "models.model-a.default_reasoning_effort: \"max\" is not in reasoning_efforts";
        duplicate_backend: |c| c.backends[1].id = "a1".into()
            => "backends: \"a1\" is used more than once";
        empty_backend_id: |c| c.backends[1].id = String::new()
            => "backends: empty id";
        reserved_backend_id: |c| c.backends[0].id = "openrouter:a".into()
            => "backends.openrouter:a: an id must not start with \"openrouter:\"";
        unknown_backend_model: |c| c.backends[0].model = "nope".into()
            => "backends.a1.model: unknown model \"nope\"";
        bad_backend_url: |c| c.backends[0].base_url = "10.0.0.1".into()
            => "backends.a1.base_url: relative URL without a base";
        wrong_backend_scheme: |c| c.backends[0].base_url = "ftp://host".into()
            => "backends.a1.base_url: must be an http or https URL";
        no_slots: |c| c.backends[0].slots = 0
            => "backends.a1.slots: must be at least 1";
        no_api: |c| c.backends[0].api.clear()
            => "backends.a1.api: needs at least one format";
        text_from_wan2gp: |c| c.backends[2].engine = crate::config::Engine::Wan2gp
            => "backends.b1.api: WanGP has no openai", "backends.b1.api: WanGP has no anthropic";
        wan2gp_among_comfyui_servers: |c| {
            for backend in &mut c.backends[..2] {
                backend.engine = crate::config::Engine::ComfyUi;
            }
            c.backends[0].engine = crate::config::Engine::Wan2gp;
            c.backends[0].api = vec![crate::config::Api::Images];
        }
            => "backends.a1.model: needs another model than that of ComfyUI servers";
        comfyui_as_format: |c| c.backends[0].api = vec![crate::config::Api::ComfyUi]
            => "backends.a1.api: comfyui is not a format, set engine: comfyui";
        workflows_of_another_engine: |c| {
            c.backends[0].workflows.videos = Some(serde_json::Map::new());
        }
            => "backends.a1.workflows: only for engine: comfyui";
        wrong_workflows: |c| {
            c.backends[0].engine = crate::config::Engine::ComfyUi;
            let node = serde_json::json!({"class_type": "KSampler", "inputs": {"steps": "{{steps}}"}});
            let workflows = &mut c.backends[0].workflows;
            workflows.generations = Some(std::iter::once(("3".to_owned(), node)).collect());
            workflows.videos = Some(serde_json::Map::new());
        }
            => "backends.a1.workflows: generations: {{steps}} needs a default, such as {{steps=1}}",
               "backends.a1.workflows: videos: not in the API format, use \"Export (API)\" in ComfyUI";
        relative_health_path: |c| c.backends[0].health_path = "health".into()
            => "backends.a1.health_path: must start with /";
        account_without_key: |c| c.openrouter.accounts[0].api_key = None
            => "openrouter.accounts.personal.api_key: missing";
        unknown_default_account: |c| c.openrouter.default_account = Some("nope".into())
            => "openrouter.default_account: unknown account \"nope\"";
        empty_embedding_model: |c| c.openrouter.embedding_model = Some(String::new())
            => "openrouter.embedding_model: must not be empty";
        unknown_key_account: |c| c.api_keys[0].openrouter_account = Some("nope".into())
            => "api_keys.laptop.openrouter_account: unknown account \"nope\"";
        bad_key_hash: |c| c.api_keys[0].key_sha256 = "abc".into()
            => "api_keys.laptop.key_sha256: must be 64 hex digits";
        everything_allowed: |c| c.comfyui.allowed_paths = vec!["/".into()]
            => "comfyui.allowed_paths: \"/\" must start with / and name a path";
        no_files: |c| c.files.max_file_mb = 0
            => "files.max_file_mb: must be at least 1";
        too_large_files: |c| c.files.max_file_mb = 513
            => "files.max_file_mb: must be at most 512";
        no_storage: |c| c.files.max_storage_mb = 0
            => "files.max_storage_mb: must be at least 1";
        no_chunks: |c| c.file_search.max_results = 0
            => "file_search.max_results: must be at least 1";
        too_many_chunks: |c| c.file_search.max_results = 51
            => "file_search.max_results: must be at most 50";
        no_file_searches: |c| c.file_search.max_searches = 0
            => "file_search.max_searches: must be at least 1";
        unnamed_model_for_files: |c| c.file_search.embedding_model = Some(String::new())
            => "file_search.embedding_model: must not be empty";
        sandbox_without_scheme: |c| c.code_interpreter.url = Some("10.0.0.5:80".into())
            => "code_interpreter.url: relative URL without a base";
        relative_socket: |c| c.code_interpreter.url = Some("unix:sandbox.sock".into())
            => "code_interpreter.url: the path after unix: must start with /";
        no_time_for_code: |c| c.code_interpreter.timeout_secs = 0
            => "code_interpreter.timeout_secs: must be at least 1";
        no_calls_of_code: |c| c.code_interpreter.max_calls = 0
            => "code_interpreter.max_calls: must be at least 1";
        no_memory_for_code: |c| c.code_interpreter.max_memory_mb = 100
            => "code_interpreter.max_memory_mb: must be at least 128";
        no_containers: |c| c.code_interpreter.max_containers = 0
            => "code_interpreter.max_containers: must be at least 1";
        no_storage_for_a_key: |c| c.api_keys[0].max_storage_mb = Some(0)
            => "api_keys.laptop.max_storage_mb: must be at least 1";
        zero_max_slots: |c| c.api_keys[0].max_slots = Some(0)
            => "api_keys.laptop.max_slots: must be at least 1";
        negative_expiry: |c| c.api_keys[0].expires_at = Some(-1)
            => "api_keys.laptop.expires_at: must be a time in Unix milliseconds";
    }

    #[test]
    fn a_disabled_model_may_share_names_with_an_enabled_one() {
        let swap = |c: &mut Config| {
            c.models[1].aliases = vec!["model-a".into()];
            c.models[0].aliases.push("model-b".into());
            c.models[1].enabled = false;
        };
        assert_eq!(problems(swap), Vec::<String>::new());
        let both = problems(|c| {
            swap(c);
            c.models[1].enabled = true;
        });
        assert_eq!(
            both,
            [
                "models: \"model-b\" names more than one enabled model",
                "models: \"model-a\" names more than one enabled model",
            ]
        );
    }

    #[test]
    fn an_expired_key_does_not_stop_the_server() {
        let found = problems(|c| c.api_keys[0].expires_at = Some(1));
        assert_eq!(found, Vec::<String>::new());
    }

    #[test]
    fn rejects_two_keys_with_one_hash() {
        let found = problems(|c| {
            let mut copy = c.api_keys[0].clone();
            copy.id = "other".into();
            copy.key_sha256.make_ascii_uppercase();
            c.api_keys.push(copy);
        });
        assert_eq!(found, ["api_keys.other.key_sha256: used by another key"]);
    }
}
