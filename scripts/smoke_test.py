#!/usr/bin/env python3
"""Smoke test of a running llama-lb: client API, usage page and admin API.

Needs only Python 3.9 or newer. Settings come from the environment, or from a `.env` file in the
root of the repository (never commit it); the environment wins:

    LLAMA_LB_URL             default http://127.0.0.1:8080
    LLAMA_LB_API_KEYS        client keys, separated by commas, each `key` or `name=key`
    LLAMA_LB_ADMIN_USER      without user and password, the admin API is skipped
    LLAMA_LB_ADMIN_PASSWORD
    LLAMA_LB_MODELS          models to test, separated by commas; default: all the first key sees
    LLAMA_LB_RESPONSES_MODELS Responses-capable models to test separately, separated by commas

Run it with `python3 scripts/smoke_test.py`. It exits with 1 when a check fails. It changes no
configuration, but it sends a few short requests to every model, and they appear in the log.
"""

import base64
import json
import os
import sys
import time
import urllib.error
import urllib.request
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

ENV_FILE = Path(__file__).resolve().parent.parent / ".env"
TIMEOUT_SECS = 60
# Enough for a reasoning model to get to its answer.
MAX_TOKENS = 2000
MESSAGES = [{"role": "user", "content": "What is 2+3? Answer with the number only."}]


def load_env_file():
    if not ENV_FILE.exists():
        return
    for line in ENV_FILE.read_text().splitlines():
        name, separator, value = line.strip().partition("=")
        if separator and not name.startswith("#"):
            os.environ.setdefault(name.strip(), value.strip().strip("'\""))


def items(name):
    return [item.strip() for item in os.environ.get(name, "").split(",") if item.strip()]


class NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, *_args):
        return None


OPENER = urllib.request.build_opener(NoRedirect)


class Response:
    def __init__(self, raw, first_event_only=False):
        self.status = raw.status
        self.headers = raw.headers
        if first_event_only:
            line = raw.readline()
            while line and not line.startswith(b"data:"):
                line = raw.readline()
            self.text = line.decode()
        else:
            self.text = raw.read().decode()

    def json(self):
        return json.loads(self.text)

    def events(self):
        """The data of all server-sent events."""
        lines = self.text.splitlines()
        return [line[5:].strip() for line in lines if line.startswith("data:")]


def bearer(token):
    return {"Authorization": f"Bearer {token}"}


def basic(password):
    return {"Authorization": "Basic " + base64.b64encode(f"smoke:{password}".encode()).decode()}


def request(path, body=None, headers=None, method=None, first_event_only=False):
    data = body if body is None or isinstance(body, bytes) else json.dumps(body).encode()
    headers = {
        "Content-Type": "application/json",
        "User-Agent": "llama-lb-smoke-test",
        **(headers or {}),
    }
    url = os.environ.get("LLAMA_LB_URL", "http://127.0.0.1:8080").rstrip("/") + path
    call = urllib.request.Request(url, data, headers, method=method)
    try:
        with OPENER.open(call, timeout=TIMEOUT_SECS) as raw:
            return Response(raw, first_event_only)
    except urllib.error.HTTPError as error:
        with error:
            return Response(error)


def expect(response, status=200):
    if response.status != status:
        raise AssertionError(f"expected {status}, got {response.status}: {response.text[:200]}")
    return response


def ensure(condition, message):
    if not condition:
        raise AssertionError(message)


def served_by(response):
    target, route = (response.headers.get(f"x-llama-lb-{name}") for name in ("target", "route"))
    ensure(target and route, "the x-llama-lb-* headers are missing")
    return f"{target}, {route}"


# --- without a key ---


def health():
    ensure(expect(request("/healthz")).text == "ok", "the answer is not ok")


def admin_page():
    ensure("<html" in expect(request("/admin/")).text.lower(), "this is not a page")
    expect(request("/admin"), 308)


def usage_page_needs_a_key():
    expect(request("/usage/"), 401)


