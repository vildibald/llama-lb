# Web search

Local engines do not have the `web_search` tool of the [Responses API](responses.md). llama-lb can run it for them with a [SearXNG](https://docs.searxng.org) of yours, a search engine that asks others. This is optional: without `web_search.url` in the config, there are no searches.

**The queries go to the search engines that your SearXNG asks.** And a model that reads the text of strangers can be misled by it (prompt injection). So every API key needs a switch of its own, which is off by default. Be careful with keys whose clients let the model run commands.

## Setting up SearXNG

The folder [`searxng/`](../searxng) has what is needed. Copy it to the server and run there:

```sh
echo "SEARXNG_SECRET=$(openssl rand -hex 32)" > .env
chmod 600 .env
docker compose up -d
```

Its `settings.yml` turns on the JSON format, without which SearXNG answers llama-lb with 403, and leaves the limiter off, which would take llama-lb for a bot. So **do not make this SearXNG public**. Engines and other settings can be changed there too, see the [documentation of SearXNG](https://docs.searxng.org/admin/settings/); `docker compose restart` applies them.

How llama-lb reaches it depends on where llama-lb runs:

- **In a container**, as in [deployment.md](deployment.md#docker-compose): let it join the network `searxng`, by adding this to its `compose.yaml`. Then run `docker compose up -d` there. The address is `http://searxng:8080`.

  ```yaml
  services:
    llama-lb:
      networks: [default, searxng]

  networks:
    searxng:
      external: true
  ```

- **Directly on the same machine**: the address is `http://127.0.0.1:8888`. `SEARXNG_PORT` in the `.env` changes the port.

A SearXNG that you have already works as well, with `json` in `search.formats` and a limiter that lets llama-lb through.

To see whether it finds anything:

```sh
curl "http://127.0.0.1:8888/search?q=llama&format=json"
```

## Turning it on

1. Set the address in the config, or in the admin UI under Settings:

   ```yaml
   web_search:
     url: http://searxng:8080
   ```

   The other settings are in [configuration.md](configuration.md#settings).
2. Turn on `web_search` for the API key, on the API keys page or in the config. For a key of a standard user, the limits of the user need it too.

Try it with the key:

```sh
curl http://127.0.0.1:8080/v1/responses -H "Authorization: Bearer $KEY" -H "Content-Type: application/json" \
  -d '{"model": "default", "input": "Search the web for the latest news about llamas.", "tools": [{"type": "web_search"}]}'
```

The output has an item of the type `web_search_call` if the model has searched.

## How it works

The model searches with a function `web_search`. llama-lb runs the search, gives the model the titles, addresses and snippets of the first `web_search.max_results` pages, and asks the same backend again, until the model answers or calls a tool of the client. The client gets a single response with `web_search_call` items and their events, `url_citation` annotations for the addresses in the text, and the usage of all rounds together. The slot stays taken in the meantime. Only the query is sent to SearXNG, and llama-lb does not log it.

- **Backends:** all with `openai` in their `api` list, also those with an own Responses API. If searches are not set up or the key may not search, such a backend gets the request unchanged, and others answer 400. A backend with `responses` but not `openai`, and OpenRouter, always get it unchanged. So a key with `openrouter_fallback` can still search there.
- **Limits:** one response can have as many searches as the smaller of `max_tool_calls` and `web_search.max_searches`. [Pictures](responses.md#image-generation) and [calls of MCP servers](mcp-servers.md) count for `max_tool_calls` too. After that, the model is told to answer with what it knows.
- **Options of the tool:** `filters.allowed_domains` and `user_location` work; other filters get a 400. `search_context_size` and `external_web_access` have no effect, because pages are never opened, only searched for.
- **Results:** items always have their `results`, which OpenAI only sends on request. The next request needs them: stored responses keep them, and clients that keep the history themselves should send the items back as they are. For items without results, the model is told that these are gone.
- **Names:** a client cannot have a function of its own named `web_search` in the same request.

## When a search fails

The item then has the status `failed`, the model is told, and the response goes on. The log of llama-lb says why:

| Message | Reason |
|---|---|
| `SearXNG answered 403` | `json` is missing in `search.formats` |
| `SearXNG answered 429` | its limiter takes llama-lb for a bot |
| `error sending request` | the address is wrong, or llama-lb is not in the network of SearXNG |

If searches work but find nothing, the search engines may be blocking SearXNG. `docker logs searxng` tells which.
