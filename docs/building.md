# Building

Linux and macOS are supported. You need Rust 1.94 or newer and a C and C++ compiler. `make tools` checks for them and downloads a missing Rust toolchain into `.bin`. `make test` also needs Python 3 with PyYAML (`python3 -c "import yaml"`), for the omp merge test.

| Command | |
|---|---|
| `make lint` | formatting check and clippy (all, pedantic, nursery) |
| `make test` | Rust and Python tests |
| `make fmt` | format the code |
| `make load-test` | load test against mock backends |
| `make coverage` | test coverage, needs `cargo-llvm-cov` |
| `make build`, `make release` | debug and release binary |
| `make run`, `make run-release` | build and start the server with `config.yaml` |
| `make run-dev` | the same with `config.example.yaml` and a development secret |
| `make docker` | build the image `llama-lb:dev`; it expects `/data/config.yaml` |
| `make clean`, `make distclean` | remove build output; `distclean` also removes `.bin` |

`RUST_LOG` sets the log level, for example `RUST_LOG=debug make run`.

`make lint` and `make test` must pass before every commit. CI runs both and builds the Docker image.

## Web UI

The UI in `ui/` is plain HTML, CSS and JavaScript modules, without a build step. A debug build reads the files from disk, so a reload of the page shows a change; a release build embeds them. `ui/vendor` has uPlot 1.6.32, unchanged from npm.

## Releases

Start the workflow **Release** on GitHub with a version such as `0.2.0`, or `0.2.0-rc.1` for a release candidate. It runs the checks, sets the version in `Cargo.toml`, tags it, builds the image for `linux/amd64` and `linux/arm64`, tries each on its own platform, and publishes them to `ghcr.io/vildibald/llama-lb`. Only full releases become `latest`.
