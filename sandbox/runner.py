"""Runs in a sandbox: starts Python for the code of a model and gives access to its files.

Speaks with the manager through stdin and stdout. A message is the length of its head (4 bytes), the
head as JSON, and as many bytes as `size` in the head says. The code runs in a process of its own, so
that it can be interrupted, and files can be read while it runs.
"""

import json
import os
import selectors
import shutil
import signal
import struct
import subprocess
import sys
import threading
import time

DATA = "/mnt/data"
MAX_LOGS = 100_000  # bytes
MAX_IMAGES = 8
MAX_IMAGE = 2 << 20
MAX_FILES = 1000
# How long code may take to end after it was interrupted.
GRACE = 3


def read_exactly(stream, size):
    data = stream.read(size)
    if len(data) != size:
        raise EOFError
    return data


def read_message(stream):
    (length,) = struct.unpack(">I", read_exactly(stream, 4))
    head = json.loads(read_exactly(stream, length))
    return head, read_exactly(stream, head.get("size", 0))


def write_message(stream, head, data=b""):
    head = json.dumps({**head, "size": len(data)}).encode()
    stream.write(struct.pack(">I", len(head)) + head + data)
    stream.flush()


class Logs:
    """The beginning and the end of what was printed."""

    def __init__(self):
        self.start = b""
        self.end = b""
        self.left_out = 0

    def add(self, data):
        room = MAX_LOGS // 2 - len(self.start)
        self.start += data[:room]
        self.end += data[room:]
        too_much = len(self.end) - MAX_LOGS // 2
        if too_much > 0:
            self.left_out += too_much
            self.end = self.end[too_much:]

    def text(self):
        if self.left_out == 0:
            return (self.start + self.end).decode(errors="replace")
        start, end = self.start.decode(errors="replace"), self.end.decode(errors="replace")
        return f"{start}\n[... {self.left_out} bytes left out ...]\n{end}"


