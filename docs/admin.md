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
