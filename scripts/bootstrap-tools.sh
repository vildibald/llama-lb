#!/bin/sh
# Make sure that cargo, rustc and Node exist.
# A toolchain already on PATH is used as is; a missing one is downloaded into
# $TOOLS_DIR (default .bin). Writes $TOOLS_DIR/env.mk for the Makefile.
# SKIP_TOOLS=1 skips everything (CI that provides its own tools).
set -eu

TOOLS_DIR=${TOOLS_DIR:-.bin}
MIN_RUST=1.94

[ "${SKIP_TOOLS:-0}" = 1 ] && exit 0

case "$(uname -s)" in
Darwin) os=darwin ;;
Linux) os=linux ;;
*) echo "bootstrap-tools: unsupported OS $(uname -s)" >&2; exit 1 ;;
esac

mkdir -p "$TOOLS_DIR"
TOOLS_DIR=$(cd "$TOOLS_DIR" && pwd)
: >"$TOOLS_DIR/env.mk"

have() { command -v "$1" >/dev/null 2>&1; }
fetch() { curl --proto '=https' --tlsv1.2 -fsSL "$1" -o "$2"; }

# --- system build dependencies: checked, never installed (needs sudo/brew) ---
missing=
have cc || missing="$missing cc"
have c++ || missing="$missing c++"
# Builds the web UI.
have npm && have node && [ "$(node --version | cut -c2- | cut -d. -f1)" -ge 24 ] ||
	missing="$missing node-24-with-npm"
if [ "$os" = darwin ] && ! xcode-select -p >/dev/null 2>&1; then
	missing="$missing xcode-command-line-tools"
fi
if [ -n "$missing" ]; then
	echo "bootstrap-tools: missing system dependencies:$missing" >&2
	echo "See docs/building.md for how to install them." >&2
	exit 1
fi

# --- cargo / rustc ---
rust_ok() {
	have cargo && have rustc || return 1
	v=$(rustc --version | cut -d' ' -f2)
	[ "$(printf '%s\n%s\n' "$MIN_RUST" "$v" | sort -V | head -1)" = "$MIN_RUST" ]
}
if rust_ok; then
	echo "cargo: using $(command -v cargo)"
elif [ -x "$TOOLS_DIR/cargo/bin/cargo" ]; then
	echo "cargo: using $TOOLS_DIR/cargo/bin/cargo"
else
	echo "cargo: installing rustup into $TOOLS_DIR"
	tmp=$(mktemp -d)
	trap 'rm -rf "$tmp"' EXIT
	fetch https://sh.rustup.rs "$tmp/rustup-init.sh"
	RUSTUP_HOME="$TOOLS_DIR/rustup" CARGO_HOME="$TOOLS_DIR/cargo" \
		sh "$tmp/rustup-init.sh" -y --no-modify-path --profile minimal --default-toolchain stable
fi
if ! rust_ok && [ -x "$TOOLS_DIR/cargo/bin/cargo" ]; then
	{
		echo "export RUSTUP_HOME := $TOOLS_DIR/rustup"
		echo "export CARGO_HOME := $TOOLS_DIR/cargo"
		echo "export PATH := $TOOLS_DIR/cargo/bin:\$(PATH)"
	} >>"$TOOLS_DIR/env.mk"
fi
