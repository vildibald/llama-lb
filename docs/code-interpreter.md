# Code interpreter

Clients of the [Responses API](responses.md) can let the model run Python with the tool `code_interpreter`: to calculate, to work with the files of the user, and to give back charts and files. llama-lb does what OpenAI does on its servers, with a sandbox of its own. This is optional: without `code_interpreter.url` in the config, no code runs.

**The code comes from a model, and a model can be misled by what it reads.** So llama-lb never runs it itself, and every API key needs a switch of its own, which is off by default.

## Setting up the sandbox

It needs Linux on x86-64 or ARM and Docker. The folder [`sandbox/`](../sandbox) has what is needed. Copy it to the server and run there:

```sh
echo "SANDBOX_TOKEN=$(openssl rand -hex 32)" > .env
chmod 600 .env
sudo cp apparmor.profile /etc/apparmor.d/llama-lb-sandbox
sudo apparmor_parser -r /etc/apparmor.d/llama-lb-sandbox
docker compose up -d
```

The AppArmor profile is for Ubuntu and Debian. It is that of Docker, with the user namespaces and mounts that gVisor needs, and without a network. On systems without AppArmor, delete the line `apparmor=` from the `compose.yaml` and skip the two commands with `sudo`.

| In the `.env` | Default | |
|---|---|---|
| `SANDBOX_TOKEN` | | what llama-lb has to know, at least 16 characters |
| `SANDBOX_MAX` | 8 | containers at once, for all API keys together |
| `SANDBOX_MAX_MEMORY_MB` | 1024 | memory of one container |
| `SANDBOX_TOTAL_MEMORY` | `4g` | memory of all together |
| `SANDBOX_CPUS` | 2 | CPU cores for all together |
| `SANDBOX_SOCKET_DIR` | the volume `llama-lb-sandbox` | where the socket is |
| `SANDBOX_APPARMOR` | `llama-lb-sandbox` | the AppArmor profile |

The sandbox has no network at all. llama-lb reaches it through a socket file:

