# Routing

Every backend has a fixed number of slots. A request takes one slot from the moment it is sent until its answer is complete or the client disconnects. llama-lb does the counting itself, so nothing else may send requests to the backends.

## Order

1. **Requested model.** Among its backends with a free slot, the one with the lowest share of slots in use. If the shares are equal, the one with more free slots, then in turns.
2. **Another local model** (`route: model_fallback`). Used when every backend of the requested model is full or down. The order is the model's `fallback_order`, or else the model with the most free slots. This needs `routing.model_fallback`, the API key's `allow_model_fallback`, and permission for that model.
3. **Waiting.** With `routing.queue_wait_ms` set, llama-lb waits up to that long for a slot and tries steps 1 and 2 again on every slot that becomes free.
4. **OpenRouter** (`route: openrouter`). Needs `routing.openrouter_fallback` and the API key's `openrouter_fallback`. The account is the key's `openrouter_account`, or else `openrouter.default_account`. The model is the key's `openrouter_model`, or else the account's `default_model`. Requests are passed on in the format of the client.
5. **429** with `Retry-After: 1` when all slots are taken, or **502** when no backend can be reached.

A backend is only used for the formats in its `api` list. `/v1/messages/count_tokens` takes no slot and always goes to the requested model.

## Retries

When a backend cannot be reached, loses the connection, or answers 502 or 503, the next one is tried, up to `routing.max_attempts`. There is no retry after a timeout, or once a part of the answer has been sent. Other errors of a backend are passed to the client.

## Reasoning effort

Not every model knows every level. When a model rejects the requested one, llama-lb asks again with the next higher level, up to the highest, and then with the next lower ones. The levels are `none`, `minimal`, `low`, `medium`, `high`, `xhigh` and `max`. So `medium` can become `high`, and `max` can become `xhigh`.

The Anthropic format has no level `none`. When an engine rejects it there, llama-lb removes the effort and sends `"thinking": {"type": "disabled"}` instead, before it tries the higher levels.

Rejected levels are remembered for an hour, per backend, model, endpoint and set of fields, so later requests go straight to a level that works. They are kept in memory only, and are still tried when everything else fails.

This works for `reasoning_effort`, `reasoning.effort`, `output_config.effort` and `chat_template_kwargs.reasoning_effort`. When a client sets several of them, all are changed together. It does not count as an attempt for `routing.max_attempts`. If the model accepts no level, the client gets the error for the level it asked for. Levels with other names are passed on and never replaced.

## Health checks

Every backend is checked with `GET` on its `health_path`, every `health.interval_secs`, and every `health.dead_interval_secs` while it is down. It is up when the answer is a 2xx. With `engine: basalt`, a model must also be loaded. If the path does not exist, `/v1/models` is checked instead.

A failed connection during a request takes a backend down at once, unless `health.mark_dead_on_connect_error` is off. A backend that is down gets no new requests until a check succeeds; running ones are left alone. After a start, backends get requests before their first check.

## Response headers

| Header | |
|---|---|
| `x-llama-lb-target` | id of the backend, or `openrouter:` and the account |
| `x-llama-lb-route` | `primary`, `model_fallback` or `openrouter` |
| `x-llama-lb-effort` | the reasoning effort used, only when the model rejected the requested one |
