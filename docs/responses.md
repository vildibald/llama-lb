# Responses API

## Engines without it

`POST /v1/responses` also works with backends that have `openai` but not `responses` in their `api` list: llama-lb asks them on `/v1/chat/completions` and translates the answer, streamed or not. There is nothing to configure. Storage, conversations and background work are the same as for other backends. Backends with an own Responses API are used first, and requests for OpenRouter are not translated.

Text, pictures, audio, function, `custom` and `namespace` tools, structured output, reasoning and its effort, and log probabilities are translated. These are not:

- Tools that the provider runs, like `shell`. The exceptions are the [web search](#web-search), the [file search](#file-search), the [code interpreter](#code-interpreter), [MCP servers](#mcp-servers) and the [image generation](#image-generation). [Computer use](#computer-use), which the client runs, is translated too.
- Compacted histories and `context_management`.
- Files by address (`file_url`). [Other files](#files) work.
- `/v1/responses/input_tokens` and `/v1/responses/compact`.

A request with one of them goes to a backend with an own Responses API or, except for the last ones, to OpenRouter. If there is none, it gets a 400 that names the field. `truncation`, `service_tier`, `text.verbosity`, reasoning summaries and encrypted reasoning have no effect.

A tool of a namespace is called `namespace__tool` in the chat. A `custom` tool becomes a function with the argument `input`, and its grammar is only a part of the description, so the model may break it. Its input is not streamed piece by piece. The descriptions of namespaces have no effect.

`instructions` and the system messages at the start become one system message. Later ones stay where they are, which the chat templates of some models refuse.

## Web search

llama-lb can run the `web_search` tool of Responses with a SearXNG of yours, also for engines without the tool. It is off by default. See [web-search.md](web-search.md).

## MCP servers

llama-lb can run the `mcp` tool of Responses with MCP servers that an admin has set up, also with approvals. See [mcp-servers.md](mcp-servers.md).

## Files

Clients can upload files and use them in messages, or send files inside of a request. The model gets the text of PDF, Word, PowerPoint, HTML and text files. See [files.md](files.md).

## File search

llama-lb can run the `file_search` tool with vector stores of its own, also for engines without the tool. See [file-search.md](file-search.md).

## Code interpreter

llama-lb can run the `code_interpreter` tool in a sandbox of yours, also for engines without the tool. It is off by default. See [code-interpreter.md](code-interpreter.md).

## Image generation

llama-lb runs the `image_generation` tool with the [image models](media.md) of your backends, so that any text model with tool calls can make and edit pictures:

```sh
curl http://127.0.0.1:8080/v1/responses -H "Authorization: Bearer $KEY" -H "Content-Type: application/json" \
  -d '{"model": "default", "input": "Paint a lighthouse at night.", "tools": [{"type": "image_generation"}]}'
```

The output then has an item of the type `image_generation_call` with the picture as base64 in `result`. There is nothing to configure, but the API key needs the [scope](configuration.md) `images` besides `responses`, and an image model it may use.

- **Backends:** all with `openai` in their `api` list, also those with an own Responses API. If the key cannot make pictures, such a backend gets the request unchanged, and others answer 400. A backend with `responses` but not `openai`, and OpenRouter, always get it unchanged.
- **Image model:** the `model` of the tool, or else the first one that can do it. Add OpenAI's names, like `gpt-image-1`, as aliases if a client insists on them.
- **Edits:** the text model names the pictures to edit, which are counted through the conversation: `image_1` is the first one, from the user or made before. Only pictures sent as `data:` URLs can be edited, because llama-lb opens no addresses. Pictures from the user go to the text model as well, so it has to accept them.
- **The text model does not see** the pictures it has made, only that they were made. It writes the prompt, which is in `revised_prompt`.
- **Options of the tool:** `action`, `model` and `input_image_mask` with a `data:` URL work. `output_format` is `jpeg` by default, or `png` with a transparent background. Others, like `size` or `seed`, go to the image model, and one that it does not support makes the picture fail. `partial_images` has no effect: only the finished picture is sent.
- **Slots:** the text model keeps its slot, and the picture takes another one, with an entry of its own in the request log. So a key or user with `max_slots: 1` cannot make pictures this way.
- **Limits:** the smaller of `max_tool_calls` and 4 pictures for one response, one after the other, with 24 MiB of base64 together. After that, the model is told to answer without more.
- **Failures:** the item gets the status `failed` and an `error`, the model is told, and the response goes on.
- **Storage:** a stored response contains its pictures, and so does the input of every later one that builds on it. They take that much space in the database until `retention.responses_days` is over.

While a tool runs, streams get a comment every 15 seconds, so that proxies do not cut them off.

## Computer use

With the `computer` tool, the model looks at screenshots and says where to click and what to type. The client does that, and sends the next screenshot:

```sh
curl http://127.0.0.1:8080/v1/responses -H "Authorization: Bearer $KEY" -H "Content-Type: application/json" \
  -d '{"model": "default", "input": "Look up the weather in Paris.", "tools": [{"type": "computer"}]}'
```

The output has a `computer_call` with `actions`, at first only a `screenshot`. The next request has a `computer_call_output` with the screenshot, as in [OpenAI's guide](https://developers.openai.com/api/docs/guides/tools-computer-use). The older `computer_use_preview` works too, with one `action` in each `computer_call`. There is nothing to configure.

**There are no safety checks.** `pending_safety_checks` is always empty, and what is on the screen can mislead the model (prompt injection). So the client should use a virtual machine or a container without your accounts, and ask a person before anything that matters.

- **Models:** it takes one that sees pictures, calls tools and knows its way around a screen. In tests with drawn screenshots, Muse Glimmer 1.5 30B and Mistral 5 Nemochonk Nano hit every button, and Qwen4 35B missed about one in fifteen.
- **Backends:** all with `openai` in their `api` list, also those with an own Responses API, if their [`input`](routing.md#input-and-output) has `image`. That already goes for the first request, which has no picture yet. A backend with `responses` but not `openai`, and OpenRouter, get the request unchanged.
- **Screenshots** have to be `data:` URLs, because the coordinates are in their pixels and llama-lb opens no addresses to find out their size. With `computer_use_preview`, they are in the pixels of `display_width` and `display_height`, and addresses work. Until there is a screenshot, the last picture in a message of the user counts as the screen.
- **Calls that make no sense**, like a click without a place, become a `screenshot`, and what follows them in the same turn is left out. So does a click before the model has seen the screen.
- **Drags** of the model go straight from one point to another.
- **Names:** a client cannot have a function of its own named `computer` in the same request.
- **Context and storage:** all screenshots of a conversation are sent to the model again each time, and `truncation` has no effect. Stored responses keep them until `retention.responses_days` is over.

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
- `GET|POST /v1/files`, `GET|DELETE /v1/files/{file_id}` and `GET /v1/files/{file_id}/content`, see [files.md](files.md)
- `/v1/vector_stores` with everything below it, see [file-search.md](file-search.md)
- `/v1/containers` with everything below it, see [code-interpreter.md](code-interpreter.md)

## Conversation contracts

`POST /v1/conversations` accepts `metadata` as an object or null, `safety_identifier` as a string (up to 128 characters) or null, and `items` as an array or null (at most 20 items). The official `ConversationResource` does not expose `safety_identifier`; this gateway validates the request field but does not persist or return it. Null metadata is represented as an empty object in the conversation resource. Initial items use deep `ConversationInputItem` validation and easy-message normalization, retain supported item JSON without lossy conversion, receive stable nonempty IDs, and are committed atomically with the conversation. Malformed known items and unknown item types are rejected.

`GET /v1/conversations` lists the conversations of the calling API key as `object: "list"`, `data`, `first_id`, `last_id`, and `has_more`. It takes the same `after`, `limit` (1 to 100, default 20), and `order` (`asc` or `desc`, default `desc`) as the item list, with a conversation ID as the cursor. The order is by creation time, so pages stay stable while conversations change; clients that want the most recently active first can sort by `updated_at`. Each entry has the fields of the conversation resource plus `updated_at` and `model`, the model requested by the newest response of the conversation, or null if it has none. The gateway does not generate titles: clients can keep one in `metadata`, which the list returns.

`POST /v1/conversations/{conversation_id}/items` requires an `items` array (at most 20 items), appends the batch atomically, and returns a `ConversationItemList`: `object: "list"`, `data`, `first_id`, `last_id`, and `has_more`. IDs must be nonempty and unique within the conversation. The legacy singular `item` shape is accepted only as a compatibility path, undergoes the same deep validation and normalization as batch items, and is never stored as the wrapper.

Deleting a conversation returns `object: "conversation.deleted"` and `deleted: true`. Its items are retained but detached from the deleted conversation and any response links, so they cannot reappear if another conversation with the same ID is created; the retention sweep removes them once their creation passes `retention.responses_days`. Deleting a response returns `object: "response.deleted"`; deleting one conversation item returns the updated conversation resource.

## Saved prompts

Non-null saved `prompt` objects are deprecated. The gateway rejects them with HTTP 400, `error.code` set to `saved_prompts_deprecated`, and `error.param` set to `prompt`. Clients should move the prompt template into application code and send explicit `model` and `input` values. A `prompt: null` is removed before forwarding.

## Remaining full-spec work

The Responses WebSocket transport is not implemented yet. The `before`, `item_type`, and `include` parameters of the conversation, conversation-item, and response-input lists are rejected rather than silently ignored until their semantics are implemented. The token-counting and compaction routes require corresponding engine support, and get a 400 without it. `incomplete` responses can be retrieved but not continued. Response-generated conversation items are kept in replayable input form, so assistant text appears as `input_text` rather than the engine's original `output_text` representation. Background tasks and cancellation are process-local; automatic owner-lease recovery and peer-instance cancellation are not implemented. Orphaned active rows require the documented offline recovery command after all gateway instances are stopped. A single atomic pagination snapshot and efficient keyset lookup still require DB support: owner-scoped conversation pages need expected generation/version, cursor item ID or position, order, and `limit + 1`; response-input pages need a response generation/snapshot token and an input-only position range. The current route-side bounded offset scans and generation/version checks are not a substitute for a response generation token when a response ID is recreated with identical state.
