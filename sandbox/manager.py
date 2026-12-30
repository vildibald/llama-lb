"""Starts and ends sandboxes for llama-lb, and passes code and files on to them.

Each container of the Responses API is a sandbox of gVisor, which has a kernel of its own, no network
and no folder of the host. What comes out of it is not trusted here: a sandbox that does not keep to
the protocol is ended.
"""

import hmac
import http.client
import http.server
import json
import os
import queue
import re
import shutil
import signal
import socket
import socketserver
import struct
import subprocess
import sys
import threading
import time
import urllib.parse
import uuid

RUNSC = "/opt/gvisor/runsc"
ROOTFS = "/rootfs"
WORK = "/work"
LISTEN = os.environ.get("SANDBOX_LISTEN", "unix:/run/sandbox/sandbox.sock")

MAX_HEAD = 1 << 16
# Of what a sandbox answers, such as a file or the pictures of a call.
MAX_ANSWER = 64 << 20
MAX_BODY = 64 << 20
MAX_PROCESSES = 128
START_SECS = 30
FILE_SECS = 30
# What the sandbox itself gets on top of the time for the code, to interrupt it.
GRACE = 15
ID = re.compile(r"[A-Za-z0-9_-]{1,64}")


class Failure(Exception):
    def __init__(self, status, message):
        super().__init__(message)
        self.status = status
        self.message = message


def number(name, default):
    return int(os.environ.get(name) or default)


def config(memory):
    """The OCI config of a sandbox with that many bytes of memory."""
    # Files are in memory too. They count, so they cannot get all of it.
    size = f"size={memory // 2}"

    def tmpfs(path, *options):
        return {
            "destination": path,
            "type": "tmpfs",
            "source": "tmpfs",
            "options": ["nosuid", "nodev", *options],
        }

    # Below the limit at which the sandbox is ended, most programs get an error that they can tell.
    limits = {"NOFILE": 1024, "NPROC": MAX_PROCESSES, "AS": memory + (1 << 30), "CORE": 0}
    return {
        "ociVersion": "1.0.0",
        "process": {
            "user": {"uid": 1000, "gid": 1000},
            "args": ["/usr/local/bin/python3", "/opt/runner/runner.py"],
            "env": [
                "PATH=/usr/local/bin:/usr/bin:/bin",
                "HOME=/tmp",
                "LANG=C.UTF-8",
                "PYTHONDONTWRITEBYTECODE=1",
                "IPYTHONDIR=/tmp/.ipython",
                "MPLBACKEND=module://matplotlib_inline.backend_inline",
                "MPLCONFIGDIR=/tmp/.matplotlib",
                # Each thread takes address space.
                "OPENBLAS_NUM_THREADS=2",
                "OMP_NUM_THREADS=2",
            ],
            "cwd": "/",
            "capabilities": {
                kind: [] for kind in ("bounding", "effective", "inheritable", "permitted")
            },
            "noNewPrivileges": True,
            "rlimits": [
                {"type": f"RLIMIT_{name}", "hard": limit, "soft": limit}
                for name, limit in limits.items()
            ],
        },
        "root": {"path": ROOTFS, "readonly": True},
        "hostname": "sandbox",
        "mounts": [
            {"destination": "/proc", "type": "proc", "source": "proc"},
            tmpfs("/sys", "ro"),
            tmpfs("/tmp", size),
            tmpfs("/dev/shm", size, "mode=1777"),
            tmpfs("/mnt/data", size, "mode=0777"),
        ],
        "linux": {
            "namespaces": [{"type": kind} for kind in ("pid", "network", "ipc", "uts", "mount")]
        },
    }


def runsc(*args):
    # Limits of resources are kept here and by the outer container, as cgroups need more rights.
    return [
        RUNSC,
        "--rootless=true",
        "--network=none",
        f"--root={WORK}/root",
        "--directfs=false",
        "--ignore-cgroups",
        *args,
    ]


