# llama-lb

A slot-aware load balancer and API gateway for self-hosted LLM engines, written in Rust.

> Early development: the server only answers `/healthz` so far. The plan and its progress are in [issue #1](https://github.com/vildibald/llama-lb/issues/1).

## Building

`make release && ./target/release/llama-lb serve`, or `make docker` for an image. See [docs/building.md](docs/building.md).

## License

MIT, see [LICENSE](LICENSE).
