# Administration

## Command line

Every command takes `--config` or `LLAMA_LB_CONFIG` to find the database. In Docker, run them in the container: `docker exec -it llama-lb llama-lb admin add viliam`.

| Command | |
|---|---|
| `llama-lb admin add NAME` | add a user of the admin UI |
| `llama-lb admin passwd NAME` | change the password |
| `llama-lb admin disable NAME`, `enable NAME` | lock a user out, or let them in again |
| `llama-lb admin remove NAME` | delete a user |
| `llama-lb admin list` | |
| `llama-lb apikey create --name NAME` | create an API key and print it once |
| `llama-lb apikey list` | |
| `llama-lb apikey revoke ID` | disable a key |

`admin add` and `admin passwd` ask for a password of at least 12 characters. When the input is a pipe, they read it from the first line. `passwd`, `disable` and `remove` also end all sessions of that user.

`apikey create` also takes `--models model-a,model-b`, `--openrouter-account` and `--openrouter-model`. Only a hash of the key is stored, so a lost key has to be replaced. A running server accepts new keys and rejects revoked ones within two seconds.

## Admin API

The admin API is under `/admin/api`. `POST /admin/api/login` with `{"username": …, "password": …}` returns a token for scripts, to be sent as `Authorization: Bearer`, and sets a cookie for browsers. A session lasts `security.jwt_ttl_hours`. After five failed logins from one address, that address has to wait 15 minutes.

The cookie is only sent over HTTPS, or to `localhost`. Behind a reverse proxy, set `server.trusted_proxies`, or all clients share the address of the proxy and with it the login limit. Changes made with the cookie need the header `X-Requested-With: llama-lb`.