class Sandbox:
    def __init__(self, memory, idle_secs, stderr=subprocess.DEVNULL):
        self.memory = memory
        self.idle_secs = idle_secs
        self.name = uuid.uuid4().hex
        self.bundle = f"{WORK}/{self.name}"
        self.used = time.monotonic()
        self.why = None
        self.waiting = {}
        self.next_id = 0
        self.lock = threading.Lock()
        self.write_lock = threading.Lock()
        self.run_lock = threading.Lock()
        os.mkdir(self.bundle)
        with open(f"{self.bundle}/config.json", "w") as file:
            json.dump(config(memory), file)
        self.process = subprocess.Popen(
            runsc("run", f"--bundle={self.bundle}", self.name),
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=stderr,
            env={"PATH": os.environ["PATH"]},
            # If all memory of the outer container is taken, a sandbox ends and not the manager.
            preexec_fn=lambda: open("/proc/self/oom_score_adj", "w").write("1000"),
        )
        threading.Thread(target=self.read, daemon=True).start()
        try:
            self.ask({"op": "list"}, b"", START_SECS)
            self.memory_file = self.find_memory()
        except (Failure, OSError) as error:
            print(f"a sandbox did not start: {error}", file=sys.stderr, flush=True)
            self.end("it did not start")
            raise Failure(500, "the sandbox did not start") from error

    def family(self):
        """The processes of the sandbox outside of it."""
        children = {}
        for pid in filter(str.isdigit, os.listdir("/proc")):
            try:
                with open(f"/proc/{pid}/stat") as file:
                    parent = int(file.read().rpartition(")")[2].split()[1])
                children.setdefault(parent, []).append(int(pid))
            except OSError:
                continue
        found = [self.process.pid]
        for pid in found:
            found += children.get(pid, [])
        return found

    def find_memory(self):
        """The file in which gVisor has all memory of a sandbox."""
        for pid in self.family():
            try:
                for fd in os.listdir(f"/proc/{pid}/fd"):
                    path = f"/proc/{pid}/fd/{fd}"
                    if os.readlink(path).startswith("/memfd:runsc-memory"):
                        return path
            except OSError:
                continue  # Those of the code itself.
        raise Failure(500, "the memory of the sandbox was not found")

    def read(self):
        """Gives the answers of the sandbox to those who wait for them."""
        stream = self.process.stdout
        try:
            while True:
                (length,) = struct.unpack(">I", self.read_exactly(stream, 4))
                if length > MAX_HEAD:
                    raise ValueError
                head = json.loads(self.read_exactly(stream, length))
                size = head["size"]
                if type(size) is not int or not 0 <= size <= MAX_ANSWER:
                    raise ValueError
                data = self.read_exactly(stream, size)
                with self.lock:
                    waiting = self.waiting.pop(head["id"], None)
                if waiting is not None:
                    waiting.put((head, data))
        except (EOFError, ValueError, KeyError, TypeError, RecursionError, OSError):
            self.end("it has ended")

    @staticmethod
    def read_exactly(stream, size):
        data = stream.read(size)
        if len(data) != size:
            raise EOFError
        return data

    def ask(self, request, data, timeout):
        answer = queue.SimpleQueue()
        with self.lock:
            if self.why:
                raise Failure(410, self.why)
            self.next_id += 1
            number = self.next_id
            self.waiting[number] = answer
        self.used = time.monotonic()
        head = json.dumps({**request, "id": number, "size": len(data)}).encode()
        # In a thread, as a sandbox may not read.
        threading.Thread(target=self.write, args=(head, data), daemon=True).start()
        try:
            found = answer.get(timeout=timeout)
        except queue.Empty:
            self.end("it did not answer")
            found = None
        self.used = time.monotonic()
        if found is None:
            raise Failure(500, self.why)
        head, data = found
        if head.get("ok") is not True:
            error = str(head.get("error"))[:200]
            raise Failure(404 if head.get("missing") is True else 400, error)
        return data

    def run(self, code, timeout):
        """Runs code after what runs already, which must not count for its time."""
        if not self.run_lock.acquire(timeout=timeout):
            raise Failure(503, "other code is still running there")
        try:
            return self.ask({"op": "run", "timeout": timeout}, code, timeout + GRACE)
        finally:
            self.run_lock.release()

    def write(self, head, data):
        try:
            with self.write_lock:
                self.process.stdin.write(struct.pack(">I", len(head)) + head + data)
                self.process.stdin.flush()
        except (OSError, ValueError):
            pass  # Whoever waits learns it from `read`.

    def is_idle(self):
        with self.lock:
            return not self.waiting and time.monotonic() - self.used > self.idle_secs

    def takes_too_much(self):
        try:
            return os.stat(self.memory_file).st_blocks * 512 > self.memory
        except OSError:
            return False  # It is ending.

    def end(self, why):
        with self.lock:
            if self.why:
                return
            self.why = why
            waiting, self.waiting = self.waiting, {}
        family = self.family()
        for command in (("kill", self.name, "KILL"), ("delete", "--force", self.name)):
            try:
                subprocess.run(runsc(*command), capture_output=True, timeout=10, check=False)
            except subprocess.TimeoutExpired:
                pass
        for pid in family:
            try:
                os.kill(pid, signal.SIGKILL)
            except OSError:
                pass  # It is gone, as it should be.
        self.process.wait()
        shutil.rmtree(self.bundle, ignore_errors=True)
        for answer in waiting.values():
            answer.put(None)


