# `tools` (scripts/bootstrap-tools.sh) downloads a missing cargo into TOOLS_DIR
# and writes env.mk, which puts a downloaded cargo on PATH for the recipes below.
TOOLS_DIR ?= .bin
export TOOLS_DIR
-include $(TOOLS_DIR)/env.mk

CARGO ?= cargo

# Strict lint levels (clippy all + pedantic + nursery) are configured in Cargo.toml [lints].
CLIPPY_FLAGS := -D warnings

.PHONY: all tools lint fmt test coverage build release run run-release docker clean distclean

all: lint test build

# Check build prerequisites and download a missing cargo into $(TOOLS_DIR).
tools:
	@scripts/bootstrap-tools.sh

lint:
	$(CARGO) fmt --all -- --check
	$(CARGO) clippy --all-targets --all-features -- $(CLIPPY_FLAGS)

fmt:
	$(CARGO) fmt --all

test:
	$(CARGO) test --all-targets

coverage:
	$(CARGO) llvm-cov --summary-only

build:
	$(CARGO) build

release:
	$(CARGO) build --release

run:
	$(CARGO) run -- serve

run-release:
	$(CARGO) run --release -- serve

docker:
	docker build -t llama-lb:dev .

clean:
	$(CARGO) clean

# clean, plus the tools downloaded into $(TOOLS_DIR).
distclean: clean
	rm -rf $(TOOLS_DIR)
