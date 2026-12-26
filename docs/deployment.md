# Deployment

llama-lb is one binary with one SQLite database. The image runs without root and has no shell.

## Docker Compose

In an empty directory:

```sh
mkdir config
curl -fsSL -o config/config.yaml https://raw.githubusercontent.com/vildibald/llama-lb/main/config.example.yaml
echo "LLAMA_LB_SECRET=$(openssl rand -base64 32)" > .env
chmod 600 .env
```

Edit `config/config.yaml`: put in your models and backends, and remove the parts you do not need. The number of `slots` has to be what the engine is started with. See [configuration.md](configuration.md). The file must be readable for other users, because the container runs as user 65532; put keys into `.env` and use them as `${NAME}`.

`compose.yaml`:

```yaml
services:
  llama-lb:
    image: ghcr.io/vildibald/llama-lb:latest
    container_name: llama-lb
    restart: unless-stopped
    ports:
      - 127.0.0.1:8080:8080        # for a reverse proxy on this machine
    env_file: .env
    environment:
      LLAMA_LB_CONFIG: /config/config.yaml
    volumes:
      - ./config:/config:ro        # the directory, so that a replaced file is noticed
      - data:/data
    stop_grace_period: 5m          # lets running answers finish

volumes:
  data:
```

Check the config, start, and create an admin and an API key:

```sh
docker compose run --rm llama-lb config check
docker compose up -d
docker exec -it llama-lb llama-lb admin add NAME
docker exec llama-lb llama-lb apikey create --name laptop
```

Try it with the key, which works after two seconds at the latest:

```sh
curl http://127.0.0.1:8080/v1/chat/completions -H "Authorization: Bearer $KEY" \
  -d '{"model": "default", "messages": [{"role": "user", "content": "Hello"}]}'
```

The admin UI is at `/admin/`. Browsers keep its session cookie only over HTTPS or on `localhost`, so for access from other machines a reverse proxy with TLS is needed.

After a change of `config.yaml`: `docker kill -s HUP llama-lb`, and look for errors with `docker logs llama-lb`.

## Reverse proxy

Answers are streamed and can take minutes, so the proxy must not buffer them or give up early. It should set `X-Forwarded-For`, and its address belongs into `server.trusted_proxies`. A proxy on the Docker host has an address of the Docker network, usually within `172.16.0.0/12`.

Caddy (sets `X-Forwarded-For`, `X-Forwarded-Host` and `X-Forwarded-Proto` by default, and keeps the `Host` header):

```
llm.example.com {
	reverse_proxy 127.0.0.1:8080 {
		flush_interval -1
	}
}
```

nginx:

```nginx
server {
    listen 443 ssl;
    server_name llm.example.com;
    ssl_certificate     /etc/ssl/llm.example.com.pem;
    ssl_certificate_key /etc/ssl/llm.example.com.key;

    client_max_body_size 32m;      # server.max_body_mb

    location / {
        proxy_pass http://127.0.0.1:8080;
        proxy_http_version 1.1;
        proxy_set_header Host $host;
        proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;
        proxy_set_header X-Forwarded-Proto $scheme;
        proxy_buffering off;
        proxy_read_timeout 1h;
        proxy_send_timeout 1h;
    }
}
```

Below a sub-path, such as `https://example.com/llm/`, set `server.public_base_path: /llm` when the proxy passes the path on. When the proxy removes the path, set `server.public_url: https://example.com/llm` instead: the server cannot tell the path was stripped, and the [client setup scripts](install-clients.md) would otherwise send keys to the bare host.

The proxy's address belongs into `server.trusted_proxies` so that `X-Forwarded-Proto` is believed, and the proxy must preserve the `Host` header (or `server.public_url` must be set). That matters for the [client setup scripts](install-clients.md): without a trusted `https` signal (or an explicit `server.public_url`), a plain-`http` origin is refused, since the scripts would send the API key in cleartext.

To offer only the client API to the internet, let the proxy pass on `/v1/` alone. `/`, `/admin/` and `/usage/` are then only reachable from inside.

## Operation

- `/healthz` answers `ok` while the server runs. The image has a health check that uses it.
- On `SIGTERM`, llama-lb takes no new requests and lets the running ones finish.
- **Update:** `docker compose pull && docker compose up -d`. The database is migrated at the start.
- **Backup:** the volume `data` and `.env`. Stop the container before copying the database, or use `sqlite3 llama-lb.sqlite ".backup copy.sqlite"`. Without the secret, the provider keys in the database cannot be read.
- Run one instance only: slots are counted in memory, and two instances would not know of each other's requests.

## Load test

`make load-test` sends 40,000 requests from 64 clients to a mock backend, first directly and then through llama-lb. Everything runs in one process on one machine, so the numbers are a comparison and not a limit. It also checks that every request is in the log and in the slot usage, and that no slot stays in use.

On a laptop with a Core Ultra 7 258V, with a mock that takes 5 ms per answer:

| | Requests per second | Median | p99 |
|---|---|---|---|
| Whole answers, direct | 9,410 | 6.8 ms | 8.4 ms |
| Whole answers, llama-lb | 8,611 | 7.3 ms | 9.7 ms |
| Streams, direct | 7,132 | 8.9 ms | 11.0 ms |
| Streams, llama-lb | 6,849 | 9.2 ms | 11.8 ms |

llama-lb adds about half a millisecond per request. Beyond roughly 10,000 requests per second, the log may skip requests rather than slow them down.
