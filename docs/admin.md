# Administration

## Web UI

The admin UI is at `/admin/`. Create a user first with `llama-lb admin add NAME`. It is part of the binary and loads nothing from other servers. It works below a sub-path too.

## Users and roles

| Role | |
|---|---|
| admin | manages everything, including the users |
| standard | issues their own API keys and sees their own usage, nothing else |

Both log in at `/admin/`. An admin adds users on the Users page or with `llama-lb admin add NAME --role standard`. Users that existed before there were roles are admins.

With [single sign-on](oidc.md), users can log in at an OpenID Connect provider instead. Their password and role are then set there, and not here.

An admin can limit a standard user: the models, the number of slots, the fallback to other models and to OpenRouter, and the OpenRouter account and model. Without limits, a user may use everything except the web search and [MCP servers](mcp-servers.md), which have to be allowed. The limits apply to all keys of the user, and a change applies at once:

- The number of slots is shared by all keys of the user, so more keys do not give more slots.
- A user can restrict a key further, but not beyond the limits. A key for all models means all that the user may use.
- The OpenRouter account and model are set for the user only, not for a key.

The keys belong to the user. Disabling the user stops them and enabling brings them back. Deleting the user deletes them for good, while the request history stays. To block a user, disable the user and not a key, because users can enable their own keys and issue new ones.

Keys that an admin creates belong to nobody, and these limits do not apply to them, unless the admin chooses a user for the key on the API keys page. That also works for existing keys, except those of the YAML file.

## Usage page for API key holders

At `/usage/`, holders of an API key can see how many slots of each model are in use, and the speeds of their own requests. The browser asks for a login: the password is the API key, the username can be anything or empty. The login form at `/admin/`, where `/` leads too, also takes the name of a key with the key as the password, and then opens this page. The page does not name other keys or the backends. The totals include everyone's requests, though, so a holder can work out how much all others use together.

Requests are kept for `retention.request_log_days`, so the page does not go back further than that.

The browser sends the key with every request, so offer the page over HTTPS only.

## Command line

Every command takes `--config` or `LLAMA_LB_CONFIG` to find the database. In Docker, run them in the container: `docker exec -it llama-lb llama-lb admin add viliam`.

| Command | |
|---|---|
| `llama-lb admin add NAME` | add an admin, or another user with `--role standard` |
| `llama-lb admin role NAME ROLE` | make a user `admin` or `standard` |
| `llama-lb admin passwd NAME` | change the password |
| `llama-lb admin unlink NAME` | let a user of the [single sign-on](oidc.md) log in with a password again |
| `llama-lb admin disable NAME`, `enable NAME` | lock a user out and stop their API keys, or undo that |
| `llama-lb admin remove NAME` | delete a user and their API keys |
| `llama-lb admin list` | |
| `llama-lb apikey create --name NAME` | create an API key and print it once |
| `llama-lb apikey list` | |
| `llama-lb apikey revoke ID` | disable a key |

`admin add`, `admin passwd` and `admin unlink` ask for a password of at least 12 characters. When the input is a pipe, they read it from the first line. `passwd`, `unlink`, `role`, `disable` and `remove` also end all sessions of that user.

`apikey create` also takes `--models model-a,model-b`, `--openrouter-account`, `--openrouter-model`, `--max-slots`, `--scopes chat,images` and `--expires-at 2027-01-01T00:00:00Z`; [configuration.md](configuration.md) lists the scopes. Only a hash of the key is stored, so a lost key has to be replaced. A running server accepts new keys and rejects revoked ones within two seconds.

## Admin API

The admin API is under `/admin/api`. `POST /admin/api/login` with `{"username": …, "password": …}` returns a token for scripts, to be sent as `Authorization: Bearer`, and sets a cookie for browsers. A session lasts `security.jwt_ttl_hours`. After five failed logins from one address, that address has to wait 15 minutes. With the name of an API key and the key as the password, the answer is only `{"redirect": "../usage/"}`, without a session. Users of the [single sign-on](oidc.md) have no password here, so a script needs another user.

