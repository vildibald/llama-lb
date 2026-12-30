# Files

Clients of the [Responses API](responses.md) can send files to any text model. Engines do not read files, so llama-lb gives the model their text. It can also keep files for clients, like OpenAI's Files API, and let models [search in them](file-search.md).

## Sending a file in a request

This works with every API key that may use `/v1/responses`, and stores nothing by itself:

```sh
curl http://127.0.0.1:8080/v1/responses -H "Authorization: Bearer $KEY" -H "Content-Type: application/json" -d @- <<EOF
{"model": "default", "input": [{"role": "user", "content": [
  {"type": "input_file", "filename": "report.pdf", "file_data": "data:application/pdf;base64,$(base64 -w0 report.pdf)"},
  {"type": "input_text", "text": "Summarize this."}
]}]}
EOF
```

A request with `store: true` is stored with the whole file, see [responses.md](responses.md#retention-and-maintenance). It is better to upload files for conversations. llama-lb only reads such a file for backends without a Responses API of their own. Others, and OpenRouter, get it as it is.

## Uploading files

1. Turn on `files` for the API key, on the API keys page or in the config. It is off by default. For a key of a standard user, the limits of the user need it too.
2. Upload the file, and use its id:

   ```sh
   curl http://127.0.0.1:8080/v1/files -H "Authorization: Bearer $KEY" -F purpose=user_data -F file=@report.pdf
   curl http://127.0.0.1:8080/v1/responses -H "Authorization: Bearer $KEY" -H "Content-Type: application/json" \
     -d '{"model": "default", "input": [{"role": "user", "content": [
       {"type": "input_file", "file_id": "file-..."}, {"type": "input_text", "text": "Summarize this."}]}]}'
   ```

If the model may [run code](code-interpreter.md), it can also work with the files themselves, and with those that have no text.

Pictures can be uploaded too, and used with their `file_id` in an `input_image` or a `computer_screenshot`. They have to be PNG, JPEG, WebP or GIF.

- **Routes:** `POST` and `GET /v1/files`, `GET` and `DELETE /v1/files/{id}`, and `GET /v1/files/{id}/content`. They need the [scope](configuration.md) `responses` as well. OpenAI's libraries work with them, but not uploads in parts (`/v1/uploads`).
- **Owner:** a file belongs to the API key that uploaded it. Other keys get a 404, also those of the same user.
- **Purpose:** has to be one that OpenAI has, but makes no difference. All files can be downloaded again, always as a download and never as a page of the browser.
- **Expiry:** with `expires_after[anchor]=created_at` and `expires_after[seconds]` from 3600 to 2592000, a file is deleted after that time. Otherwise it stays until it is deleted. `retention.responses_days` does not apply to files.
- **Deleted files:** a stored conversation goes on without them, and the model is told that the file is no longer available. What the model has already said or thought about the file stays in the conversation. In a new message, a file that is not there gets a 400.

## Limits

| Setting | Default | |
|---|---|---|
| `files.max_file_mb` | 32 | for one file, at most 512 |
| `files.max_storage_mb` | 1024 | for all files of an API key, and what [vector stores](file-search.md) make of them |
| `max_storage_mb` of an API key | none | replaces the default for this key |
| `max_storage_mb` of a user | none | for all keys of a standard user together |

All keys of a standard user share the space of the user, or `files.max_storage_mb` if the user has no limit. So new keys do not bring more space. The pages of the API keys show how much a key uses. Files of a request that are not uploaded count for `server.max_body_mb` instead. A reverse proxy may have a smaller limit of its own.

**Disk space:** files are in the database, which grows with them. It does not shrink after files are deleted, but uses the space for new ones. The files of a deleted key are deleted within an hour, even if the key is brought back later. A key that is only missing in the YAML file keeps them.

## What the model reads

A file becomes `[File: report.pdf]`, its text and `[End of file]`, also in the results of functions.

| Type | |
|---|---|
| Text, Markdown, code, JSON, CSV | in UTF-8, or in UTF-16 with a byte order mark |
| HTML | without scripts and addresses of links |
| `.docx` | text, tables, footnotes and endnotes; no headers and footers |
| `.pptx` | text, tables and notes of the slides |
| PDF | the text of all pages |

The first bytes decide about the type, and the name only if they do not tell. Pictures inside of documents are left out. These get a 400 that says why: scans without recognized text, files with a password, `.doc` and other old formats, RTF, spreadsheets (save them as CSV), and archives.

- **The whole text** goes to the model, again in every turn of a conversation, and has to fit into its context. If it does not, the client gets the error of the engine.
- **PDF files** have no paragraphs or tables, only places of letters. Text in columns and tables can come out in another order.
- **Text of one file** can have at most 20 MiB, and all files of a request together 128 MiB.

## Security

- **Where contents go:** the text of an uploaded file goes to OpenRouter if a request does, like everything else in it. Turn off `openrouter_fallback` for the key if it must not.
- **Files can contain instructions for the model** (prompt injection), also in text that people do not see. Be careful with files of strangers if the model has tools.
- **Reading files:** llama-lb reads PDF, HTML and Office files in a process of its own, without its config, secrets and environment. It ends after 60 seconds, and can take 1 GiB of memory. Two files are read at the same time, and others wait. The container needs up to 2 GiB of memory for that.
- **Addresses** (`file_url`) are not opened. They get a 400, unless a backend with a Responses API of its own takes the request.
