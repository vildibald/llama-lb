//! Setup scripts for opencode and omp, at `GET /install/{tool}`.
//!
//! Without a key the answer is a bootstrap: it reads the llama-lb key from the
//! local opencode and omp configurations, then fetches the personalized script
//! below with that key. With `Authorization: Bearer` or `x-api-key`, the answer
//! is the personalized script itself, which installs or updates the tool and
//! writes its configuration for the models the key may use.

mod bootstrap;
mod omp;
mod opencode;

use std::{net::SocketAddr, sync::Arc};

use axum::{
    extract::{ConnectInfo, Path, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};

use crate::{
    auth::limit::client_ip,
    config::{Model, Server},
    state::{App, Caller},
};

pub fn install(
    State(app): State<Arc<App>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: &HeaderMap,
    Path(tool): Path<String>,
) -> Response {
    if !matches!(tool.as_str(), "opencode" | "omp") {
        return StatusCode::NOT_FOUND.into_response();
    }
    let snapshot = app.live.snapshot();
    let Some(origin) = origin(&snapshot.config().server, headers, peer.ip()) else {
        return (
            StatusCode::BAD_REQUEST,
            "install scripts need HTTPS: set server.public_url to an https:// URL, or \
             mark the proxy in server.trusted_proxies and send X-Forwarded-Proto: https",
        )
            .into_response();
    };
    let Some(key) = presented_key(headers) else {
        return script(bootstrap::script(&tool, &origin));
    };
    let client = client_ip(peer, headers, &snapshot.config().server.trusted_proxies);
    if app.install_logins.is_blocked(client) {
        return (StatusCode::TOO_MANY_REQUESTS, "too many wrong API keys").into_response();
    }
    let Some(caller) = app.caller(&key) else {
        if !app.install_logins.try_attempt(client) {
            return (StatusCode::TOO_MANY_REQUESTS, "too many wrong API keys").into_response();
        }
        return StatusCode::UNAUTHORIZED.into_response();
    };
    // A success must not undo earlier failures: `succeeded()` would let anyone
    // with one valid key guess others without ever being blocked.
    let setup = Setup::for_caller(&caller, &format!("{origin}/v1"), &key);
    let text = match tool.as_str() {
        "opencode" => opencode::script(&setup),
        _ => omp::script(&setup),
    };
    script(text)
}

fn script(text: String) -> Response {
    (
        [
            (header::CONTENT_TYPE, "text/x-shellscript; charset=utf-8"),
            (header::CACHE_CONTROL, "no-store"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        ],
        text,
    )
        .into_response()
}

/// The key a client presented, in a header only. Never from the URL, where
/// proxies and shell history would keep it.
fn presented_key(headers: &HeaderMap) -> Option<String> {
    let bearer = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok()?.split_once(' '))
        .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("bearer"))
        .map(|(_, key)| key.trim().to_owned())
        .filter(|key| !key.is_empty());
    bearer.or_else(|| {
        headers
            .get("x-api-key")?
            .to_str()
            .ok()
            .map(str::to_owned)
            .filter(|key| !key.is_empty())
    })
}