The cookie is only sent over HTTPS, or to `localhost`. Behind a reverse proxy, set `server.trusted_proxies`, or all clients share the address of the proxy and with it the login limit. Changes made with the cookie need the header `X-Requested-With: llama-lb`.

Backends, models, OpenRouter accounts, MCP servers and API keys can be listed, created, changed and deleted under `/admin/api/backends`, `models`, `openrouter`, `mcp-servers` and `keys`; `/admin/api/settings` has the global settings. A change applies at once. If the resulting configuration is invalid, the answer lists the problems and nothing changes.

`/admin/api/users` manages the users in the same way, and `POST /admin/api/users/{id}/password` sets the password of another user. Admins cannot disable, demote or delete themselves there. `users/sync` and `users/import` work with the accounts of [Rauthy](oidc.md), and `keys` takes `user` to give a key to a user.

To rotate a key, create a new one, switch the program over, and delete the old one. `expires_at` on the old key ends it even if that is forgotten. It must be in the future when it is set, and null removes it. Users can set `scopes` and `expires_at` of their own keys under `my/keys`.

Standard users can only use `me`, `password`, `move`, `logout` and what is under `/admin/api/my`: `my/keys` for their own API keys, `my/usage/models` and `my/usage/performance` for their usage. Everything else answers 403.

Changes are stored in the database and win over the YAML file, field by field. `origin.overridden` lists the changed fields, and `POST …/{id}/reset` brings back the values of the file, with `?field=` for one field only. Provider keys can be set but not read, and a new API key is shown once. `/admin/api/config/effective` is the configuration in use, with secrets masked, and `/admin/api/config/diff` what differs from the YAML file. The UI shows that with "Diff" on an entry and "Compare with YAML" in the settings.

For monitoring, there are `overview` with the current slots, health and speeds of the last five minutes, and `events` with the same every two seconds as server-sent events. `stats` has the speeds over time, `logs` the requests and `backend-events` the outages. Times are Unix milliseconds. `stats` takes `from`, `to`, `step`, `target` and `model`; `logs` takes `key`, `target`, `model`, `route`, `status`, `from`, `to` and `limit`, and `before` with the `next` of the previous page. `logs/stream` sends only entries newer than `after` as server-sent events, for the live log page.

`throughput` has summed speeds: the speeds of requests that ran at the same moment are added, averaged over the time at least one ran. It takes `from`, `to`, `step`, `by` (`backend` or `model`) and `model`. It is computed from the request log, so it goes back `retention.request_log_days`. The dashboard shows the same over the last five minutes, and the Performance page has it as "Summed" on the speed charts.

A backend card on the dashboard shows the requests in its slots with their numbers so far. Speeds marked ≈ are estimated by llama-lb. Requests without streaming report them only when they end.

`slot-usage/live` shows which API key holds how many slots right now, and `slot-usage` the history: average and peak slots, slot-hours and requests per key, backend and serving model. It takes `from`, `to`, `step`, `key`, `backend` and `model`. Averages include idle time, and steps without any use are left out. OpenRouter has no slots, so its requests are not part of it.

Per-slot prompt tokens are shown as soon as the engine reports usage — during prefill for Radiance, Basalt, Strata and llama.cpp OpenAI streams (`return_progress`/`prompt_progress`), and early for Anthropic streams (`message_start`), but only at the end for other engines and formats. A `–` while a request is running is therefore expected, not a bug.

## API documentation

The OpenAPI document is at `/openapi.json`, with a Swagger UI at `/docs/`, linked at the top of the admin UI and the usage page. The document covers the client API, the Responses and conversation endpoints, this admin API and the usage API. Client request and response bodies follow the upstream OpenAI and Anthropic specifications, linked from each operation. The description at its top lists the routes that the document leaves out on purpose, such as the pages of the web UI. The Swagger UI assets are embedded in the binary; nothing is loaded from other servers.
