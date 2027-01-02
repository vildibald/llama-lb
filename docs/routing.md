# Routing

A disabled model takes no requests and is no fallback; its backends get none.

Every backend has a fixed number of slots. A request takes one slot from the moment it is sent until its answer is complete or the client disconnects. A video keeps its slot until it is rendered, and a ComfyUI prompt until it was executed, see [media.md](media.md). llama-lb does the counting itself, so nothing else may send requests to the backends.

## Order

A request of a known session goes to the session's own backend, see [Sessions](#sessions). All others:

1. **Requested model.** Among its backends with a free slot, the one with the lowest share of slots in use. If the shares are equal, the one with more free slots, then in turns. For image and video requests, [ComfyUI](media.md#openai-requests-on-comfyui) comes after all other engines. For Responses, so do backends [without an own Responses API](responses.md#engines-without-it).
2. **Another local model** (`route: model_fallback`). Used when every backend of the requested model is full or down. The order is the model's `fallback_order`, or else the model with the most free slots. This needs `routing.model_fallback`, the API key's `allow_model_fallback`, and permission for that model. Image and video requests only fall back to models named in `fallback_order`, and never to OpenRouter. [Embeddings](configuration.md#embeddings) use neither when a backend of their model is full or down, because vectors of different models cannot be compared. They only go to OpenRouter if [no backend makes them](configuration.md#embeddings-openrouter) for the model.
3. **Waiting.** With `routing.queue_wait_ms` set, llama-lb waits up to that long for a slot and tries steps 1 and 2 again on every slot that becomes free.
4. **OpenRouter** (`route: openrouter`). Needs `routing.openrouter_fallback` and the API key's `openrouter_fallback`. The account is the key's `openrouter_account`, or else `openrouter.default_account`. The model is the key's `openrouter_model`, or else the account's `default_model`. Requests are passed on in the format of the client. This includes `POST /v1/responses`; see below for stored ones.
5. **429** with `Retry-After: 1` when all slots are taken, or when the key is at its `max_slots` limit (after the queue wait and any OpenRouter fallback above), or **502** when no backend can be reached.

A backend is only used for the formats in its `api` list. `/v1/messages/count_tokens` takes no slot and always goes to the requested model. `POST /v1/responses` uses the `responses` format, and also `openai`, for which it is [translated into a chat](responses.md#engines-without-it). Otherwise, stateless requests are forwarded without translation. Stateful requests use the gateway's SQLite store to retain input/output items, reconstruct history for stateless engines, and pin continuations to the original backend and model. Whole and SSE responses are supported. `/v1/responses/input_tokens` and `/v1/responses/compact` need the `responses` format, reconstruct stored continuations, and require upstream operation support; they do not persist ordinary Responses. `input_tokens` and `compact` stay local. Background tasks are process-local and do not resume after a restart. Opening a writable database never rewrites active responses: another gateway or a CLI command may be using the same file. Stored responses and conversations can be shared by multiple instances; SQLite atomically reserves conversation turns and checks their captured revision before generation. Background tasks and cancellation are process-local. Orphaned `pending`, `queued`, or `in_progress` rows require `llama-lb recover-responses --confirm-offline` after all instances are stopped; automatic owner-lease recovery is not implemented yet. The confirmation flag is mandatory, and the command must never be run while any gateway is live. Non-null saved `prompt` objects are rejected with `saved_prompts_deprecated` and `param: prompt`; a null prompt is ignored.

In `/v1/chat/completions`, llama-lb adds the missing `name` of `tool` messages, taken from the call with the same `tool_call_id`. Many chat templates otherwise search the whole history for it, and long conversations with many tool calls fail with `template exceeded maximum execution step budget`.

A request that [searches the web](web-search.md), [runs code](code-interpreter.md), [calls tools of MCP servers](mcp-servers.md) or [makes pictures](responses.md#image-generation) through llama-lb is translated for all backends with `openai`, also for those with `responses`, and all its rounds use the same backend and slot. Each picture takes a slot of an image backend in addition. [Computer use](responses.md#computer-use) is translated in the same way, and only backends that take pictures are used for it, from the first request on.

Stored Responses use OpenRouter like any other request, so **their saved history is sent there** for API keys with `openrouter_fallback`. A continuation waits up to `routing.affinity_wait_ms` for its own backend before it leaves it. After an answer of OpenRouter, the next turn is local again when there is a slot. Reasoning items of the saved history are not sent to OpenRouter, and encrypted ones are not sent to local engines.

Initial Responses requests with omitted or null `store` retain the legacy stateless pass-through behavior. Explicit `store: true`, background execution, and continuations opt into the gateway's SQLite-backed stateful emulation. Unresolved `item_reference` input items are rejected rather than forwarded to an engine that cannot resolve them.

## Input and output

Every backend is tagged with what requests to it may contain (`input`) and what its answers may contain (`output`): `text`, `image`, `audio` and `video`. Set them in the YAML file or the admin UI. A backend without `input` or `output` has that of its model, and if the model has none either, the preset of the `engine`:

| `engine` | `input` | `output` |
|---|---|---|
| `strata`, `qengine`, `basalt`, `llamacpp`, `vllm`, `sglang`, `generic` | text, image | by `api`: text, image for `images`, video for `videos`, and nothing for `embeddings` |
| `radiance`, `wan2gp` | text, image | the same, but image and video for `videos`, see [media.md](media.md#images-from-video-models) |
| `comfyui` | text, image | image, video; with `workflows`, what they make |

The tags of a backend replace those of its model. So with `input: [text, image]` on the model and `input: [text]` on the one backend that runs without the vision part, pictures go to the others.

A request only goes to a backend, also of a fallback model, whose tags fit it: pictures, audio and video in messages, tool results and saved history need that input, `modalities` needs that output, and image and video requests need their files as input. So **tag a backend or its model for audio or video to send it any**. Text input is not checked, and neither are token counting and ComfyUI's own API.

When no backend of the model fits, the request goes to OpenRouter if the key may use it, and otherwise gets a 400. `/v1/models` lists `input_modalities` and `output_modalities` of the enabled backends together, and in `api` their formats. That includes `responses` for backends that only have `openai`. Before a client uses `/v1/responses`, it should look there for `responses`: without it, the request goes to a fallback model or OpenRouter, or gets a 502 as if the backends were down. If only some backends of a model have a format, requests in it only use those.

## Sessions

An engine keeps the processed prompt of a conversation, so the next request is much faster on the same backend. With `routing.session_affinity`, all requests of a session go to the backend that served its first one.

The session is recognized by the first of these that the client sends: the headers `x-session-affinity`, `x-claude-code-session-id`, `x-session-id`, `session-id` and `session_id`, or `prompt_cache_key` in the body. Ids longer than 256 bytes are ignored. Sessions are kept apart by API key and requested model. Requests without an id are not tied to a backend, and neither are embeddings.

- **New session:** the order above, but among equally loaded backends the one with the fewest sessions for its size comes first.
- **All slots of its backend in use:** the request waits up to `routing.affinity_wait_ms` for one, also when the model has no other backend. After that, during the general wait (`routing.queue_wait_ms`, which starts at the same time and is not added), the home backend is still tried first on every wake, before the order above; if it has no slot, the order above applies. The session stays where it is.
- **Its backend is down, disabled, removed or fails for the request:** the session moves to another backend of the model and stays there, even when the first one is back. If there is no other, the request falls back as usual and the session does not move.

Sessions are kept in memory, and forgotten after a restart or 24 hours without a request.

## Retries

When a backend cannot be reached, loses the connection, or answers 401, 502 or 503, the next one is tried, up to `routing.max_attempts`. If none is left, the client gets 502. With 401, a backend or OpenRouter refuses the `api_key` in the config, so check it when the log says `answered 401`; a client only gets 401 when its own key is wrong. There is no retry after a timeout, or once a part of the answer has been sent. Other errors of a backend are passed to the client.

## Reasoning effort

Not every model knows every level. When a model rejects the requested one, llama-lb asks again with the next higher level, up to the highest, and then with the next lower ones. The levels are `none`, `minimal`, `low`, `medium`, `high`, `xhigh` and `max`. So `medium` can become `high`, and `max` can become `xhigh`.

The Anthropic format has no level `none`. When an engine rejects it there, llama-lb removes the effort and sends `"thinking": {"type": "disabled"}` instead, before it tries the higher levels.

Rejected levels are remembered for an hour, per backend, model, endpoint and set of fields, so later requests go straight to a level that works. They are kept in memory only, and are still tried when everything else fails.

This works for `reasoning_effort`, `reasoning.effort`, `output_config.effort` and `chat_template_kwargs.reasoning_effort`. When a client sets several of them, all are changed together. It does not count as an attempt for `routing.max_attempts`. If the model accepts no level, the client gets the error for the level it asked for. Levels with other names are passed on and never replaced.

For clients that let people choose, `/v1/models` lists `reasoning_efforts` and `default_reasoning_effort` of a model as they are in the [configuration](configuration.md). They are missing if they are not set. They are only a hint: llama-lb does not check requests against them, and adds no effort to requests without one.

## Health checks

Every backend is checked with `GET` on its `health_path`, every `health.interval_secs`, and every `health.dead_interval_secs` while it is down. It is up when the answer is a 2xx. With `engine: basalt`, a model must also be loaded. With `engine: strata`, an unloaded model is still eligible because Strata can load it on the next request. If the path does not exist, `/v1/models` is checked instead. With `engine: comfyui`, `/api/system_stats` is checked unless `health_path` is set.

A failed connection during a request takes a backend down at once, unless `health.mark_dead_on_connect_error` is off. A backend that is down gets no new requests until a check succeeds; running ones are left alone. After a start, backends get requests before their first check.

## Response headers

| Header | |
|---|---|
| `x-llama-lb-target` | id of the backend, or `openrouter:` and the account |
| `x-llama-lb-route` | `primary`, `model_fallback` or `openrouter` |
| `x-llama-lb-effort` | the reasoning effort used, only when the model rejected the requested one |