/// Where clients reach this server, without a path below the base path.
/// With `public_url` that is it; else the host of the request, and `https`
/// only when a trusted proxy says so. The bootstrap sends local keys to this
/// address, so an untrusted `X-Forwarded-Proto` must not make it plain `http`
/// (or the other way round). A derived plain-`http` origin for a non-loopback
/// host is refused (`None`): the scripts would write the key into a client
/// configuration that then sends it in cleartext. An explicit `public_url`
/// is the operator's choice and is used as given.
fn origin(server: &Server, headers: &HeaderMap, peer: std::net::IpAddr) -> Option<String> {
    if let Some(url) = &server.public_url {
        return Some(url.trim_end_matches('/').to_owned());
    }
    let host = headers
        .get(header::HOST)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("localhost");
    // Canonicalize, like `client_ip`: a dual-stack listener reports an IPv4
    // proxy as `::ffff:127.0.0.1`, which must still match `127.0.0.1/32`.
    let trusted = server
        .trusted_proxies
        .iter()
        .any(|net| net.contains(&peer.to_canonical()));
    let scheme = if trusted
        && headers.get("x-forwarded-proto").is_some_and(|proto| {
            proto
                .to_str()
                .is_ok_and(|proto| proto.eq_ignore_ascii_case("https"))
        }) {
        "https"
    } else {
        "http"
    };
    // A loopback `Host` is only trusted for a direct local request. A proxy
    // that rewrites `Host` to the upstream address (e.g. 127.0.0.1:8080)
    // betrays itself with a forwarded header, so refuse plain `http` there
    // too; the operator should preserve `Host` and send `X-Forwarded-Proto`.
    let proxied = ["x-forwarded-for", "x-forwarded-host", "x-forwarded-proto"]
        .iter()
        .any(|name| headers.contains_key(*name));
    if scheme == "http" && (!is_loopback_host(host) || proxied) {
        return None;
    }
    // A trusted proxy may prove `https`, but a loopback `Host` still names
    // the client's own machine when the forwarded client is remote. A
    // loopback forwarded address (or none) is a direct local request.
    if is_loopback_host(host)
        && headers.get("x-forwarded-for").is_some_and(|value| {
            value.to_str().is_ok_and(|value| {
                !value
                    .split(',')
                    .next()
                    .and_then(|first| first.trim().parse::<std::net::IpAddr>().ok())
                    .is_some_and(|ip| ip.is_loopback())
            })
        })
    {
        return None;
    }
    Some(format!(
        "{scheme}://{host}{}",
        server.public_base_path.trim_end_matches('/')
    ))
}

