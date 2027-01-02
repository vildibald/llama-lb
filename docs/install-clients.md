# Installing opencode and omp

The API keys pages offer one-command setups for [opencode](https://opencode.ai) and [omp](https://omp.sh). Each command downloads a script from llama-lb, which installs or updates the tool with the upstream installer (Homebrew on macOS) and writes the `llama-lb` provider into its configuration, for the models the key may use. macOS and Linux only.

## New keys

When a key is created, the page shows the command with the key in a header:

```sh
curl -fsSL -H 'Authorization: Bearer llb_…' https://llama-lb.example/install/opencode | bash
curl -fsSL -H 'Authorization: Bearer llb_…' https://llama-lb.example/install/omp | sh
```

Running the command puts the key in your shell history and process list, whether typed or pasted. For an existing key, prefer the keyless command below: it reads the key from your local configuration instead of showing it.

The script is generated for that key: only its enabled, allowed models are written, with their limits and reasoning efforts from the configuration. The key is written into the tool's configuration (mode `0600`), as the tools store it literally.

## Existing keys

For a key that already exists, the page shows the same command without the key:

```sh
curl -fsSL https://llama-lb.example/install/opencode | bash
curl -fsSL https://llama-lb.example/install/omp | sh
```

The server only stores hashes of keys, so the downloaded script looks the key up on the machine instead. It always reads both local configurations, whichever tool is being set up — so a `!command` in either one runs, as it would when that tool starts:

- `~/.config/opencode/opencode.jsonc` (or `.json`, or `$XDG_CONFIG_HOME/opencode/`), `providers.llama-lb.settings.apiKey`
- `~/.omp/agent/models.yml` (or `.yaml`, or `$PI_CODING_AGENT_DIR`), `providers.llama-lb.apiKey`

It resolves the forms the tools themselves accept: opencode `{env:VAR}` and `{file:path}`, omp `!command` and environment variable names. The key from the tool being set up is tried first against `GET /v1/models` on the server that served the script, then the others, so a stale key in one configuration does not block a working one. Keys pointing at another server are skipped. The key is only ever sent to that server, in a header, never in a URL.

## What the script writes

opencode gets `providers.llama-lb` in `~/.config/opencode/opencode.jsonc`, with the OpenAI-compatible package, per-model `capabilities`, `limit`, `settings.reasoningEffort` and `variants`. omp gets `providers.llama-lb` in `~/.omp/agent/models.yml` (with `reasoning: true` and a `thinking` block per model) and `modelRoles` in `~/.omp/agent/config.yml`.

Existing settings are preserved: only the `llama-lb` part is added or replaced, using Python 3 when available (PyYAML for omp). Without it, a fresh configuration is written only when none exists yet; an existing one is left alone and the script asks for Python 3. The first rewrite keeps the old file as `*.bak` (later rewrites leave that first copy untouched), but comments in the file are not kept. Re-running a command updates the tool (`opencode upgrade`, `omp update`, or Homebrew on macOS) and rewrites the provider.

## Main model

One model can be the main model. The scripts make it the default: `model` in opencode, and the `default` and `smol` roles in omp. Choose it with "Make main" on the Models page or under "Client setup" in the settings, or in the configuration:

```yaml
clients:
  main_model: muse-glimmer-1.5-30b
```

It is the name of a model, not an alias. To delete the main model, choose another one or none first.

Re-running a command replaces a default that starts with `llama-lb/` with the main model, even if the user chose it. In omp, `smol` is replaced with it if it used the same model as the old default. A default of another provider is kept.

Without a main model, or if the key may not use it, it is disabled or it has no chat backend, the scripts choose the first model the key may use, and only if the tool has no default yet.

## Model metadata

Limits and reasoning efforts come from the model configuration:

```yaml
models:
  - name: muse-glimmer-1.5-30b
    display_name: Muse Glimmer 1.5 30B
    context_window: 393216
    max_output_tokens: 131072
    reasoning_efforts: [none, low, medium, high, xhigh, max]
    default_reasoning_effort: xhigh
```

The tools show the `display_name`, or else the name. Without the others, the script leaves limits and reasoning to the tool. `none` becomes omp's `minimal` with a `reasoningEffortMap` back to `none`; a listed `minimal` is kept as is. opencode keeps `minimal` and `none` as distinct variants. Without `default_reasoning_effort`, the first effort in the list is used.

On macOS, the scripts install and update the tools with [Homebrew](https://brew.sh) only: `anomalyco/tap/opencode-v2` and `can1357/tap/omp`. Without `brew` they stop with an error and change nothing. An installed `opencode` formula is upgraded and kept if it is v2, and replaced with `opencode-v2` if it is v1. A copy from another installer is left in place, with a warning that it may hide the one from Homebrew.

On Linux, the scripts download the upstream installers from `opencode.ai` and `omp.sh` and run them, like the upstream documentation does. Set `server.public_url` to an `https://` URL when the server sits behind a reverse proxy, so the bootstrap always sends the key to the right address over HTTPS. Without it, a derived plain-`http` address for a non-loopback host is refused, since the scripts would send the key in cleartext.
