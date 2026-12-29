# Responses API

## Engines without it

`POST /v1/responses` also works with backends that have `openai` but not `responses` in their `api` list: llama-lb asks them on `/v1/chat/completions` and translates the answer, streamed or not. There is nothing to configure. Storage, conversations and background work are the same as for other backends. Backends with an own Responses API are used first, and requests for OpenRouter are not translated.

Text, pictures, audio, function, `custom` and `namespace` tools, structured output, reasoning and its effort, and log probabilities are translated. These are not:

- Tools that the provider runs, like `file_search`. The exception is the [web search](#web-search).
- Uploaded files (`file_id`), `input_file`, compacted histories and `context_management`.
- `/v1/responses/input_tokens` and `/v1/responses/compact`.

A request with one of them goes to a backend with an own Responses API or, except for the last ones, to OpenRouter. If there is none, it gets a 400 that names the field. `truncation`, `service_tier`, `text.verbosity`, reasoning summaries and encrypted reasoning have no effect.

A tool of a namespace is called `namespace__tool` in the chat. A `custom` tool becomes a function with the argument `input`, and its grammar is only a part of the description, so the model may break it. Its input is not streamed piece by piece. The descriptions of namespaces have no effect.

`instructions` and the system messages at the start become one system message. Later ones stay where they are, which the chat templates of some models refuse.

## Web search

llama-lb can run the `web_search` tool with a [SearXNG](https://docs.searxng.org) of yours. It takes two steps:

1. Set `web_search.url` in the config, or the address under Settings in the admin UI. SearXNG only answers with JSON if its `settings.yml` allows it, and its limiter must let llama-lb through:
   ```yaml
   search:
     formats: [html, json]
   ```
2. Turn on `web_search` for the API key. For a key of a standard user, the limits of the user need it too. It is off by default, because **the queries go to the search engines that your SearXNG asks**, and a model that reads pages of strangers can be misled by them (prompt injection). Be careful with keys whose clients let the model run commands.

The model then searches with a function `web_search`. llama-lb runs the search, gives the model the titles, addresses and snippets of the first `web_search.max_results` pages, and asks the same backend again, until the model answers or calls a tool of the client. The client gets a single response with `web_search_call` items and their events, `url_citation` annotations for the addresses in the text, and the usage of all rounds together. The slot stays taken in the meantime. Only the query is sent to SearXNG, and it is not logged.

- This works on all backends with `openai` in their `api` list, also on those with an own Responses API, since local engines do not have the tool. Without the two steps above, such a backend gets the request unchanged, and others answer 400. A backend with `responses` but not `openai`, and OpenRouter, always get it unchanged.
- One response can have as many searches as the smaller of `max_tool_calls` and `web_search.max_searches`. After that, the model is told to answer with what it knows.
- If a search fails, the item has the status `failed`, the model is told, and the log says why.
- `filters.allowed_domains` and `user_location` work; other filters get a 400. `search_context_size` and `external_web_access` have no effect, because pages are never opened, only searched for.
- Items always have their `results`, which OpenAI only sends on request. The next request needs them: stored responses keep them, and clients that keep the history themselves should send the items back as they are. For items without results, the model is told that these are gone.
- A client cannot have a function of its own named `web_search` in the same request.

## Stateful emulation

The gateway emulates stateful Responses, because engines at most implement stateless `POST /v1/responses`. With `store: true`, `previous_response_id`, or `conversation`, it persists input and output items in SQLite, reconstructs the effective input for the next stateless request, and pins the continuation to the original backend and upstream model. Whole responses and SSE streams are supported. SQLite also retains the original request and reconstructed input needed for replay, so prompt content is stored with the response until the retention sweep removes it, subject to the history safeguards below.

Stored responses and conversations are isolated by API key. Response and conversation items have stable ordering and cursor pagination. Pagination uses bounded-size row reads rather than one unbounded item-set read. Conversation pages capture the parent generation and version before reading rows and recheck both afterward; response-input pages recheck the complete response state. A concurrent change returns a conflict instead of returning rows from a different conversation or response instance. Conversation `after` lookup may scan the collection in bounded offset chunks until a keyset database API is available. Response input reads only the selected input window on the normal path. If legacy rows are incomplete, it may use the old full-row compatibility read and discard output rows before falling back to the stored input JSON; this legacy path is not bounded. Response input cursor IDs are nonempty and unique even when items have missing, empty, duplicate, or fallback-colliding IDs. Conversation continuation reservation is atomic in SQLite, including the captured revision and generation checks, so peer gateway processes cannot both start the same turn and deleting/recreating a conversation ID cannot validate stale history.

Management response retrieval reapplies the current parent-response and conversation relationships to saved snapshots and completed bodies. Selectors removed by an unlink are omitted, while unrelated response and conversation metadata is preserved. Active foreground responses cannot be deleted underneath their upstream request, and conversations with active responses cannot be deleted. Terminal response deletion also refuses to unlink an active child response. Background execution and cancellation are process-local and do not resume after a restart.

## Retention and maintenance

`retention.responses_days` (default 30) sets the deadline for terminal responses (`completed`, `failed`, `incomplete`, and `cancelled`). The deadline is assigned atomically with the terminal update, using its `updated_at`; active responses do not receive a retention deadline. Hourly maintenance removes expired terminal responses, including legacy rows with no explicit deadline when their retention cutoff has passed. It never removes active rows, parents with active children, or a conversation-attached response without a newer usable response that preserves its history and backend pin. An expired row under an unexpired or active tip with no usable successor is therefore retained fail-closed: continuations conflict instead of replaying hidden history. Once every response in a conversation is expired terminal — including chains that expire together and failed, incomplete, and cancelled tips — and the conversation's last activity (appends, item deletions, metadata updates) is also past the cutoff, the sweep removes the whole conversation, its responses, and its items atomically, so no hidden history remains to replay. A conversation edited after its last response expired is kept until that edit ages out. Conversations with no responses are removed once their last activity passes the cutoff, and items detached by a conversation deletion are removed once their creation passes the cutoff (detached items that predate creation tracking have no timestamp and are removed by the next sweep after they are detached).

Checked management appends, item deletion, and metadata updates return a conflict while an attached response is active; the internal terminal response batch can still complete. Offline recovery remains a separate command requiring `--confirm-offline` after every gateway instance is stopped, and recovered failed rows receive the same retention deadline.

## Routes

- `POST /v1/responses`
- `POST /v1/responses/input_tokens`
- `POST /v1/responses/compact`
- `GET|DELETE /v1/responses/{response_id}`
- `GET /v1/responses/{response_id}/input_items`
- `POST /v1/responses/{response_id}/cancel`
- `GET|POST /v1/conversations`
- `GET|POST|DELETE /v1/conversations/{conversation_id}`
- `POST|GET /v1/conversations/{conversation_id}/items`
- `GET|DELETE /v1/conversations/{conversation_id}/items/{item_id}`

## Conversation contracts

`POST /v1/conversations` accepts `metadata` as an object or null, `safety_identifier` as a string (up to 128 characters) or null, and `items` as an array or null (at most 20 items). The official `ConversationResource` does not expose `safety_identifier`; this gateway validates the request field but does not persist or return it. Null metadata is represented as an empty object in the conversation resource. Initial items use deep `ConversationInputItem` validation and easy-message normalization, retain supported item JSON without lossy conversion, receive stable nonempty IDs, and are committed atomically with the conversation. Malformed known items and unknown item types are rejected.

`GET /v1/conversations` lists the conversations of the calling API key as `object: "list"`, `data`, `first_id`, `last_id`, and `has_more`. It takes the same `after`, `limit` (1 to 100, default 20), and `order` (`asc` or `desc`, default `desc`) as the item list, with a conversation ID as the cursor. The order is by creation time, so pages stay stable while conversations change; clients that want the most recently active first can sort by `updated_at`. Each entry has the fields of the conversation resource plus `updated_at` and `model`, the model requested by the newest response of the conversation, or null if it has none. The gateway does not generate titles: clients can keep one in `metadata`, which the list returns.

`POST /v1/conversations/{conversation_id}/items` requires an `items` array (at most 20 items), appends the batch atomically, and returns a `ConversationItemList`: `object: "list"`, `data`, `first_id`, `last_id`, and `has_more`. IDs must be nonempty and unique within the conversation. The legacy singular `item` shape is accepted only as a compatibility path, undergoes the same deep validation and normalization as batch items, and is never stored as the wrapper.

Deleting a conversation returns `object: "conversation.deleted"` and `deleted: true`. Its items are retained but detached from the deleted conversation and any response links, so they cannot reappear if another conversation with the same ID is created; the retention sweep removes them once their creation passes `retention.responses_days`. Deleting a response returns `object: "response.deleted"`; deleting one conversation item returns the updated conversation resource.

## Saved prompts

Non-null saved `prompt` objects are deprecated. The gateway rejects them with HTTP 400, `error.code` set to `saved_prompts_deprecated`, and `error.param` set to `prompt`. Clients should move the prompt template into application code and send explicit `model` and `input` values. A `prompt: null` is removed before forwarding.

## Remaining full-spec work

The Responses WebSocket transport is not implemented yet. The `before`, `item_type`, and `include` parameters of the conversation, conversation-item, and response-input lists are rejected rather than silently ignored until their semantics are implemented. The token-counting and compaction routes require corresponding engine support, and get a 400 without it. `incomplete` responses can be retrieved but not continued. Response-generated conversation items are kept in replayable input form, so assistant text appears as `input_text` rather than the engine's original `output_text` representation. Background tasks and cancellation are process-local; automatic owner-lease recovery and peer-instance cancellation are not implemented. Orphaned active rows require the documented offline recovery command after all gateway instances are stopped. A single atomic pagination snapshot and efficient keyset lookup still require DB support: owner-scoped conversation pages need expected generation/version, cursor item ID or position, order, and `limit + 1`; response-input pages need a response generation/snapshot token and an input-only position range. The current route-side bounded offset scans and generation/version checks are not a substitute for a response generation token when a response ID is recreated with identical state.