class Kernel:
    """The Python that keeps its variables."""

    def __init__(self):
        code_out, self.code = os.pipe()
        self.reply, reply_in = os.pipe()
        self.output, output_in = os.pipe()
        self.process = subprocess.Popen(
            [sys.executable, "/opt/runner/kernel.py", str(code_out), str(reply_in)],
            stdin=subprocess.DEVNULL,
            stdout=output_in,
            stderr=output_in,
            pass_fds=(code_out, reply_in),
            cwd=DATA,
            start_new_session=True,
        )
        for fd in (code_out, reply_in, output_in):
            os.close(fd)
        os.set_blocking(self.output, False)
        os.set_blocking(self.reply, False)

    def drain(self, logs):
        """Reads what is there already, but not for ever, as threads may go on printing."""
        for _ in range(64):
            try:
                data = os.read(self.output, 1 << 16)
            except BlockingIOError:
                return
            if not data:
                return
            logs.add(data)

    def run(self, code, timeout):
        logs, reply, status = Logs(), b"", "completed"
        end, interrupted = time.monotonic() + timeout, False
        try:
            with os.fdopen(os.dup(self.code), "wb") as stream:
                stream.write(struct.pack(">I", len(code)) + code)
        except BrokenPipeError:
            pass  # It has ended, which is seen below.
        with selectors.DefaultSelector() as selector:
            selector.register(self.output, selectors.EVENT_READ)
            selector.register(self.reply, selectors.EVENT_READ)
            while not reply.endswith(b"\n"):
                left = end - time.monotonic()
                if left <= 0:
                    if interrupted:
                        self.kill()
                        break
                    interrupted, status = True, "timeout"
                    self.signal(signal.SIGINT)
                    end = time.monotonic() + GRACE
                    continue
                for key, _ in selector.select(left):
                    try:
                        data = os.read(key.fd, 1 << 16)
                    except BlockingIOError:
                        continue
                    if key.fd == self.output:
                        if data:
                            logs.add(data)
                        else:
                            selector.unregister(self.output)
                    elif data:
                        reply += data
                    else:  # It has ended.
                        if status == "completed":
                            status = "ended"
                        self.kill()
                        reply = b"\n"
                        break
                if len(reply) > MAX_IMAGES * MAX_IMAGE * 2:
                    self.kill()
                    status, reply = "ended", b"\n"
        self.drain(logs)
        try:
            answer = json.loads(reply)
            images = [str(image) for image in answer["images"]]
            if status == "completed" and answer["failed"]:
                status = "failed"
        except (ValueError, KeyError, TypeError):
            images = []
        small = [image for image in images if len(image) <= MAX_IMAGE * 4 // 3][:MAX_IMAGES]
        if len(small) < len(images):
            logs.add(f"\n[{len(images) - len(small)} pictures left out: too many or too large]\n".encode())
        return {"status": status, "logs": logs.text(), "images": small}

    def signal(self, number):
        try:
            os.killpg(self.process.pid, number)
        except ProcessLookupError:
            pass

    def kill(self):
        self.signal(signal.SIGKILL)
        self.process.wait()

    def close(self):
        self.kill()
        for fd in (self.code, self.reply, self.output):
            os.close(fd)


def files():
    """Path to size and time of change, without what is hidden."""
    found = {}
    for folder, folders, names in os.walk(DATA):
        folders[:] = sorted(name for name in folders if name[0] != "." and name != "__pycache__")
        for name in sorted(names):
            path = os.path.join(folder, name)
            if name[0] == "." or os.path.islink(path) or not os.path.isfile(path):
                continue
            status = os.stat(path)
            try:
                relative = os.path.relpath(path, DATA)
                relative.encode()
            except UnicodeEncodeError:
                continue
            found[relative] = (status.st_size, status.st_mtime_ns)
            if len(found) == MAX_FILES:
                return found
    return found


def listed(found):
    return [{"path": path, "bytes": size} for path, (size, _) in found.items()]


def full_path(path):
    parts = path.split("/")
    if not all(part not in ("", ".", "..") for part in parts):
        raise ValueError("this is not a path in /mnt/data")
    return os.path.join(DATA, *parts)


class Runner:
    def __init__(self):
        self.stdout = sys.stdout.buffer
        self.lock = threading.Lock()
        self.running = threading.Lock()
        self.kernel = None

    def answer(self, request, head, data=b""):
        with self.lock:
            write_message(self.stdout, {**head, "id": request["id"]}, data)

    def run(self, request, code):
        with self.running:
            is_new = self.kernel is None
            if is_new:
                self.kernel = Kernel()
            before = files()
            result = self.kernel.run(code, request["timeout"])
            if self.kernel.process.poll() is not None:
                self.kernel.close()
                self.kernel = None
            after = files()
            changed = {path: value for path, value in after.items() if before.get(path) != value}
            result |= {"files": listed(changed), "lost_state": self.kernel is None}
        self.answer(request, {"ok": True}, json.dumps(result).encode())

    def file(self, request, data):
        operation = request["op"]
        if operation == "list":
            return json.dumps(listed(files())).encode()
        path = full_path(request["path"])
        if operation == "get":
            if os.path.getsize(path) > request["max"]:
                raise ValueError("the file is too large")
            with open(path, "rb") as file:
                return file.read(request["max"])
        if operation == "put":
            os.makedirs(os.path.dirname(path), exist_ok=True)
            try:
                with open(path, "wb") as file:
                    file.write(data)
            except OSError:
                if os.path.isfile(path):
                    os.remove(path)
                raise
            return b""
        if operation == "delete":
            os.remove(path)
            return b""
        raise ValueError("unknown operation")

    def serve(self):
        while True:
            request, data = read_message(sys.stdin.buffer)
            if request["op"] == "run":
                threading.Thread(target=self.run, args=(request, data), daemon=True).start()
                continue
            try:
                self.answer(request, {"ok": True}, self.file(request, data))
            except FileNotFoundError:
                self.answer(request, {"ok": False, "missing": True, "error": "there is no such file"})
            except (OSError, ValueError) as error:
                self.answer(request, {"ok": False, "error": getattr(error, "strerror", None) or str(error)})


if __name__ == "__main__":
    # Matplotlib wants to write there, and searching for fonts takes long.
    shutil.copytree("/opt/matplotlib", os.environ["MPLCONFIGDIR"], dirs_exist_ok=True)
    try:
        Runner().serve()
    except EOFError:
        pass