/// Whether a `Host` header value names this machine: `localhost`, a
/// `.localhost` name, or a loopback address, with any port removed.
fn is_loopback_host(host: &str) -> bool {
    let host = host
        .strip_prefix('[')
        .and_then(|rest| rest.split(']').next())
        .unwrap_or(host);
    let host = match host.rsplit_once(':') {
        Some((name, port)) if !name.contains(':') && port.parse::<u16>().is_ok() => name,
        _ => host,
    };
    let host = host.strip_suffix('.').unwrap_or(host);
    host.eq_ignore_ascii_case("localhost")
        || host.to_ascii_lowercase().ends_with(".localhost")
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

/// What a personalized script writes, for one key.
pub struct Setup {
    /// The API base, with `/v1` at the end.
    pub base_url: String,
    /// The key as presented, to be written into the tool's configuration.
    pub api_key: String,
    /// Enabled models the key may use, in configuration order.
    pub models: Vec<SetupModel>,
    /// The configured main model, which the key may not be allowed to use.
    pub main_model: Option<String>,
}

impl Setup {
    fn for_caller(caller: &Caller, base_url: &str, api_key: &str) -> Self {
        let models = caller
            .snapshot
            .enabled_models()
            .filter(|model| {
                caller.key.allows(&model.name)
                    && !crate::proxy::comfyui::is_pool(&caller.snapshot, model)
                    && has_chat_backend(&caller.snapshot, model)
            })
            .map(|model| SetupModel::new(&caller.snapshot, model))
            .collect();
        Self {
            base_url: base_url.to_owned(),
            api_key: api_key.to_owned(),
            models,
            main_model: caller.snapshot.config().clients.main_model.clone(),
        }
    }

    /// The model setup scripts choose by default: the main model, or else the first one.
    pub fn default_model(&self) -> Option<&SetupModel> {
        self.usable_main_model().or_else(|| self.models.first())
    }

    /// Whether the scripts replace a default that is another model of llama-lb. Only for a main
    /// model: the first model of the list is no reason to undo what the user chose.
    pub fn replaces_default(&self) -> bool {
        self.usable_main_model().is_some()
    }

    fn usable_main_model(&self) -> Option<&SetupModel> {
        let name = self.main_model.as_ref()?;
        self.models.iter().find(|model| model.name == *name)
    }
}

/// One model, as a setup script writes it.
pub struct SetupModel {
    pub name: String,
    /// What the tool shows: the display name, or else the name.
    pub label: String,
    pub input: Vec<&'static str>,
    pub output: Vec<&'static str>,
    pub context_window: Option<u32>,
    pub max_output_tokens: Option<u32>,
    pub efforts: Vec<String>,
    pub default_effort: Option<String>,
}

impl SetupModel {
    fn new(snapshot: &crate::live::Snapshot, model: &Model) -> Self {
        // What the enabled backends of the model take and make together, like
        // `GET /v1/models` reports; the model's own tags only fill in for
        // backends without their own.
        let config = snapshot.config();
        let mut input = std::collections::BTreeSet::new();
        let mut output = std::collections::BTreeSet::new();
        for (backend, _) in snapshot.backends() {
            if backend.enabled && backend.model == model.name {
                input.extend(config.inputs(backend));
                output.extend(config.outputs(backend));
            }
        }
        let modalities = |tags: &std::collections::BTreeSet<crate::config::Modality>| {
            if tags.is_empty() {
                vec!["text"]
            } else {
                tags.iter().map(|tag| tag.as_str()).collect()
            }
        };
        let default_effort = model
            .default_reasoning_effort
            .clone()
            .or_else(|| model.reasoning_efforts.first().cloned());
        Self {
            name: model.name.clone(),
            label: model.display_name.as_ref().unwrap_or(&model.name).clone(),
            input: modalities(&input),
            output: modalities(&output),
            context_window: model.context_window,
            max_output_tokens: model.max_output_tokens,
            efforts: model.reasoning_efforts.clone(),
            default_effort,
        }
    }
}

/// Whether an enabled backend of the model serves the OpenAI chat format,
/// which both tools are configured for. Image and video models, and models
/// only reachable over another API, are not written as chat models, and not
/// chosen as the default.
fn has_chat_backend(snapshot: &crate::live::Snapshot, model: &Model) -> bool {
    use crate::config::Api;
    snapshot.backends().any(|(backend, _)| {
        backend.enabled
            && backend.model == model.name
            && backend.formats().any(|api| api == Api::OpenAi)
    })
}

impl SetupModel {
    /// The default effort, as opencode spells it: `minimal` and `none` are
    /// distinct levels there, so the configured value passes through.
    pub fn opencode_default(&self) -> Option<String> {
        self.default_effort.clone()
    }
}

/// A value as a single-quoted shell word, safe to embed in a script.
pub fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// Shell code (POSIX) that finds Homebrew on macOS, or stops the script without it.
/// It sets `BREW` there, empty elsewhere, and defines `brew_run` and `warn_other_copy`.
fn homebrew(tool: &str) -> String {
    HOMEBREW.replace("@TOOL@", tool)
}

const HOMEBREW: &str = r#"# On macOS the tool comes from Homebrew only.
BREW=""
other_copy=""
if [ "$(uname -s)" = Darwin ]; then
  # A shell without the Homebrew setup does not have brew in its PATH.
  for candidate in brew /opt/homebrew/bin/brew /usr/local/bin/brew; do
    if command -v "$candidate" >/dev/null 2>&1; then
      BREW=$candidate
      break
    fi
  done
  if [ -z "$BREW" ]; then
    echo "llama-lb: Homebrew is required to install @TOOL@ on macOS, but brew was not found." >&2
    echo "llama-lb: install it from https://brew.sh and run this again." >&2
    exit 1
  fi
  brew_bin="$("$BREW" --prefix)/bin"
  other_copy=$(command -v @TOOL@ || true)
  [ "$other_copy" != "$brew_bin/@TOOL@" ] || other_copy=""
  export PATH="$brew_bin:$PATH"
fi
# Not with the umask of this script: other users may share the Homebrew prefix.
brew_run() {
  (umask 022 && "$BREW" "$@") </dev/null
}
warn_other_copy() {
  if [ -n "$other_copy" ]; then
    echo "llama-lb: warning: another @TOOL@ at $other_copy may hide the one from Homebrew; consider removing it" >&2
  fi
}"#;

#[cfg(test)]
mod testing {
    use std::{os::unix::fs::PermissionsExt, path::Path, process::Output};

    /// A home directory and stubs that make a script believe it runs on macOS.
    /// Any use of curl, so of an upstream installer, fails.
    pub struct Mac(tempfile::TempDir);

    impl Mac {
        pub fn new() -> Self {
            let mac = Self(tempfile::tempdir().unwrap());
            std::fs::create_dir(mac.0.path().join("bin")).unwrap();
            mac.stub("uname", "#!/bin/sh\necho Darwin\n");
            mac.stub("curl", "#!/bin/sh\nexit 1\n");
            mac
        }

        pub fn stub(&self, name: &str, text: &str) {
            let path = self.0.path().join("bin").join(name);
            std::fs::write(&path, text).unwrap();
            std::fs::set_permissions(&path, PermissionsExt::from_mode(0o755)).unwrap();
        }

        pub fn read(&self, path: &str) -> String {
            std::fs::read_to_string(self.0.path().join(path)).unwrap()
        }

        pub fn run(&self, shell: &str, script: &str) -> Output {
            let home = self.0.path();
            let path = home.join("install.sh");
            std::fs::write(&path, script).unwrap();
            std::process::Command::new(shell)
                .arg(&path)
                .env("HOME", home)
                .env_remove("XDG_CONFIG_HOME")
                .env_remove("PI_CODING_AGENT_DIR")
                .env("PATH", format!("{}/bin:/usr/bin:/bin", home.display()))
                .stdin(std::process::Stdio::null())
                .output()
                .unwrap()
        }

        /// The script stops with an error and writes no configuration.
        pub fn refuses_without_brew(&self, shell: &str, script: &str) {
            // The scripts also look there, so a Mac with Homebrew cannot test this.
            if ["/opt/homebrew/bin/brew", "/usr/local/bin/brew"]
                .iter()
                .any(|brew| Path::new(brew).exists())
            {
                return;
            }
            let output = self.run(shell, script);
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert_eq!(output.status.code(), Some(1), "{stderr}");
            assert!(stderr.contains("Homebrew is required"), "{stderr}");
            assert!(!self.0.path().join(".config").exists());
            assert!(!self.0.path().join(".omp").exists());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn origin_prefers_the_public_url() {
        let server = Server {
            public_url: Some("https://ai.example/llm/".into()),
            ..Server::default()
        };
        assert_eq!(
            origin(&server, &HeaderMap::new(), "127.0.0.1".parse().unwrap()),
            Some("https://ai.example/llm".to_owned())
        );
    }

    #[test]
    fn origin_falls_back_to_the_request_and_base_path() {
        let mut server = Server {
            public_base_path: "/llm/".into(),
            ..Server::default()
        };
        let mut headers = HeaderMap::new();
        headers.insert(header::HOST, "example.test:8080".parse().unwrap());
        let peer: std::net::IpAddr = "127.0.0.1".parse().unwrap();
        // A derived plain-http origin for a non-loopback host is refused:
        // the scripts would send the key in cleartext.
        assert_eq!(origin(&server, &headers, peer), None);
        // An untrusted peer cannot claim https.
        headers.insert("x-forwarded-proto", "https".parse().unwrap());
        assert_eq!(origin(&server, &headers, peer), None);
        server.trusted_proxies = vec!["127.0.0.1/32".parse().unwrap()];
        assert_eq!(
            origin(&server, &headers, peer),
            Some("https://example.test:8080/llm".to_owned())
        );
        server.public_base_path = "/".into();
        assert_eq!(
            origin(&server, &headers, peer),
            Some("https://example.test:8080".to_owned())
        );
    }

    #[test]
    fn origin_allows_plain_http_only_for_loopback_hosts() {
        let server = Server::default();
        let peer: std::net::IpAddr = "127.0.0.1".parse().unwrap();
        for host in ["localhost:8080", "127.0.0.1", "[::1]:8080", "app.localhost"] {
            let mut headers = HeaderMap::new();
            headers.insert(header::HOST, host.parse().unwrap());
            assert!(
                origin(&server, &headers, peer).is_some_and(|origin| origin.starts_with("http://")),
                "{host}"
            );
        }
        for host in ["192.168.1.10:8080", "example.test"] {
            let mut headers = HeaderMap::new();
            headers.insert(header::HOST, host.parse().unwrap());
            assert_eq!(origin(&server, &headers, peer), None, "{host}");
        }
        // A proxy that rewrites Host to the upstream loopback address is
        // refused over plain http: any forwarded header betrays it.
        for forwarded in ["x-forwarded-for", "x-forwarded-host", "x-forwarded-proto"] {
            let mut headers = HeaderMap::new();
            headers.insert(header::HOST, "127.0.0.1:8080".parse().unwrap());
            headers.insert(forwarded, "203.0.113.9".parse().unwrap());
            assert_eq!(origin(&server, &headers, peer), None, "{forwarded}");
        }
        // The same proxy with a trusted https signal is fine.
        let server = Server {
            trusted_proxies: vec!["127.0.0.1/32".parse().unwrap()],
            ..Server::default()
        };
        let mut headers = HeaderMap::new();
        headers.insert(header::HOST, "127.0.0.1:8080".parse().unwrap());
        headers.insert("x-forwarded-proto", "https".parse().unwrap());
        assert_eq!(
            origin(&server, &headers, peer),
            Some("https://127.0.0.1:8080".to_owned())
        );
        // But a loopback Host for a remote forwarded client is refused,
        // even over https: the address would be the client's own machine.
        headers.insert("x-forwarded-for", "203.0.113.9".parse().unwrap());
        assert_eq!(origin(&server, &headers, peer), None);
    }

    #[test]
    fn presented_key_reads_bearer_then_x_api_key() {
        let mut headers = HeaderMap::new();
        assert_eq!(presented_key(&headers), None);
        headers.insert("x-api-key", "from-header".parse().unwrap());
        assert_eq!(presented_key(&headers).as_deref(), Some("from-header"));
        headers.insert(
            header::AUTHORIZATION,
            "Bearer  from-bearer ".parse().unwrap(),
        );
        assert_eq!(presented_key(&headers).as_deref(), Some("from-bearer"));
        headers.insert(header::AUTHORIZATION, "Basic abc".parse().unwrap());
        assert_eq!(presented_key(&headers).as_deref(), Some("from-header"));
        // An empty Bearer value does not shadow a valid x-api-key.
        headers.insert(header::AUTHORIZATION, "Bearer ".parse().unwrap());
        assert_eq!(presented_key(&headers).as_deref(), Some("from-header"));
        // An empty x-api-key alone is no key at all.
        let mut bare = HeaderMap::new();
        bare.insert("x-api-key", "".parse().unwrap());
        assert_eq!(presented_key(&bare), None);
    }

    #[test]
    fn shell_quote_escapes_single_quotes() {
        assert_eq!(shell_quote("llb_abc"), "'llb_abc'");
        assert_eq!(shell_quote("a'b"), r"'a'\''b'");
    }

    #[test]
    fn every_generated_script_parses() {
        // A populated setup, so the merge and fallback branches are checked,
        // not just the empty-model shape.
        let setup = Setup {
            base_url: "https://ai.example/v1".into(),
            api_key: "llb_test".into(),
            models: vec![SetupModel {
                name: "model-a".into(),
                label: "Model \"A\"".into(),
                input: vec!["text", "image"],
                output: vec!["text"],
                context_window: Some(393_216),
                max_output_tokens: Some(131_072),
                efforts: vec!["none".into(), "low".into(), "xhigh".into()],
                default_effort: Some("xhigh".into()),
            }],
            main_model: Some("model-a".into()),
        };
        let dir = tempfile::tempdir().unwrap();
        for (shell, text) in [
            ("sh", bootstrap::script("opencode", "https://ai.example")),
            ("sh", bootstrap::script("omp", "https://ai.example")),
            ("bash", opencode::script(&setup)),
            ("sh", omp::script(&setup)),
        ] {
            let path = dir.path().join(format!("{shell}.sh"));
            std::fs::write(&path, text).unwrap();
            let output = std::process::Command::new(shell)
                .arg("-n")
                .arg(&path)
                .output()
                .expect("sh and bash are present");
            assert!(
                output.status.success(),
                "{shell} rejected {path:?}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }

    #[tokio::test]
    async fn without_a_key_the_bootstrap_is_served() {
        let server = crate::testing::TestServer::start(|_| {}).await;
        let response = server
            .http
            .get(server.url("/install/opencode"))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        assert_eq!(
            response.headers()["content-type"],
            "text/x-shellscript; charset=utf-8"
        );
        let text = response.text().await.unwrap();
        assert!(text.contains("ORIGIN='http://127.0.0.1:"), "{text}");
        // The bootstrap knows no model and no key.
        assert!(!text.contains("model-a"), "{text}");
    }

    #[tokio::test]
    async fn with_a_key_the_personalized_script_is_served() {
        let server = crate::testing::TestServer::start(|_| {}).await;
        let response = server.get("/install/omp").await;
        assert_eq!(response.status(), 200);
        let text = response.text().await.unwrap();
        assert!(text.contains("apiKey: \"test\""), "{text}");
        assert!(text.contains("id: \"model-a\""), "{text}");
        assert!(text.contains("id: \"model-b\""), "{text}");
    }

    #[tokio::test]
    async fn only_models_the_key_may_use_are_written() {
        let server = crate::testing::TestServer::start(|c| {
            c.api_keys[0].models = vec!["model-a".into()];
            c.models[0].context_window = Some(393_216);
            c.models[0].reasoning_efforts = vec!["low".into(), "high".into()];
            c.models[0].default_reasoning_effort = Some("high".into());
        })
        .await;
        let omp = server.get("/install/omp").await.text().await.unwrap();
        assert!(omp.contains("id: \"model-a\""), "{omp}");
        assert!(omp.contains("contextWindow: 393216"), "{omp}");
        assert!(omp.contains("efforts: [\"low\", \"high\"]"), "{omp}");
        assert!(!omp.contains("model-b"), "{omp}");
        let opencode = server.get("/install/opencode").await.text().await.unwrap();
        assert!(opencode.contains("\"model-a\""), "{opencode}");
        assert!(!opencode.contains("model-b"), "{opencode}");
    }

    #[tokio::test]
    async fn the_main_model_is_the_default_if_the_key_may_use_it() {
        type Edit = fn(&mut crate::config::Config);
        let cases: [(Edit, &str); 4] = [
            (|_| {}, "model-a"),
            (|c| c.clients.main_model = Some("model-b".into()), "model-b"),
            (
                |c| {
                    c.clients.main_model = Some("model-b".into());
                    c.models[1].enabled = false;
                },
                "model-a",
            ),
            (
                |c| {
                    c.clients.main_model = Some("model-b".into());
                    c.api_keys[0].models = vec!["model-a".into()];
                },
                "model-a",
            ),
        ];
        for (edit, expected) in cases {
            let server = crate::testing::TestServer::start(edit).await;
            let omp = server.get("/install/omp").await.text().await.unwrap();
            let role = format!("default: \"llama-lb/{expected}\"");
            assert!(omp.contains(&role), "{omp}");
            let opencode = server.get("/install/opencode").await.text().await.unwrap();
            let model = format!("\"model\": \"llama-lb/{expected}\"");
            assert!(opencode.contains(&model), "{opencode}");
            let replace = if expected == "model-b" {
                "True"
            } else {
                "False"
            };
            for script in [omp, opencode] {
                assert!(
                    script.contains(&format!("replace = {replace}\n")),
                    "{script}"
                );
            }
        }
    }

    #[tokio::test]
    async fn a_disabled_model_is_not_written_even_when_the_key_allows_it() {
        let server = crate::testing::TestServer::start(|c| {
            c.models[1].enabled = false;
        })
        .await;
        let omp = server.get("/install/omp").await.text().await.unwrap();
        assert!(omp.contains("id: \"model-a\""), "{omp}");
        assert!(!omp.contains("model-b"), "{omp}");
    }

    #[tokio::test]
    async fn install_scripts_carry_the_base_path_kept_or_stripped() {
        let server = crate::testing::TestServer::start(|c| {
            c.server.public_base_path = "/llm".into();
        })
        .await;
        // The nested route, and the same route at the root (the proxy
        // stripped the path): both must point clients at /llm.
        for path in ["/install/opencode", "/llm/install/opencode"] {
            let response = server.http.get(server.url(path)).send().await.unwrap();
            assert_eq!(response.status(), 200, "{path}");
            let text = response.text().await.unwrap();
            let origin = text
                .lines()
                .find(|line| line.starts_with("ORIGIN="))
                .unwrap_or_default();
            assert!(origin.starts_with("ORIGIN='http://127.0.0.1:"), "{origin}");
            assert!(origin.ends_with("/llm'"), "{origin}");
        }
    }

    #[tokio::test]
    async fn a_plain_http_non_loopback_host_is_refused() {
        let server = crate::testing::TestServer::start(|_| {}).await;
        let response = server
            .http
            .get(server.url("/install/opencode"))
            .header(header::HOST, "example.test")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 400);
        assert!(response.text().await.unwrap().contains("HTTPS"));
    }

    #[tokio::test]
    async fn a_key_for_no_models_gets_an_empty_setup() {
        let server = crate::testing::TestServer::start(|c| {
            c.api_keys[0].models = vec!["no-such-model".into()];
        })
        .await;
        let omp = server.get("/install/omp").await.text().await.unwrap();
        assert!(omp.contains("    models: []"), "{omp}");
        let opencode = server.get("/install/opencode").await.text().await.unwrap();
        assert!(!opencode.contains("\"model\": null"), "{opencode}");
    }

    #[tokio::test]
    async fn wrong_keys_are_blocked_and_a_good_key_does_not_undo_them() {
        let server = crate::testing::TestServer::start(|_| {}).await;
        for _ in 0..4 {
            let bad = server
                .http
                .get(server.url("/install/opencode"))
                .bearer_auth("wrong")
                .send()
                .await
                .unwrap();
            assert_eq!(bad.status(), 401);
        }
        // A good key works, but must not forgive the failures before it.
        assert_eq!(server.get("/install/opencode").await.status(), 200);
        let bad = server
            .http
            .get(server.url("/install/opencode"))
            .bearer_auth("wrong")
            .send()
            .await
            .unwrap();
        assert_eq!(bad.status(), 401);
        let blocked = server
            .http
            .get(server.url("/install/opencode"))
            .bearer_auth("wrong")
            .send()
            .await
            .unwrap();
        assert_eq!(blocked.status(), 429);
    }

    #[tokio::test]
    async fn x_api_key_counts_too_and_wrong_keys_are_refused() {
        let server = crate::testing::TestServer::start(|_| {}).await;
        let ok = server
            .http
            .get(server.url("/install/opencode"))
            .header("x-api-key", crate::testing::KEY)
            .send()
            .await
            .unwrap();
        assert_eq!(ok.status(), 200);
        let bad = server
            .http
            .get(server.url("/install/opencode"))
            .bearer_auth("wrong")
            .send()
            .await
            .unwrap();
        assert_eq!(bad.status(), 401);
        assert_eq!(server.get("/install/nope").await.status(), 404);
    }
}
