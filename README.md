# llama-lb

A slot-aware load balancer and API gateway for self-hosted LLM engines, written in Rust.

> Early development: requests are balanced over local backends, but there is no OpenRouter fallback and no admin UI yet. The plan and its progress are in [issue #1](https://github.com/vildibald/llama-lb/issues/1).

## Configuration

Copy [config.example.yaml](config.example.yaml) to `config.yaml`; `llama-lb config check` validates it. See [docs/configuration.md](docs/configuration.md).

How a backend is chosen is described in [docs/routing.md](docs/routing.md).

API keys and admin users are managed on the command line, see [docs/admin.md](docs/admin.md).

## Building

`make release && ./target/release/llama-lb serve`, or `make docker` for an image. See [docs/building.md](docs/building.md).

## License

MIT, see [LICENSE](LICENSE).
