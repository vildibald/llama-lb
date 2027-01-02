# Configuration

llama-lb reads one YAML file. Its path comes from `--config`, then `LLAMA_LB_CONFIG`, and defaults to `config.yaml`. [config.example.yaml](../config.example.yaml) shows every setting. Only `security.secret` has no default.

`llama-lb config check` validates the file, lists every problem, and prints the result with stored changes applied, defaults filled in and secrets masked.

## Changes in the admin UI and the CLI

Changes are stored in the database and applied on top of the file, field by field. Fields that were never changed keep following the file. An entry can also be added or deleted without touching the file.

- `SIGHUP` makes the server read the file again. Changes to `server`, `database`, `security` and `oidc` need a restart.
- The server notices changes made with the CLI within two seconds.
- A config with errors is never used. The previous one stays active and the errors are logged.
- Changing `security.secret` makes stored backend and OpenRouter keys unreadable, and llama-lb then refuses to start.

## Environment variables

`${NAME}` inside a string value is replaced with an environment variable. A missing variable stops the start, unless a default is given: `${NAME:-default}` applies when the variable is missing or empty. Numbers and booleans cannot come from variables.

## Settings

| Setting | Default | |
|---|---|---|
| `server.listen` | `0.0.0.0:8080` | |
| `server.public_base_path` | `/` | path the reverse proxy serves llama-lb under |
| `server.public_url` | none | address of llama-lb for clients, with the path, for the links of the [MCP server](mcp.md) and the [client setup scripts](install-clients.md) |
| `server.trusted_proxies` | none | networks whose `X-Forwarded-For` and `X-Forwarded-Proto` are believed; the latter decides whether the [client setup scripts](install-clients.md) may use `https` |
| `server.request_timeout_secs` | 600 | longest silence of a backend, before and between response bytes |
| `server.max_body_mb` | 32 | largest request body |
| `server.log_format` | `json` | or `pretty`; `RUST_LOG` sets the level |
| `database.path` | `/data/llama-lb.sqlite` | |
| `security.secret` | required | at least 32 random bytes as base64, `openssl rand -base64 32` |
| `security.jwt_ttl_hours` | 12 | length of a session in the web UI |
| `health.interval_secs` | 60 | time between checks of a healthy backend |
| `health.dead_interval_secs` | 10 | time between checks of a dead backend |
| `health.timeout_secs` | 5 | |
| `health.mark_dead_on_connect_error` | true | a failed connection takes the backend out of routing at once |
| `routing.max_attempts` | 3 | backends tried when connecting fails |
| `routing.queue_wait_ms` | 0 | wait for a free slot before going to OpenRouter |
| `routing.session_affinity` | true | keep the requests of a session on the same backend while it is up, see [routing.md](routing.md#sessions) |
| `routing.affinity_wait_ms` | 30000 | wait for a free slot on the session's own backend before going elsewhere |
| `routing.model_fallback` | true | use other local models when the requested one is full |
| `routing.openrouter_fallback` | true | use OpenRouter when no local slot is free |
| `retention.request_log_days` | 14 | also for the list of finished videos |
| `retention.responses_days` | 30 | terminal Responses, their conversations and items, and detached conversation items; active Responses never expire |
| `retention.stats_days` | 90 | per-minute performance and slot usage, and the up and down history of backends |
| `clients.main_model` | none | name of the model that the [client setup scripts](install-clients.md#main-model) make the default; without it, the first model the key may use |
| `web_search.url` | none | address of a SearXNG for the `web_search` tool of Responses, see [web-search.md](web-search.md); without it, there are no searches |
| `web_search.max_results` | 5 | results of one search that the model gets |
| `web_search.timeout_secs` | 10 | time for one search |
| `web_search.max_searches` | 10 | searches for one response |
| `files.max_file_mb` | 32 | largest [file](files.md) that can be uploaded, at most 512 |
| `files.max_storage_mb` | 1024 | space for the files of an API key, or of all keys of a standard user, unless they have a limit of their own |
| `file_search.embedding_model` | none | model to [search in files](file-search.md) by meaning; without it, only words are searched for |
| `file_search.query_prefix`, `file_search.document_prefix` | empty | what this model wants to have in front of questions and of texts |
| `file_search.max_results` | 8 | pieces of files that the model gets for one search, at most 50 |
| `file_search.max_searches` | 10 | searches in files for one response |
| `code_interpreter.url` | none | address of the sandbox for the [`code_interpreter` tool](code-interpreter.md), like `unix:/run/sandbox/sandbox.sock`; without it, no code runs |
| `code_interpreter.token` | none | the `SANDBOX_TOKEN` of the sandbox |
| `code_interpreter.timeout_secs` | 60 | time for one call |
| `code_interpreter.max_calls` | 20 | calls for one response |
| `code_interpreter.max_memory_mb` | 1024 | memory that a container may have |
| `code_interpreter.max_containers` | 4 | containers of one API key at once |
| `comfyui.allowed_paths` | none | more paths of ComfyUI servers that clients may use, see [media.md](media.md#comfyui-servers); only in the YAML file |
| `oidc.issuer` | none | address of an OpenID Connect provider for [single sign-on](oidc.md); without `oidc`, users log in with passwords only |
| `oidc.client_id`, `oidc.client_secret` | required | of the client at the provider |
| `oidc.name` | `Single sign-on` | text of the button on the login page |
| `oidc.admin_role`, `oidc.standard_role` | `llama-lb:admin`, `llama-lb:standard` | the roles at the provider that make a user an admin or a standard user |
| `oidc.token_clients` | none | ids of other clients at the provider, like llama-chat, that [may log their users in here](oidc.md#logging-in-from-llama-chat) |
| `oidc.rauthy_api_key` | none | `NAME$SECRET` of an API key of Rauthy, to move users there |

**Models** have a `name`, an optional `display_name`, optional `aliases`, an optional `fallback_order`, `input` and `output` as defaults for their backends (see [routing.md](routing.md#input-and-output)), and `enabled` (default `true`). For client setup scripts, see [install-clients.md](install-clients.md), optional are `context_window`, `max_output_tokens`, `reasoning_efforts` and `default_reasoning_effort` (which must be one of the efforts); `/v1/models` lists the efforts and the default too. A disabled model is not listed, cannot be requested and is no fallback. Names must all be different; names and aliases must be different among the enabled models. So a disabled model can wait with the names of an enabled one: disable the one, then enable the other. The `display_name`, like `Mistral 5 Nano`, is what people see in the web UI and in [opencode and omp](install-clients.md), instead of the name. Clients cannot request it; for that, add an alias. It can be changed at any time, and must differ from the names and display names of other models.

**Backends** need `id`, `model`, `base_url` and `slots`, the number of requests the engine runs at once. llama-lb must be the engine's only client, because it counts slots itself. Optional are `display_name`, `upstream_model`, `api` (default: `openai` and `anthropic`), `input` and `output` (see [routing.md](routing.md#input-and-output)), `api_key`, `health_path` (`/health`), `engine` (`strata`, `qengine`, `radiance`, `basalt`, `llamacpp`, `vllm`, `sglang`, `comfyui`, `wan2gp`, or `generic` for any other, which is the default) and `enabled`. The web UI shows the `display_name` instead of the `id`. It can be changed at any time, and must differ from the ids and display names of other backends; the API, the `x-llama-lb-target` header and the logs of the server keep the `id`. Add `responses` to `api` only for a backend that supports `POST /v1/responses` itself; for others with `openai`, llama-lb [makes responses of chats](responses.md#engines-without-it). A backend with an image or video model has `api: [images]` or `[videos]`, see [media.md](media.md). A ComfyUI server has `engine: comfyui` and no `api`; with `workflows`, it answers image and video requests too, see [media.md](media.md#openai-requests-on-comfyui). WanGP has `images` and `videos`, and serves ComfyUI's API too, see [wan2gp.md](wan2gp.md).

For [QEngine](https://github.com/bpx03/QEngine), set `base_url` to its root, for example `http://127.0.0.1:8080`, `upstream_model` to the ID in its `/v1/models`, and `slots` to the `max_num_seqs` listed there. It serves Chat Completions and Anthropic Messages, so leave `api` at its default; it has no Responses API, which llama-lb [emulates](responses.md#engines-without-it), and no `/v1/completions`, so llama-lb sends it no raw completions. It reads images only when started with `--vision 1` (Muse Glimmer does by default), so without that, set `input: [text]`. QEngine checks no API keys: keep it on a network that only llama-lb can reach.

For Strata, use the canonical Python server and set `base_url` to its root, for example `http://127.0.0.1:8080`; llama-lb appends the API paths. Set `upstream_model` to the Strata model ID or alias and `slots` to its effective concurrency. Strata supports lazy loading, so a successful `/health` response keeps the backend eligible even when `loaded` is false. Strata supports OpenAI Chat Completions, Anthropic Messages, and the Responses API at `/v1/responses`; add `responses` to the backend's `api` list to use its own instead of the [emulation](responses.md#engines-without-it). Raw `/v1/completions` is not a Strata endpoint and is excluded for Strata backends. Responses requests can fall back to OpenRouter; see [routing.md](routing.md). The gateway can emulate stateful Responses with its SQLite store; see [routing.md](routing.md).

For llama.cpp, vLLM and SGLang, set `base_url` to the server's root and `engine` to `llamacpp`, `vllm` or `sglang`. Set `slots` to the value of `--parallel` for llama.cpp, and to the number of requests you want at once for vLLM and SGLang. `upstream_model` is the name the server serves the model under. llama-lb asks llama.cpp for the progress of the prompt in OpenAI streams. A model that takes audio or video needs `input`, see [routing.md](routing.md#input-and-output).

<a id="embeddings"></a>**Embeddings** come from a backend with `embeddings` in its `api`, usually an engine of its own with a model for that purpose. `/v1/embeddings` takes a slot and is passed on as it is. A full or broken backend is never replaced by another model or OpenRouter, because vectors of different models cannot be compared; several backends of the same model share the load. If the requested model has no such backend, [OpenRouter](#embeddings-openrouter) makes them. For llama.cpp, start `llama-server` with `--embeddings`, and with an `--ubatch-size` as large as the longest text in tokens, because it refuses longer ones:

```yaml
models:
  - name: embeddinggemma-300m
backends:
  - id: embeddings
    model: embeddinggemma-300m
    base_url: http://10.0.0.25:8080
    engine: llamacpp
    api: [embeddings]
    slots: 4                       # the value of --parallel
```

**OpenRouter accounts** have an `id`, `api_key` and `default_model`. `openrouter.default_account` is used by API keys that name none.

<a id="embeddings-openrouter"></a>`openrouter.embedding_model` (default `baai/bge-m3`) makes the [embeddings](#embeddings) for models that have no backend with `embeddings`, not even a disabled one. API keys that may use all models also get them for names that llama-lb does not know, such as `text-embedding-3-small`; the answer names the model that was really used. As for chats, this needs `routing.openrouter_fallback` and the key's `openrouter_fallback`, which are both on by default, so **the texts are sent to OpenRouter and cost money** unless you turn one of them off or set `embedding_model: null`. The key's `openrouter_model` is not used for them. Stored vectors have to be made again when you change this model, or add a backend for a name that OpenRouter served before.

**MCP servers** (`mcp_servers`) have an `id` and a `url`, and optional `api_key`, `allowed_tools`, `timeout_secs` and `enabled`. Models can call their tools, see [mcp-servers.md](mcp-servers.md).

**API keys** need `id` and `key_sha256`. Optional are `name`, `models` (default `["*"]`), `openrouter_account`, `openrouter_model`, `openrouter_fallback`, `web_search` (default `false`, see [web-search.md](web-search.md)), `files` (default `false`, also for [vector stores](file-search.md)) and `max_storage_mb` (see [files.md](files.md)), `code_interpreter` (default `false`, see [code-interpreter.md](code-interpreter.md)), `mcp_servers` (ids of the servers it may use, default none, `["*"]` for all), `allow_model_fallback`, `enabled`, `max_slots`, `scopes` and `expires_at`. `max_slots` caps how many local slots the key may hold at once; unset means no limit. Requests over the limit wait like requests for a full backend, then fall through to OpenRouter or are refused.

`expires_at` is a time in Unix milliseconds from when on the key is refused with 401; unset means never. Requests that are already running are not cut off. `scopes` lists the routes the key may use, and other routes answer 403. The default `["*"]` allows all, an empty list none:

| Scope | Routes |
|---|---|
| `chat` | `/v1/chat/completions`, `/v1/completions`, `/v1/messages` and its `count_tokens` |
| `responses` | `/v1/responses`, `/v1/conversations` and, with `files: true`, `/v1/files` and `/v1/vector_stores`, with everything below them |
| `embeddings` | `/v1/embeddings` |
| `images` | `/v1/images/…` and `/v1/loras`; together with `responses` also the [`image_generation` tool](responses.md#image-generation) |
| `videos` | `/v1/videos…` and `/v1/loras` |
| `comfyui` | `/comfyui/{model}/…` |
| `mcp` | `/mcp`, with all its tools for pictures and videos; not needed for [other MCP servers](mcp-servers.md) |

`/v1/models`, `/usage/` and the install scripts work with every valid key. No scope opens the admin API, which takes no API keys.