class Manager:
    def __init__(self):
        self.max_sandboxes = number("SANDBOX_MAX", 8)
        self.max_memory = number("SANDBOX_MAX_MEMORY_MB", 1024)
        self.sandboxes = {}
        self.starting = set()
        self.lock = threading.Lock()

    def create(self, name, memory_mb, idle_secs):
        if not ID.fullmatch(name):
            raise Failure(400, "the id is not valid")
        if not 128 <= memory_mb <= self.max_memory:
            raise Failure(400, f"a sandbox can have 128 to {self.max_memory} MB of memory here")
        with self.lock:
            if name in self.sandboxes or name in self.starting:
                raise Failure(409, "there is a sandbox with this id")
            if len(self.sandboxes) + len(self.starting) >= self.max_sandboxes:
                raise Failure(503, "all sandboxes are in use")
            self.starting.add(name)
        try:
            sandbox = Sandbox(memory_mb << 20, idle_secs)
            with self.lock:
                self.sandboxes[name] = sandbox
        finally:
            with self.lock:
                self.starting.discard(name)

    def get(self, name):
        with self.lock:
            sandbox = self.sandboxes.get(name)
        if sandbox is None:
            raise Failure(410, "there is no such sandbox")
        return sandbox

    def delete(self, name):
        with self.lock:
            sandbox = self.sandboxes.pop(name, None)
        if sandbox is not None:
            sandbox.end("it was deleted")

    def watch(self):
        while True:
            time.sleep(0.05)
            with self.lock:
                sandboxes = list(self.sandboxes.items())
            for name, sandbox in sandboxes:
                if sandbox.takes_too_much():
                    sandbox.end("it took too much memory")
                elif sandbox.is_idle():
                    sandbox.end("it was not used for too long")
                if sandbox.why:
                    self.delete(name)

    def end_all(self):
        with self.lock:
            names = list(self.sandboxes)
        for name in names:
            self.delete(name)


def run_result(data):
    """What the sandbox says about a call, with the types that are expected."""
    try:
        result = json.loads(data)
        return {
            "status": str(result["status"]),
            "logs": str(result["logs"]),
            "images": [str(image) for image in result["images"]],
            "files": checked_files(result["files"]),
            "lost_state": result["lost_state"] is True,
        }
    except (ValueError, KeyError, TypeError, RecursionError) as error:
        raise Failure(502, "the sandbox gave no valid answer") from error


def checked_files(files):
    return [{"path": str(file["path"]), "bytes": int(file["bytes"])} for file in files]