- **llama-lb in a container**, as in [deployment.md](deployment.md#docker-compose): add the volume to its `compose.yaml`, and run `docker compose up -d` there.

  ```yaml
  services:
    llama-lb:
      volumes:
        - sandbox:/run/sandbox

  volumes:
    sandbox:
      name: llama-lb-sandbox
      external: true
  ```

- **llama-lb directly on the same machine**: put `SANDBOX_SOCKET_DIR=/srv/llama-lb-sandbox` into the `.env`, with a folder that belongs to the user 1000 and that llama-lb can enter.

### Docker as a snap

The Docker that Ubuntu offers as a snap cannot stop a container with an AppArmor profile of its own: `docker stop`, `docker exec` and the health check fail with `permission denied`. Install Docker [from its own packages](https://docs.docker.com/engine/install/ubuntu/) for the sandbox.

### Rootless Docker

If something breaks out of gVisor and then out of the container, it is an ordinary user of the machine: that of the container. With [rootless Docker](https://docs.docker.com/engine/security/rootless/) under a user of its own, it does not even share a Docker with your other containers. This is a second wall and not needed for the first one:

1. Make a user only for this, and set up rootless Docker for it.
2. Load the AppArmor profile as above, which needs root once.
3. Start the `compose.yaml` as this user, with `SANDBOX_SOCKET_DIR` set to a folder that its container can write to and llama-lb can enter. The volume of one Docker is not visible in the other one, so mount the folder into the container of llama-lb.

Limits of memory and CPU need cgroups v2 with delegation, see the documentation of Docker. This way has not been tried out yet.

## Turning it on

1. Set the address and the token in the config, or in the admin UI under Settings, where the token is stored encrypted:

   ```yaml
   code_interpreter:
     url: unix:/run/sandbox/sandbox.sock
     token: ${SANDBOX_TOKEN}
   ```

2. Turn on `code_interpreter` for the API key, on the API keys page ("Code") or in the config. For a key of a standard user, the limits of the user need it too. For uploaded files, the key also needs `files`.

Try it with the key:

```sh
curl http://127.0.0.1:8080/v1/responses -H "Authorization: Bearer $KEY" -H "Content-Type: application/json" \
  -d '{"model": "default", "input": "What is the 1000th prime number? Use Python.",
       "tools": [{"type": "code_interpreter", "container": {"type": "auto"}}]}'
```

| Setting | Default | |
|---|---|---|
| `code_interpreter.url` | none | address of the sandbox: `unix:` with a path, or `http://` |
| `code_interpreter.token` | none | its `SANDBOX_TOKEN` |
| `code_interpreter.timeout_secs` | 60 | time for one call; after that, the code is interrupted |
| `code_interpreter.max_calls` | 20 | calls for one response |
| `code_interpreter.max_memory_mb` | 1024 | memory that a client can ask for; the sandbox has to allow as much |
| `code_interpreter.max_containers` | 4 | containers of one API key at once |

## What the model can do

It gets a function `python`. Variables, imports and files stay from call to call. NumPy, pandas, SciPy, scikit-learn, SymPy, Matplotlib, Pillow, openpyxl, python-docx and pypdf are installed. There is no internet, so nothing else can be installed. The names of packages are in `sandbox/requirements.in`, to build an image of your own with others.

The client gets a single response. Each call is an item of the type `code_interpreter_call` with the code and its `outputs`: what was printed, and figures of Matplotlib as `data:` URLs. Errors of the code are in the output, and the model can correct them.

- **Files of the user:** those in messages, and `file_ids` of the tool, are in `/mnt/data` under their names. The model also gets their text as [always](files.md), but only about 100,000 bytes from the beginning and end of each, because the code can read the rest. With this tool, files without a text work too, such as `.xlsx` or `.zip`. Pictures in messages are not copied there.
- **Files for the user:** what the code writes to `/mnt/data` gets an id. The text of the answer links it like `sandbox:/mnt/data/report.csv`, and has a `container_file_citation` with the ids of the container and the file, with which clients download it:

  ```sh
  curl http://127.0.0.1:8080/v1/containers/$CONTAINER/files/$FILE/content -H "Authorization: Bearer $KEY" -o report.csv
  ```

- **Containers:** with `"container": {"type": "auto"}`, a container starts with the first call, and later requests of the conversation use it again. `memory_limit` can be `1g`, `4g`, `16g` or `64g`, up to the setting. A client can also make one with `POST /v1/containers` and give its id as `container`.
- **Time:** a container ends after 20 minutes without use, or earlier with `expires_after`. Its files and variables are gone then, so download files soon. An automatic one is replaced and the model is told; the id of an expired one gets a 400. The same happens when the sandbox restarts.
- **Backends:** all with `openai` in their `api` list, also those with an own Responses API. If there is no sandbox or the key may not use it, such a backend gets the request unchanged, and others answer 400. OpenRouter gets a request only if it names no container or file of llama-lb and no code has run for it yet.
- **Limits:** one response can have as many calls as the smaller of `max_tool_calls` and `code_interpreter.max_calls`, one after the other. The client gets up to 100 kB of output and 8 figures of a call, the model at most 20,000 bytes of it. With too many containers, the automatic one of the key that was not used for the longest time ends, but none that is at work or that a client has made.
- **Names:** a client cannot have a function of its own named `python` in the same request.

## Containers

Clients of the API key that made a container can work with it. For others, it does not exist. The [API reference](admin.md) has the details.

| | |
|---|---|
| `POST /v1/containers` | make one: `name`, `memory_limit`, `expires_after`, `file_ids` |
| `GET /v1/containers`, `GET`, `DELETE /v1/containers/{id}` | expired ones can be seen for a week |
| `POST /v1/containers/{id}/files` | put in a file: a form with `file`, or JSON with `file_id`; up to 64 MiB |
| `GET /v1/containers/{id}/files` | |
| `GET`, `DELETE /v1/containers/{id}/files/{file_id}` | with `/content`, the file itself |

## How safe it is

- Each container is a sandbox of [gVisor](https://gvisor.dev), which is a kernel of its own for the code, so the code does not speak with the kernel of the machine.
- gVisor runs in one Docker container as an ordinary user without any capability, without a network, without the Docker socket, and with a read-only file system. It is not privileged.
- No folder is shared with the code. Files go through a program in the sandbox, and nothing that it says is trusted.
- Memory, time, processes, disk space and output are limited for each sandbox, and memory and CPU again for all together.
- `make test-sandbox` tries to break out in a dozen ways, also in CI.

What remains:

- A mistake in gVisor and in the kernel at the same time could let code out. Keep both up to date: `docker compose pull && docker compose up -d`.
- Containers share the CPU, so one key can slow down the code of others. All keys together can use up `SANDBOX_MAX`.
- Everything the code can read, it can print, and the model gets it. That includes instructions in the files of strangers.

llama-lb does not log code or outputs. Stored responses contain them, with the figures, until `retention.responses_days` is over.

## When code fails

If the sandbox fails, the item has the status `failed`, the model is told, and the response goes on.

| Message | Reason |
|---|---|
| `it took too much memory` | more than the container may have; its files and variables are gone |
| `all sandboxes are in use` | `SANDBOX_MAX` is reached |
| `the sandbox did not answer` | it is not running, or the address or the token is wrong; the log of llama-lb says more |

If its container does not start, `docker logs llama-lb-sandbox` tells why. Without the profile, Docker says `unable to apply apparmor profile`.
