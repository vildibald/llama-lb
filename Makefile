# `tools` (scripts/bootstrap-tools.sh) checks for Node and downloads a missing cargo into TOOLS_DIR
# and writes env.mk, which puts a downloaded cargo on PATH for the recipes below.
TOOLS_DIR ?= .bin
export TOOLS_DIR
-include $(TOOLS_DIR)/env.mk

CARGO ?= cargo
NPM ?= npm

# npm writes this file at the end of an installation.
WEB_DEPS := ui/node_modules/.package-lock.json

# Strict lint levels (clippy all + pedantic + nursery) are configured in Cargo.toml [lints].
CLIPPY_FLAGS := -D warnings

.PHONY: all tools generate check-generated lint fmt test load-test test-e2e test-e2e-llamacpp test-e2e-comfyui test-e2e-wan2gp test-e2e-radiance test-e2e-basalt test-e2e-strata test-e2e-qengine test-sandbox test-e2e-ui web lint-web test-web coverage build release run run-release run-dev docker clean distclean

all: lint test build

# Check build prerequisites and download a missing cargo into $(TOOLS_DIR).
tools:
	@scripts/bootstrap-tools.sh

# Rust stubs of the API, from openapi/openapi.json. See docs/building.md.
generate:
	python3 scripts/generate_api.py

# Fails if someone changed the document without `make generate`.
check-generated:
	python3 scripts/generate_api.py --check

# The web UI, which the server embeds.
web: $(WEB_DEPS)
	$(NPM) --prefix ui run build

$(WEB_DEPS): ui/package.json ui/package-lock.json
	$(NPM) --prefix ui ci
	@touch $@

lint-web: $(WEB_DEPS)
	$(NPM) --prefix ui run check
	$(NPM) --prefix ui run format:check

test-web: $(WEB_DEPS)
	$(NPM) --prefix ui test

lint: check-generated lint-web web
	$(CARGO) fmt --all -- --check
	$(CARGO) clippy --all-targets --all-features -- $(CLIPPY_FLAGS)

fmt: $(WEB_DEPS)
	$(CARGO) fmt --all
	$(NPM) --prefix ui run format

# The tests check the web pages as the server delivers them.
test: web test-web
	$(CARGO) test --all-targets
	PYTHONDONTWRITEBYTECODE=1 python3 -m unittest discover -s scripts -p 'test_*.py'
	PYTHONDONTWRITEBYTECODE=1 python3 -m unittest discover -s integrations/wan2gp/tests -t integrations

# Compares llama-lb with a mock backend alone, see docs/deployment.md.
load-test: web
	$(CARGO) test --release load_test -- --ignored --nocapture

# Real engines in containers, without a GPU: needs Docker and downloads models, see docs/building.md.
test-e2e: test-e2e-llamacpp test-e2e-radiance test-e2e-basalt test-e2e-strata test-e2e-qengine test-e2e-comfyui test-e2e-wan2gp

test-e2e-llamacpp: web
	docker build -t llama-lb-e2e-llamacpp e2e/llamacpp
	$(CARGO) test llamacpp_e2e -- --ignored --nocapture

test-e2e-comfyui: web
	docker build -t llama-lb-e2e-comfyui e2e/comfyui
	$(CARGO) test comfyui_e2e -- --ignored --nocapture

test-e2e-wan2gp: web
	docker build -t llama-lb-e2e-wan2gp e2e/wan2gp
	$(CARGO) test wan2gp_e2e -- --ignored --nocapture

test-e2e-radiance: web
	docker build -t llama-lb-e2e-radiance e2e/radiance
	$(CARGO) test radiance_e2e -- --ignored --nocapture

test-e2e-basalt: web
	docker build -t llama-lb-e2e-basalt e2e/basalt
	$(CARGO) test basalt_e2e -- --ignored --nocapture

test-e2e-strata: web
	docker build -t llama-lb-e2e-strata e2e/strata
	$(CARGO) test strata_e2e -- --ignored --nocapture

test-e2e-qengine: web
	docker build -t llama-lb-e2e-qengine e2e/qengine
	$(CARGO) test qengine_e2e -- --ignored --nocapture

# The web UI in a real browser, with the real server and a mock backend. Not part of `test`,
# because it downloads Chromium the first time.
test-e2e-ui: web
	$(CARGO) build
	cd ui && npx playwright install --only-shell chromium && npx playwright test

# Tries to break out of the sandbox for code of models. See docs/code-interpreter.md for the AppArmor
# profile, whose name can be set with SANDBOX_APPARMOR.
test-sandbox:
	docker build -t llama-lb-sandbox:dev sandbox
	PYTHONDONTWRITEBYTECODE=1 python3 -W ignore sandbox/test_sandbox.py

coverage: web
	$(CARGO) llvm-cov --summary-only

build: web
	$(CARGO) build

release: web
	$(CARGO) build --release

run: web
	$(CARGO) run -- serve

run-release: web
	$(CARGO) run --release -- serve

# config.example.yaml with a throwaway secret and a database in ./data.
run-dev: web
	@mkdir -p data
	LLAMA_LB_SECRET=$${LLAMA_LB_SECRET:-$$(printf 'local-development-only-0123456789' | base64)} \
	LLAMA_LB_DB=data/dev.sqlite $(CARGO) run -- --config config.example.yaml serve

docker:
	docker build -t llama-lb:dev .

clean:
	$(CARGO) clean

# clean, plus the tools downloaded into $(TOOLS_DIR).
distclean: clean
	rm -rf $(TOOLS_DIR)