class Handler(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    timeout = 300

    def address_string(self):
        return "client"

    def log_message(self, *args):
        pass

    def handle_request(self):
        # Before anything can fail, as the next request comes after it.
        try:
            size = int(self.headers.get("Content-Length") or 0)
        except ValueError:
            size = -1
        if not 0 <= size <= MAX_BODY or self.headers.get("Transfer-Encoding"):
            self.close_connection = True
            return self.answer(413, {"error": "the request is too large"})
        body = self.rfile.read(size)
        try:
            status, answer = self.route(body)
        except Failure as failure:
            status, answer = failure.status, {"error": failure.message}
        except (ValueError, KeyError, TypeError):
            status, answer = 400, {"error": "the request is not valid"}
        self.answer(status, answer)

    do_GET = do_POST = do_PUT = do_DELETE = handle_request

    def route(self, body):
        path = urllib.parse.urlsplit(self.path).path
        if (self.command, path) == ("GET", "/health"):
            return 200, {"status": "ok"}
        given = self.headers.get("Authorization", "").encode()
        if not hmac.compare_digest(given, f"Bearer {self.server.token}".encode()):
            raise Failure(401, "the token is wrong")
        manager = self.server.manager
        if (self.command, path) == ("POST", "/containers"):
            wanted = json.loads(body)
            manager.create(wanted["id"], int(wanted["memory_mb"]), int(wanted["idle_secs"]))
            return 201, {}
        parts = path.split("/", 4)
        if len(parts) < 3 or parts[:2] != ["", "containers"]:
            raise Failure(404, "there is no such path")
        name, rest = parts[2], parts[3:]
        if (self.command, rest) == ("DELETE", []):
            manager.delete(name)
            return 200, {}
        sandbox = manager.get(name)
        if (self.command, rest) == ("POST", ["run"]):
            wanted = json.loads(body)
            code = wanted["code"].encode(errors="replace")
            return 200, run_result(sandbox.run(code, int(wanted["timeout_secs"])))
        if (self.command, rest) == ("GET", ["files"]):
            try:
                files = checked_files(json.loads(sandbox.ask({"op": "list"}, b"", FILE_SECS)))
            except (ValueError, KeyError, TypeError, RecursionError) as error:
                raise Failure(502, "the sandbox gave no valid answer") from error
            return 200, {"files": files}
        operations = {"GET": "get", "PUT": "put", "DELETE": "delete"}
        if len(rest) == 2 and rest[0] == "files" and self.command in operations:
            request = {"op": operations[self.command], "path": urllib.parse.unquote(rest[1])}
            data = sandbox.ask({**request, "max": MAX_ANSWER}, body, FILE_SECS)
            return 200, data if self.command == "GET" else {}
        raise Failure(404, "there is no such path")

    def answer(self, status, answer):
        is_file = isinstance(answer, bytes)
        data = answer if is_file else json.dumps(answer).encode()
        self.send_response(status)
        self.send_header("Content-Type", "application/octet-stream" if is_file else "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)


class Server(socketserver.ThreadingMixIn, http.server.HTTPServer):
    daemon_threads = True

    def __init__(self, manager, token):
        self.manager = manager
        self.token = token
        if LISTEN.startswith("unix:"):
            path = LISTEN.removeprefix("unix:")
            self.address_family = socket.AF_UNIX
            if os.path.exists(path):
                os.remove(path)  # Of an earlier run.
            super().__init__(path, Handler)
            # llama-lb is another user in another container. The token is what protects it.
            os.chmod(path, 0o666)
        else:
            host, _, port = LISTEN.rpartition(":")
            super().__init__((host, int(port)), Handler)

    def server_bind(self):
        socketserver.TCPServer.server_bind(self)
        self.server_name, self.server_port = "sandbox", 0

    def handle_error(self, request, client_address):
        error = sys.exc_info()[1]
        if not isinstance(error, (ConnectionError, TimeoutError)):
            print(f"a request failed: {error!r}", file=sys.stderr, flush=True)


def is_healthy():
    if LISTEN.startswith("unix:"):
        connection = http.client.HTTPConnection("sandbox", timeout=5)
        connection.sock = socket.socket(socket.AF_UNIX)
        connection.sock.settimeout(5)
        connection.sock.connect(LISTEN.removeprefix("unix:"))
    else:
        connection = http.client.HTTPConnection("127.0.0.1", int(LISTEN.rpartition(":")[2]), timeout=5)
    connection.request("GET", "/health")
    return connection.getresponse().status == 200


def main():
    token = os.environ.pop("SANDBOX_TOKEN", "")
    if len(token) < 16:
        sys.exit("SANDBOX_TOKEN must have at least 16 characters")
    os.makedirs(f"{WORK}/root", exist_ok=True)
    # Better now than when a model needs it. Only here gVisor may tell what is wrong, as later the code
    # of a model could write to the log too.
    try:
        Sandbox(512 << 20, 60, stderr=None).end("it was only a try")
    except Failure:
        sys.exit("gVisor does not start here, see docs/code-interpreter.md")
    manager = Manager()
    threading.Thread(target=manager.watch, daemon=True).start()
    server = Server(manager, token)
    signal.signal(signal.SIGTERM, lambda *_: threading.Thread(target=server.shutdown).start())
    print(f"ready at {LISTEN}, for {manager.max_sandboxes} sandboxes", flush=True)
    server.serve_forever()
    manager.end_all()


if __name__ == "__main__":
    if sys.argv[1:] == ["health"]:
        try:
            sys.exit(not is_healthy())
        except OSError:
            sys.exit(1)
    main()