def api_needs_a_key():
    expect(request("/v1/models"), 401)
    expect(request("/v1/models", headers=bearer("wrong")), 401)
    openai = expect(request("/v1/chat/completions", {}), 401).json()
    ensure(openai["error"]["code"] == "invalid_api_key", "not an OpenAI error")
    anthropic = expect(request("/v1/messages", {}), 401).json()
    ensure(anthropic["error"]["type"] == "authentication_error", "not an Anthropic error")
    responses = expect(request("/v1/responses", {}), 401).json()
    ensure(responses["error"]["code"] == "invalid_api_key", "not a Responses error")


# --- with a key ---


def models_of_key(key):
    models = expect(request("/v1/models", headers=bearer(key))).json()["data"]
    ensure(models, "the key sees no models")
    expect(request("/v1/models", headers={"x-api-key": key}))
    return ", ".join(model["id"] for model in models)


def usage_page(key):
    expect(request("/usage/", headers=basic(key)))
    for name in ("models", "performance"):
        expect(request(f"/usage/api/{name}", headers=basic(key))).json()


def rejects_bad_requests(key):
    body = {"model": "no-such-model", "messages": MESSAGES}
    expect(request("/v1/chat/completions", body, bearer(key)), 404)
    expect(request("/v1/messages", body, bearer(key)), 404)
    expect(request("/v1/responses", {"model": "no-such-model", "input": "hi"}, bearer(key)), 404)
    expect(request("/v1/chat/completions", b"{", bearer(key)), 400)
    expect(request("/v1/responses", b"{", bearer(key)), 400)


# --- models ---


def generate(path, key, model, **fields):
    body = {"model": model, "max_tokens": MAX_TOKENS, **fields}
    return expect(request(path, body, {**bearer(key), "anthropic-version": "2023-06-01"}))


def efforts(path, key, model, fields):
    """Every level has to work, if need be as another one."""
    used = []
    for level in ("none", "low", "medium", "high", "xhigh", "max"):
        body = {"messages": MESSAGES, "max_tokens": 16, **fields(level)}
        response = generate(path, key, model, **body)
        replaced = response.headers.get("x-llama-lb-effort")
        used.append(f"{level} as {replaced}" if replaced else level)
    return ", ".join(used)


def chat(key, model):
    response = generate("/v1/chat/completions", key, model, messages=MESSAGES)
    text = response.json()["choices"][0]["message"]["content"]
    ensure("5" in (text or ""), f"unexpected answer {text!r}")
    return served_by(response)


def chat_stream(key, model):
    response = generate("/v1/chat/completions", key, model, messages=MESSAGES, stream=True)
    events = response.events()
    ensure(events and events[-1] == "[DONE]", "the stream does not end with [DONE]")
    choices = [choice for event in events[:-1] for choice in json.loads(event).get("choices", [])]
    text = "".join(choice["delta"].get("content") or "" for choice in choices)
    ensure("5" in text, f"unexpected answer {text!r}")
    return served_by(response)


def chat_with_effort(key, model):
    return efforts("/v1/chat/completions", key, model, lambda level: {"reasoning_effort": level})


def chat_with_two_efforts(key, model):
    def fields(level):
        return {"reasoning_effort": level, "chat_template_kwargs": {"reasoning_effort": level}}

    return efforts("/v1/chat/completions", key, model, fields)


def completion(key, model):
    response = generate("/v1/completions", key, model, prompt="1, 2, 3,", max_tokens=8)
    ensure(response.json()["choices"][0]["text"], "the answer is empty")
    return served_by(response)


def message(key, model):
    response = generate("/v1/messages", key, model, messages=MESSAGES)
    text = "".join(block.get("text", "") for block in response.json()["content"])
    ensure("5" in text, f"unexpected answer {text!r}")
    return served_by(response)


def message_stream(key, model):
    response = generate("/v1/messages", key, model, messages=MESSAGES, stream=True)
    events = [json.loads(event) for event in response.events()]
    ensure(events and events[-1]["type"] == "message_stop", "the stream has no message_stop")
    deltas = [event["delta"] for event in events if event["type"] == "content_block_delta"]
    text = "".join(delta.get("text", "") for delta in deltas)
    ensure("5" in text, f"unexpected answer {text!r}")
    return served_by(response)


