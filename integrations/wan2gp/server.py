"""The HTTP interface for llama-lb. It uses only the standard library, so it adds nothing to WanGP."""

import hmac
import io
import json
import mimetypes
import os
import re
import sys
import threading
import traceback
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.parse import parse_qs, unquote, urlsplit

from .engine import Invalid, NotReady, UnknownModel
from .jobs import MAX_FILE, is_id

MAX_JSON = 4 << 20
_FORMATS = {"png": "PNG", "jpeg": "JPEG", "webp": "WEBP"}
_BLOCK = 1 << 20


class Refused(Exception):
    def __init__(self, status, message):
        super().__init__(message)
        self.status = status


def start(jobs, host, port, key, poll_interval=0.5):
    """Serves in the background, and returns the server."""
    if not key and host not in ("127.0.0.1", "::1", "localhost"):
        raise ValueError("set LLAMA_LB_WAN2GP_KEY, or everyone in the network could use WanGP")
    server = ThreadingHTTPServer((host, port), Handler)
    server.daemon_threads = True
    server.jobs, server.key = jobs, key
    threading.Thread(
        target=server.serve_forever, args=(poll_interval,), name="llama-lb-server", daemon=True
    ).start()
    return server


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    # Of a silent connection.
    timeout = 120

    def log_message(self, format, *args):
        pass

    def do_GET(self):
        self._answer(self._get)

    def do_PUT(self):
        self._answer(self._put)

    def do_DELETE(self):
        self._answer(self._delete)

    def _answer(self, handle):
        self._unread = "transfer-encoding" in self.headers or self.headers.get("content-length", "0") != "0"
        self._started = False
        try:
            self._check_key()
            url = urlsplit(self.path)
            path = [unquote(part) for part in url.path.strip("/").split("/")]
            query = {name: values[0] for name, values in parse_qs(url.query).items()}
            handle(path, query)
        except Refused as error:
            self._error(error.status, error)
        except Invalid as error:
            self._error(400, error)
        except UnknownModel as error:
            self._error(404, f"WanGP has no model {error}")
        except NotReady as error:
            self._error(503, f"WanGP is not ready: {error}")
        except OSError:
            # The client has left.
            self.close_connection = True
        except Exception:
            traceback.print_exc(file=sys.stderr)
            self._error(500, "the plugin failed, see the output of WanGP")

    def _check_key(self):
        expected = self.server.key
        given = self.headers.get("authorization", "").removeprefix("Bearer ")
        # The library reads headers as Latin-1, whatever was sent.
        if expected and not hmac.compare_digest(given.encode("latin-1"), expected.encode()):
            raise Refused(401, "the key is wrong")

    def _error(self, status, message):
        if self._started:
            # Too late for another status.
            self.close_connection = True
            return
        self._json(status, {"error": {"message": str(message)}})

    def _json(self, status, value):
        self._head(status, "application/json", len(body := json.dumps(value).encode()))
        self.wfile.write(body)

    def _head(self, status, content_type, length, headers=()):
        self._started = True
        self.send_response(status)
        self.send_header("content-type", content_type)
        self.send_header("content-length", str(length))
        for name, value in headers:
            self.send_header(name, value)
        if self._unread:
            # What is left of the body would be taken for the next request.
            self.send_header("connection", "close")
        self.end_headers()

    def _body(self, limit):
        length = self.headers.get("content-length", "")
        if not (length.isascii() and length.isdigit()):
            raise Refused(411, "the length of the body is missing")
        if int(length) > limit:
            raise Refused(413, "the body is too large")
        body = self.rfile.read(int(length))
        if len(body) < int(length):
            raise ConnectionError
        self._unread = False
        return body

    def _get(self, path, query):
        jobs = self.server.jobs
        match path:
            case ["health"]:
                jobs.engine.session()
                self._json(200, {"status": "ok"})
            case ["models", *name] if name:
                model_type = "/".join(name)
                capabilities = jobs.engine.model(model_type)["capabilities"]
                loras = jobs.engine.loras(model_type)
                self._json(200, {"id": model_type, "capabilities": capabilities, "loras": loras})
            case ["jobs", id]:
                job = jobs.get(id)
                if job is None:
                    raise Refused(404, "there is no such job")
                self._json(200, job)
            case ["jobs", id, "files", index] if index.isascii() and index.isdigit():
                file = jobs.output(id, int(index))
                if file is None or not os.path.isfile(file):
                    raise Refused(404, "there is no such file")
                self._file(file, query)
            case _:
                raise Refused(404, "unknown path")

    def _put(self, path, _query):
        jobs = self.server.jobs
        match path:
            case ["files", id] if is_id(id):
                jobs.add_file(id, self._body(MAX_FILE))
                self._json(200, {"id": id})
            case ["jobs", id] if is_id(id):
                try:
                    body = json.loads(self._body(MAX_JSON))
                except ValueError as error:
                    raise Invalid("the body is not JSON") from error
                if not isinstance(body, dict) or not isinstance(body.get("files", {}), dict):
                    raise Invalid("the body must describe a job")
                job = jobs.add(id, str(body.get("model")), body.get("kind"), body.get("settings", {}), body.get("files", {}))
                self._json(202, job)
            case _:
                raise Refused(404, "unknown path")

    def _delete(self, path, _query):
        match path:
            case ["jobs", id]:
                if not self.server.jobs.remove(id):
                    raise Refused(404, "there is no such job")
                self._json(200, {"id": id})
            case _:
                raise Refused(404, "unknown path")

    def _file(self, path, query):
        if query.get("variant") == "thumbnail":
            return self._bytes("image/jpeg", _thumbnail(path))
        if "variant" in query:
            raise Invalid("the only variant is thumbnail")
        content_type = mimetypes.guess_type(path)[0] or "application/octet-stream"
        wanted = query.get("format")
        if wanted is not None:
            if wanted not in _FORMATS:
                raise Invalid("the format must be png, jpeg or webp")
            if content_type != f"image/{wanted}":
                return self._bytes(f"image/{wanted}", _convert(path, _FORMATS[wanted]))
        with open(path, "rb") as file:
            size = os.fstat(file.fileno()).st_size
            part = _part(self.headers.get("range"), size)
            if part is None:
                self._head(200, content_type, size, [("accept-ranges", "bytes")])
                first, last = 0, size - 1
            elif part == ():
                return self._head(416, content_type, 0, [("content-range", f"bytes */{size}")])
            else:
                first, last = part
                self._head(206, content_type, last - first + 1, [("content-range", f"bytes {first}-{last}/{size}")])
            file.seek(first)
            left = last - first + 1
            while left > 0 and (block := file.read(min(left, _BLOCK))):
                self.wfile.write(block)
                left -= len(block)
            if left > 0:
                raise ConnectionError

    def _bytes(self, content_type, data):
        self._head(200, content_type, len(data))
        self.wfile.write(data)


def _part(header, size):
    """The first and last byte of a range, None for the whole file, or () if there is no such part."""
    match = re.fullmatch(r"bytes=(\d*)-(\d*)", header or "", re.ASCII)
    if match is None or match.groups() == ("", ""):
        return None
    first, last = match.groups()
    if first == "":
        return (max(0, size - int(last)), size - 1) if int(last) and size else ()
    if int(first) >= size:
        return ()
    if last != "" and int(last) < int(first):
        return None
    return int(first), min(int(last or size - 1), size - 1)


def _convert(path, wanted):
    from PIL import Image

    with Image.open(path) as image:
        if wanted == "JPEG" and image.mode != "RGB":
            image = image.convert("RGB")
        out = io.BytesIO()
        image.save(out, wanted, quality=95)
        return out.getvalue()


def _thumbnail(path):
    """The first frame of a video."""
    import cv2

    video = cv2.VideoCapture(path)
    try:
        found, frame = video.read()
    finally:
        video.release()
    encoded, data = cv2.imencode(".jpg", frame) if found else (False, None)
    if not encoded:
        raise Refused(404, "the file has no picture")
    return data.tobytes()
