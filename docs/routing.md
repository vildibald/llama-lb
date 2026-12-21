# Routing

Every backend has a fixed number of slots. A request takes one slot from the moment it is sent until its answer is complete or the client disconnects. llama-lb does the counting itself, so nothing else may send requests to the backends.

## Order

1. **Requested model.** Among its backends with a free slot, the one with the lowest share of slots in use. If the shares are equal, the one with more free slots, then in turns.
2. **Another local model** (`route: model_fallback`). Used when every backend of the requested model is full or down. The order is the model's `fallback_order`, or else the model with the most free slots. This needs `routing.model_fallback`, the API key's `allow_model_fallback`, and permission for that model.
3. **Waiting.** With `routing.queue_wait_ms` set, llama-lb waits up to that long for a slot and tries steps 1 and 2 again on every slot that becomes free.
4. **429** with `Retry-After: 1` when all slots are taken, or **502** when no backend can be reached.

A backend is only used for the formats in its `api` list. `/v1/messages/count_tokens` takes no slot and always goes to the requested model.

## Retries

When a backend cannot be reached, loses the connection, or answers 502 or 503, the next one is tried, up to `routing.max_attempts`. There is no retry after a timeout, or once a part of the answer has been sent. Other errors of a backend are passed to the client.

## Response headers

| Header | |
|---|---|
| `x-llama-lb-target` | id of the backend |
| `x-llama-lb-route` | `primary` or `model_fallback` |