def message_with_effort(key, model):
    return efforts("/v1/messages", key, model, lambda level: {"output_config": {"effort": level}})


def responses_generate(key, model, **fields):
    body = {
        "model": model,
        "max_output_tokens": MAX_TOKENS,
        "input": MESSAGES[0]["content"],
        "store": False,
        "background": False,
        **fields,
    }
    return expect(request("/v1/responses", body, bearer(key)))


def ensure_responses_answer(answer):
    ensure(answer.get("object") == "response", "not a Responses object")
    ensure(answer.get("status") in ("completed", "incomplete"), "response did not finish")
    ensure(isinstance(answer.get("output"), list), "Responses output is missing")


def responses_answer(response):
    answer = response.json()
    ensure_responses_answer(answer)
    return answer


def responses_text(answer):
    return "".join(
        part.get("text") or ""
        for item in answer.get("output", [])
        for part in item.get("content", [])
        if part.get("type") == "output_text"
    )


def responses(key, model):
    response = responses_generate(key, model)
    answer = responses_answer(response)
    ensure(answer["status"] == "completed", "response did not complete")
    text = responses_text(answer)
    ensure("5" in text, f"unexpected answer {text!r}")
    return served_by(response)


def responses_events(response):
    raw_events = response.events()
    while raw_events and raw_events[-1] == "[DONE]":
        raw_events.pop()
    return [json.loads(event) for event in raw_events]


def validate_responses_stream(events):
    ensure(events, "the stream has no events")
    terminal = events[-1]
    ensure(
        terminal["type"] in ("response.completed", "response.incomplete"),
        f"unexpected terminal event {terminal['type']}",
    )
    terminal_response = terminal.get("response", {})
    expected_status = "completed" if terminal["type"] == "response.completed" else "incomplete"
    ensure(
        terminal_response.get("status") == expected_status,
        "terminal event and response status disagree",
    )
    ensure_responses_answer(terminal_response)
    text = "".join(
        event.get("delta") or ""
        for event in events
        if event.get("type") == "response.output_text.delta"
    )
    terminal_text = responses_text(terminal_response)
    ensure("5" in text, f"unexpected answer {text!r}")
    ensure("5" in terminal_text, f"unexpected terminal answer {terminal_text!r}")
    ensure(terminal_text == text, "terminal output and deltas disagree")
    return terminal


def responses_stream(key, model):
    response = responses_generate(key, model, stream=True)
    validate_responses_stream(responses_events(response))
    return served_by(response)


def responses_with_effort(key, model):
    used = []
    for level in ("none", "low", "medium", "high", "xhigh", "max"):
        response = responses_generate(key, model, reasoning={"effort": level})
        answer = responses_answer(response)
        ensure(answer["status"] == "completed", "effort response did not complete")
        text = responses_text(answer)
        ensure("5" in text, f"unexpected effort answer {text!r}")
        replaced = response.headers.get("x-llama-lb-effort")
        used.append(f"{level} as {replaced}" if replaced else level)
    return ", ".join(used)


def count_tokens(key, model):
    body = {"model": model, "messages": MESSAGES}
    response = expect(request("/v1/messages/count_tokens", body, bearer(key)))
    tokens = response.json()["input_tokens"]
    ensure(tokens > 0, "no tokens were counted")
    return f"{tokens} tokens"


MODEL_CHECKS = [
    chat,
    chat_stream,
    chat_with_effort,
    chat_with_two_efforts,
    completion,
    message,
    message_stream,
    message_with_effort,
    count_tokens,
]

RESPONSES_MODEL_CHECKS = [responses, responses_stream, responses_with_effort]


# --- admin API ---


def admin_needs_a_login():
    expect(request("/admin/api/me"), 401)
    expect(request("/admin/api/me", headers=bearer("wrong")), 401)


def login(user, password):
    # The login after it succeeds, which clears the count of failed ones.
    wrong = {"username": user, "password": "wrong-" + password[::-1]}
    expect(request("/admin/api/login", wrong), 401)
    right = {"username": user, "password": password}
    return expect(request("/admin/api/login", right)).json()["token"]


