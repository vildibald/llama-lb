# File search

Clients of the [Responses API](responses.md) can put [uploaded files](files.md) into vector stores and let the model search in them with the tool `file_search`. llama-lb does what OpenAI does on its servers: it cuts the files into pieces, finds those that fit a question, and gives them to the model. This is better than sending whole files if they are long or many.

It is part of the files, so the API key needs `files`, which is off by default. There is nothing else to set up, but without a model for embeddings, llama-lb only finds words, not meanings. **Set one up if you can:** in a small test with questions in English and Slovak, the right file came first for 18 of 22 questions with it, and for 9 without it. Without it, questions in another language than the file find nothing.

## Using it

```sh
curl http://127.0.0.1:8080/v1/files -H "Authorization: Bearer $KEY" -F purpose=assistants -F file=@handbook.pdf
curl http://127.0.0.1:8080/v1/vector_stores -H "Authorization: Bearer $KEY" -H "Content-Type: application/json" \
  -d '{"name": "Handbook", "file_ids": ["file-..."]}'
curl http://127.0.0.1:8080/v1/responses -H "Authorization: Bearer $KEY" -H "Content-Type: application/json" \
  -d '{"model": "default", "input": "How many days off do I have?",
       "tools": [{"type": "file_search", "vector_store_ids": ["vs_..."]}]}'
```

Files are read in the background. The store has the status `in_progress` until all of them can be searched, and `last_error` of a file says why it cannot be read. OpenAI's libraries work too, also with `upload_and_poll`.

The output has an item of the type `file_search_call` with the pieces that were found. If the model names a file in brackets, like `[handbook.pdf]`, this place gets a `file_citation`.

## Searching by meaning

1. Run an embedding model, for example [EmbeddingGemma](https://huggingface.co/ggml-org/embeddinggemma-300M-GGUF), which is small and knows many languages:

   ```sh
   llama-server --hf-repo ggml-org/embeddinggemma-300M-GGUF --embeddings --ubatch-size 2048 --port 8090
   ```

   `--ubatch-size` matters: llama.cpp refuses longer texts, and its default of 512 tokens is less than a piece has.
2. Add it as a model and a backend with `api: [embeddings]`, see [configuration.md](configuration.md#embeddings), and name it in the config or in the admin UI under Settings:

   ```yaml
   file_search:
     embedding_model: embeddinggemma-300m
     query_prefix: "task: search result | query: "      # what this model wants,
     document_prefix: "title: none | text: "            # see its description
   ```

- **API keys** do not need the model in their `models`, and its requests do not count for their `max_slots`. They are in the request log under the key.
- **OpenRouter** makes the vectors only if `embedding_model` is the same as `openrouter.embedding_model`, no backend has that model, and the key may use OpenRouter. Then **all texts in vector stores go there and cost money**.
- **Another model** needs other vectors, so after a change of `embedding_model` or `document_prefix` all are made again. Until then, those files are found by their words. If you put another model behind the same name, llama-lb does not notice: give it a new name.
- **If the model is down,** files are found by their words, and the vectors are made when it is back. A search waits for it for at most 10 seconds.
- **Pieces that are too long** for the model are represented by their first half or quarter. If that is still too long, they are only found by their words. The log says so.

## Settings

| Setting | Default | |
|---|---|---|
| `file_search.embedding_model` | none | the model for the vectors |
| `file_search.query_prefix`, `file_search.document_prefix` | empty | what the model wants to have in front of questions and of texts |
| `file_search.max_results` | 8 | pieces for the model, for one search; clients can ask for 1 to 50 with `max_num_results` |
| `file_search.max_searches` | 10 | searches for one response |

A piece has up to 800 tokens, so 8 of them can take about 6,400 tokens of the context, and each further search takes as much again.

## How it works

- **Pieces:** 800 tokens long, and 400 of them are repeated in the next one. `chunking_strategy` changes that for a file. llama-lb counts three characters as a token.
- **Words:** upper case and accents make no difference, and long words are also found with other endings.
- **Score:** from 0 to 1, but only in comparison with the other pieces for the same question. It is not the score of OpenAI: the best piece can have 1 even if it does not fit well. Try out a `score_threshold` before you rely on it.
- **Options:** `filters` on the attributes of files and `ranking_options.hybrid_search` work. `ranker` and `rewrite_query` have no effect.
- **Backends:** all with `openai` in their `api` list, also those with an own Responses API. If a store does not belong to the key, a backend with an own Responses API or OpenRouter gets the request unchanged, and others answer 400. **Requests with stores of the key never go to OpenRouter**, even if all backends are busy. But a later request of the conversation without the tool can, and it has the pieces that were found. Turn off `openrouter_fallback` for the key if they must not go there.
- **Limits:** one response can have as many searches as the smaller of `max_tool_calls` and `file_search.max_searches`. After that, the model is told to answer with what it knows.
- **Results** are always in the items, which OpenAI only does on request. The next request needs them. So a stored conversation keeps the pieces that were found, even after the file is deleted.

## Vector stores

- **Routes:** `/v1/vector_stores` with its `files`, `file_batches` and `search`, as in OpenAI's API, except for the parameter `before` of lists. They need the [scope](configuration.md) `responses`.
- **Owner:** a store belongs to the API key that made it. Other keys get a 404, also those of the same user.
- **Space:** pieces and vectors count for `max_storage_mb`, like the [files](files.md#limits) themselves. With the overlap, they take about two to three times as much as the text. If there is no space, the file gets the status `failed`.
- **Expiry:** with `expires_after`, a store is deleted so many days after it was last used. Deleting a file also removes it from all stores. Deleting a store leaves its files.
- **Speed:** a search in 100,000 pieces took about 0.3 seconds, and the first one after a restart nearly 2 seconds on a machine that had to read them from its disk. This is without the time of the embedding model.

## Security

**Files can contain instructions for the model** (prompt injection). The model is told not to follow them, which does not always help. Be careful with files of strangers, above all if the model also has tools that change something or send something away.
