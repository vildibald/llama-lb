# llama-lb

A slot-aware load balancer and API gateway for self-hosted LLM engines, written in Rust. It sends every request to a backend with a free slot, and to another model or to OpenRouter when there is none.

## Features

- OpenAI, Anthropic, and Responses API, with streaming
- Exact slot counting, least loaded backend first
- Session affinity, so that prompt caches are used again
- Fallback to other local models and to OpenRouter
- Health checks and retries
- API keys with allowed models and their own OpenRouter account
- Prefill speed, generation speed and time to first token of every request
- Slot usage per API key, live and over time
- Web UI for admins, and for users who issue their own API keys
- One binary, one YAML file, one SQLite database

## Install

With Docker, see [docs/deployment.md](docs/deployment.md):

```sh
docker pull ghcr.io/vildibald/llama-lb:latest
```

Or from source with `make release`, see [docs/building.md](docs/building.md).

## Documentation

- [Deployment](docs/deployment.md): Docker Compose, reverse proxy, operation
- [Configuration](docs/configuration.md): every setting
- [Routing](docs/routing.md): how a backend is chosen
- [Responses API](docs/responses.md): stateful Responses and Conversations, and [MCP servers as tools](docs/mcp-servers.md)
- [Web search](docs/web-search.md): the `web_search` tool of Responses through SearXNG
- [Files](docs/files.md): uploads, and PDF, Word and other files in messages
- [File search](docs/file-search.md): vector stores, and the `file_search` tool of Responses
- [Code interpreter](docs/code-interpreter.md): Python in a sandbox, for the `code_interpreter` tool of Responses
- [Images and videos](docs/media.md): media generation, and ComfyUI as a client and as a backend
- [WanGP](docs/wan2gp.md): WanGP as a backend for images, videos and ComfyUI workflows
- [MCP server](docs/mcp.md): images and videos for Claude Code and other agents
- [Administration](docs/admin.md): admin UI, usage page, command line, admin API and its Swagger UI
- [Installing opencode and omp](docs/install-clients.md): one-command client setup from an API key
- [Single sign-on](docs/oidc.md): optional login with OpenID Connect, and moving users there
- [Building](docs/building.md): build, test and release

## License

MIT, see [LICENSE](LICENSE).