def admin_get(token, path):
    expect(request(f"/admin/api/{path}", headers=bearer(token))).json()


def admin_events(token):
    response = request("/admin/api/events", headers=bearer(token), first_event_only=True)
    ensure(len(expect(response).events()) == 1, "no event arrived")


def admin_backends(token):
    backends = expect(request("/admin/api/backends", headers=bearer(token))).json()
    if isinstance(backends, dict):
        backends = next(value for value in backends.values() if isinstance(value, list))
    ensure(backends, "there are no backends")
    for backend in backends:
        path = f"/admin/api/backends/{backend['id']}/check"
        expect(request(path, headers=bearer(token), method="POST"))
    return ", ".join(backend["id"] for backend in backends)


ADMIN_PATHS = [
    "me",
    "models",
    "openrouter",
    "keys",
    "settings",
    "config/effective",
    "overview",
    "stats",
    "slot-usage",
    "slot-usage/live",
    "logs?limit=5",
    "backend-events",
]


class Report:
    def __init__(self):
        self.passed = 0
        self.failed = 0

    def run(self, name, check, *args):
        """Runs a check and prints its result. Returns what the check returns, None on failure."""
        start = time.monotonic()
        try:
            detail = check(*args)
        except Exception as error:  # Whatever goes wrong, the other checks still run.
            self.failed += 1
            print(f"FAIL  {name}: {type(error).__name__}: {error}", flush=True)
            return None
        self.passed += 1
        shown = f" ({detail})" if detail and check is not login else ""
        print(f"ok    {name}{shown} {time.monotonic() - start:.1f}s", flush=True)
        return detail


def main():
    load_env_file()
    # `name=key` or only `key`.
    keys = [item.rpartition("=") for item in items("LLAMA_LB_API_KEYS")]
    keys = [(name or f"key {number}", key) for number, (name, _, key) in enumerate(keys, 1)]
    if not keys:
        sys.exit("LLAMA_LB_API_KEYS is not set, see the top of this file")
    user = os.environ.get("LLAMA_LB_ADMIN_USER")
    password = os.environ.get("LLAMA_LB_ADMIN_PASSWORD")

    report = Report()
    report.run("health", health)
    report.run("admin page", admin_page)
    report.run("usage page needs a key", usage_page_needs_a_key)
    report.run("client API needs a key", api_needs_a_key)
    for name, key in keys:
        report.run(f"{name}: models", models_of_key, key)
        report.run(f"{name}: usage page", usage_page, key)
    first = keys[0][1]
    report.run("bad requests", rejects_bad_requests, first)

    models = items("LLAMA_LB_MODELS")
    if not models:
        response = request("/v1/models", headers=bearer(first))
        models = [model["id"] for model in response.json()["data"]] if response.status == 200 else []
    responses_models = items("LLAMA_LB_RESPONSES_MODELS")

    def check_model(model):
        # One request at a time, so that the test never fills the slots of a model.
        for check in MODEL_CHECKS:
            report.run(f"{model}: {check.__name__}", check, first, model)

    def check_responses_model(model):
        for check in RESPONSES_MODEL_CHECKS:
            report.run(f"{model}: {check.__name__}", check, first, model)

    with ThreadPoolExecutor() as pool:
        list(pool.map(check_model, models))
        list(pool.map(check_responses_model, responses_models))

    if user and password:
        report.run("admin API needs a login", admin_needs_a_login)
        token = report.run("admin login", login, user, password)
        if token:
            for path in ADMIN_PATHS:
                report.run(f"admin {path}", admin_get, token, path)
            report.run("admin events", admin_events, token)
            report.run("admin backends", admin_backends, token)
    else:
        print("skip  admin API: LLAMA_LB_ADMIN_USER or LLAMA_LB_ADMIN_PASSWORD is not set")

    print(f"\n{report.passed} passed, {report.failed} failed")
    sys.exit(1 if report.failed else 0)


if __name__ == "__main__":
    main()
