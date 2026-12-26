# Building

Linux and macOS are supported. You need Rust 1.94 or newer and a C and C++ compiler. `make tools` checks for them and downloads a missing Rust toolchain into `.bin`. `make generate` and `make lint` need Python 3, and `make test` also PyYAML (`python3 -c "import yaml"`), for the omp merge test.

| Command | |
|---|---|
| `make generate` | Rust stubs of the API from `openapi/openapi.json` |
| `make lint` | check that the stubs are up to date, formatting check and clippy (all, pedantic, nursery) |
| `make test` | Rust and Python tests |
| `make fmt` | format the code |
| `make load-test` | load test against mock backends |
| `make test-e2e` | test with the real WanGP, see [below](#wangp) |
| `make coverage` | test coverage, needs `cargo-llvm-cov` |
| `make build`, `make release` | debug and release binary |
| `make run`, `make run-release` | build and start the server with `config.yaml` |
| `make run-dev` | the same with `config.example.yaml` and a development secret |
| `make docker` | build the image `llama-lb:dev`; it expects `/data/config.yaml` |
| `make clean`, `make distclean` | remove build output; `distclean` also removes `.bin` |

`RUST_LOG` sets the log level, for example `RUST_LOG=debug make run`.

`make lint` and `make test` must pass before every commit. CI runs both and builds the Docker image.

## API

`openapi/openapi.json` is the source of the routes. `make generate` turns it into `src/api/generated.rs`, which is committed and never edited by hand:

- a trait per tag, with a method per operation, named after its `operationId`. Operations with `security: []` are in a trait of their own, such as `AccountPublic`, so their routes stay outside of the login.
- types for query parameters, and for the JSON bodies and answers of the admin API
- a function per trait that builds the router

To add an endpoint:

1. Describe it in `openapi/openapi.json`, with an `operationId` in camelCase and one tag.
2. Run `make generate`. The code no longer compiles, because the operation is not implemented.
3. Write the handler, and call it from the implementation of the trait for `Server`: in `src/proxy/api.rs`, `src/admin_api/api.rs`, `src/usage_page.rs` or `src/openapi.rs`.

Answers of the admin API are typed, with the status and, if documented, headers. The schema has to list in `required` which fields are always there; the others are left out when they are `None`, and a field that can be null has to be required. Some operations are only described roughly so far. They are listed in `UNTYPED_RESPONSES` and return any `Response`; to type one, complete its schema and remove it from the list.

Answers of the client API are not typed, because most come from a backend. Bodies of the client API are passed on unread, because backends get them unchanged. The lists at the top of `scripts/generate_api.py` name these exceptions, and schemas that map to a type written by hand.

Outside of the document are the pages of the web UI, `/docs` without the slash and the files of Swagger UI, which are not an API; methods other than GET and POST for custom nodes of ComfyUI, which depend on the node; and the copies of all routes below `server.public_base_path`. `info.description` in the document tells its readers so. Add every other route that is left out there, with the reason.

## WanGP

`make test-e2e` starts the real [WanGP](wan2gp.md) with the plugin in a container, and sends it requests through llama-lb. It is not part of `make test` or CI. It needs Docker, but no GPU: `e2e/wan2gp/cpu_device.py` redirects what WanGP does on a GPU to the CPU, so the kernels for GPUs and the offloading from them are not tested. The pictures only have to be pictures, because more steps would take too long.

The first run builds an image of about 5 GB and downloads about 18 GB of models. After that, it takes about 10 minutes on a laptop with 8 cores, and up to 10 GB of memory.

- WanGP, its plugin with Stable Diffusion 1.4 and two LoRAs are pinned in `e2e/wan2gp/Dockerfile`. Update the commit there and in the [README of the plugin](../integrations/wan2gp/README.md) together.
- None of WanGP's small models can start from a picture. `e2e/wan2gp/finetunes` lets Wan 2.1 1.3B do it, in the way WanGP itself does for Wan 2.1 14B.
- The models stay in the Docker volume `llama-lb-e2e-wan2gp`. `docker volume rm llama-lb-e2e-wan2gp` deletes them.
- Do not publish the image: WanGP has a licence of its own.

## Web UI

The UI in `ui/` is plain HTML, CSS and JavaScript modules, without a build step. A debug build reads the files from disk, so a reload of the page shows a change; a release build embeds them. `ui/vendor` has uPlot 1.6.32, unchanged from npm.

## Releases

Start the workflow **Release** on GitHub with a version such as `0.2.0`, or `0.2.0-rc.1` for a release candidate. It runs the checks, sets the version in `Cargo.toml`, tags it, builds the image for `linux/amd64` and `linux/arm64`, tries each on its own platform, and publishes them to `ghcr.io/vildibald/llama-lb`. Only full releases become `latest`.
