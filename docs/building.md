# Building

Linux and macOS are supported. You need Rust 1.94 or newer, a C and C++ compiler and, for the web UI, Node 24 or newer with npm. `make tools` checks for them and downloads a missing Rust toolchain into `.bin`. The make targets build the web UI before the server, which embeds it; a plain `cargo build` needs `make web` first. `make generate` and `make lint` need Python 3, and `make test` also PyYAML (`python3 -c "import yaml"`), for the omp merge test.

| Command | |
|---|---|
| `make generate` | Rust stubs of the API from `openapi/openapi.json` |
| `make web` | build the web UI into `ui/dist` |
| `make lint` | check that the stubs are up to date, type check of the web UI, formatting checks and clippy (all, pedantic, nursery) |
| `make test` | Rust, TypeScript and Python tests |
| `make test-e2e-ui` | the web UI in a real browser, see [below](#web-ui) |
| `make fmt` | format the code |
| `make load-test` | load test against mock backends |
| `make test-e2e` | tests with real engines, see [below](#tests-with-real-engines) |
| `make test-sandbox` | builds the [sandbox](code-interpreter.md) for code of models and tries to break out of it |
| `make coverage` | test coverage, needs `cargo-llvm-cov` |
| `make build`, `make release` | debug and release binary |
| `make run`, `make run-release` | build and start the server with `config.yaml` |
| `make run-dev` | the same with `config.example.yaml` and a development secret |
| `make docker` | build the image `llama-lb:dev`; it expects `/data/config.yaml` |
| `make clean`, `make distclean` | remove build output; `distclean` also removes `.bin` |

`RUST_LOG` sets the log level, for example `RUST_LOG=debug make run`.

`make lint` and `make test` must pass before every commit. CI runs both and `make test-e2e-ui`, builds the Docker image (with thin LTO, which is faster than the fat LTO of releases) and runs `make test-sandbox`. The latter needs Docker and the AppArmor profile from [code-interpreter.md](code-interpreter.md#setting-up-the-sandbox), or another one that allows user namespaces and mounts, in `SANDBOX_APPARMOR`.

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

## Tests with real engines

`make test-e2e` starts real engines in containers, one after the other, and sends them requests through llama-lb. It is not part of `make test` or CI. It needs Docker, but no GPU. `make test-e2e-llamacpp`, `test-e2e-radiance`, `test-e2e-basalt`, `test-e2e-strata`, `test-e2e-qengine`, `test-e2e-comfyui` and `test-e2e-wan2gp` run only one of the tests.

### llama.cpp

`make test-e2e-llamacpp` tests the text APIs with `llama-server` and Gemma 4 E2B: whole and streamed answers, a tool call, the progress of the prompt, the numbers in the request log, waiting for a slot, clients that leave, and a wrong key of the backend. It asks for responses twice: from llama.cpp's own Responses API, and made of chats. It also searches in files, searches the web, with a stand-in for SearXNG, runs code, with a stand-in for the sandbox, calls a tool of a stand-in for an MCP server, with and without an approval, asks for a screenshot and types with the computer tool, and makes and edits a picture, with a stand-in for the image model. A second `llama-server` makes [embeddings](configuration.md#embeddings) with EmbeddingGemma 300M, also to search in files by meaning. The model may word its answers differently after an update, so the test only looks for single words in them.

The first run downloads about 3 GB. After that, it takes about a minute on a laptop with 8 cores, and up to 4 GB of memory.

- llama.cpp and the models are pinned in `e2e/llamacpp/Dockerfile`.
- The models are in the image `llama-lb-e2e-llamacpp`. `docker rmi llama-lb-e2e-llamacpp` and `docker builder prune` delete it; the latter also deletes the build cache of other images.
- llama.cpp has no `/v1/responses/compact`, so that is not tested. Pictures as input and audio are not tested either.

### Radiance

`make test-e2e-radiance` tests the text APIs in the same way with Radiance on its CPU kernels and Qwen3.5 0.8B, and [images](media.md) with Real-ESRGAN, which makes a picture larger.

The first run downloads about 2.5 GB. After that, it takes about a minute and a quarter on a laptop with 8 cores, and up to 4 GB of memory.

- Radiance and the models are pinned in `e2e/radiance/Dockerfile`. The models are in the image `llama-lb-e2e-radiance`.
- The model for text is not quantised, because Radiance has some kernels for quantised ones only for GPUs. The kernels for GPUs are not tested.
- Making pictures from a text, videos, `/v1/images/mask` and `/v1/loras` are not tested, because the models are too large for a CPU or have to be converted first.

### Basalt and Strata

Both engines need a GPU. So `make test-e2e-basalt` and `make test-e2e-strata` run their real servers with the scripted engines from their own tests. These speak the protocol of the real ones, but their answers are fixed. The tests cover the APIs, the progress of the prompt, the numbers in the request log, waiting for a slot, clients that leave, a wrong key of the backend, and what happens while the model is unloaded. They cannot find mistakes of a model or of the real engines.

Each image takes about 0.5 GB of disk space, and no model is downloaded. After the first run, each test takes less than half a minute.

- The servers are pinned in `e2e/basalt/Dockerfile` and `e2e/strata/Dockerfile`. After an update, `start.py` next to it may need a change too, because it uses their test code.
- Tool calls and pictures are not tested.

### QEngine

QEngine needs a GPU too, so `make test-e2e-qengine` runs its real server with the mock engine library of its own tests, whose answers are fixed. It covers chats, messages, responses made of chats, the numbers in the request log, waiting for a slot, clients that leave, and that raw completions are not sent to it. Tool calls and pictures are not tested.

The image takes about 0.8 GB of disk space. It downloads the tokenizer and the chat template of a model, about 13 MB, but no weights. After the first run, the test takes less than half a minute.

- The server and the tokenizer are pinned in `e2e/qengine/Dockerfile`, with the versions of the Python packages. After an update, `e2e/qengine/start.py` may need a change too, because it uses QEngine's code.

### ComfyUI

`make test-e2e-comfyui` tests [sharing a ComfyUI server](media.md#comfyui-servers) with the real ComfyUI and Stable Diffusion 1.5: workflows with and without a picture to start from, the events of the WebSocket, errors, stopping prompts, and that two API keys cannot see or stop each other's prompts. It also tests [OpenAI requests](media.md#openai-requests-on-comfyui): pictures, an edit, a mask, a video, refusals, stopping, and standing in for a full engine, which is a mock. The pictures only have to be pictures, because more steps would take too long.

The first run downloads about 3.5 GB, and the image takes about 9 GB of disk space. After that, it takes about two minutes on a laptop with 8 cores, and up to 5 GB of memory.

- ComfyUI and the model are pinned in `e2e/comfyui/Dockerfile`. The packages ComfyUI needs are only pinned as far as it does so itself.
- The model is in the image `llama-lb-e2e-comfyui`. `docker rmi llama-lb-e2e-comfyui` and `docker builder prune` delete it.
- Custom nodes, `comfyui.allowed_paths` and several servers are not tested.

### WanGP

`make test-e2e-wan2gp` starts the real [WanGP](wan2gp.md) with the plugin. `e2e/wan2gp/cpu_device.py` redirects what WanGP does on a GPU to the CPU, so the kernels for GPUs and the offloading from them are not tested. The pictures only have to be pictures, because more steps would take too long.

The first run builds an image of about 5 GB and downloads about 18 GB of models. After that, it takes about 10 minutes on a laptop with 8 cores, and up to 10 GB of memory.

- WanGP, its plugin with Stable Diffusion 1.4 and two LoRAs are pinned in `e2e/wan2gp/Dockerfile`. Update the commit there and in the [README of the plugin](../integrations/wan2gp/README.md) together.
- None of WanGP's small models can start from a picture. `e2e/wan2gp/finetunes` lets Wan 2.1 1.3B do it, in the way WanGP itself does for Wan 2.1 14B.
- The models stay in the Docker volume `llama-lb-e2e-wan2gp`. `docker volume rm llama-lb-e2e-wan2gp` deletes them.
- Do not publish the image: WanGP has a licence of its own.

## Web UI

The UI in `ui/` is Svelte and TypeScript, built with Vite into `ui/dist`. A debug build of llama-lb reads the files from there, so `make web` and a reload of the page show a change; a release build embeds them.

While working on the pages, `npm --prefix ui run dev` serves them with hot reload at `http://localhost:5173/admin/` and `http://localhost:5173/usage/`, and passes their requests on to the server of `make run-dev`.

`make test-e2e-ui` runs the Playwright tests in `ui/e2e` with a debug build. Every test starts llama-lb with a database of its own and a mock backend. The first run downloads Chromium; on a system without its libraries, `cd ui && sudo npx playwright install-deps chromium` adds them.

## Releases

Start the workflow **Release** on GitHub with a version such as `0.2.0`, or `0.2.0-rc.1` for a release candidate. It runs the checks, sets the version in `Cargo.toml`, tags it, builds the image for `linux/amd64` and `linux/arm64`, tries each on its own platform, and publishes them to `ghcr.io/vildibald/llama-lb`. The image of the [sandbox](code-interpreter.md) is published in the same way to `ghcr.io/vildibald/llama-lb-sandbox`. Only full releases become `latest`.
