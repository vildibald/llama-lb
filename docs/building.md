# Building

Linux and macOS are supported. You need Rust 1.85 or newer and a C compiler. `make tools` checks for both and downloads a missing Rust toolchain into `.bin`.

| Command | |
|---|---|
| `make lint` | formatting check and clippy (all, pedantic, nursery) |
| `make test` | tests |
| `make fmt` | format the code |
| `make coverage` | test coverage, needs `cargo-llvm-cov` |
| `make build`, `make release` | debug and release binary |
| `make run`, `make run-release` | build and start the server on port 8080 |
| `make docker` | build the image `llama-lb:dev` |
| `make clean`, `make distclean` | remove build output; `distclean` also removes `.bin` |

`RUST_LOG` sets the log level, for example `RUST_LOG=debug make run`.

`make lint` and `make test` must pass before every commit. CI runs both and builds the Docker image.
