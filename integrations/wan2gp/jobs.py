"""The queue of jobs, and the files they need."""

import os
import re
import shutil
import tempfile
import threading
import time
from collections import deque

from .engine import Invalid
from .frames import extract

# How long results and unused inputs can be asked for.
KEEP_SECONDS = 60 * 60
MAX_FILE = 64 << 20
_ID = re.compile(r"[A-Za-z0-9_-]{1,100}")
_PICTURES = ((b"\x89PNG\r\n\x1a\n", ".png"), (b"\xff\xd8\xff", ".jpg"), (b"RIFF", ".webp"))
ENDED = ("completed", "failed", "cancelled")


def is_id(value):
    return isinstance(value, str) and _ID.fullmatch(value) is not None


class Job:
    def __init__(self, id, settings, inputs, stills=0):
        self.id = id
        self.settings = settings
        self.inputs = inputs
        # How many pictures to take out of the video, and those that were taken.
        self.stills = stills
        self.taken = []
        self.status = "queued"
        self.progress = 0
        self.phase = None
        self.error = None
        self.files = []
        self.cancelled = False
        self.finished_at = None

    def describe(self):
        return {
            "id": self.id,
            "status": self.status,
            "progress": self.progress,
            "phase": self.phase,
            "error": self.error and {"message": self.error},
            "files": [os.path.basename(path) for path in self.files],
        }


class Jobs:
    """Runs one job after the other, so the results of two can never be mixed up."""

    def __init__(self, engine, clock=time.monotonic, extract=extract):
        self.engine = engine
        self._clock = clock
        self._extract = extract
        self._folder = tempfile.mkdtemp(prefix="llama-lb-wan2gp-")
        self._files = {}  # id: (path, time)
        self._jobs = {}
        self._queue = deque()
        self._changed = threading.Condition()
        self._closed = False
        threading.Thread(target=self._work, name="llama-lb-jobs", daemon=True).start()

    def close(self):
        with self._changed:
            self._closed = True
            for job in self._jobs.values():
                job.cancelled = True
            self._changed.notify_all()
        shutil.rmtree(self._folder, ignore_errors=True)

    def add_file(self, id, data):
        """Keeps an input picture until a job has used it."""
        suffix = next((suffix for start, suffix in _PICTURES if data.startswith(start)), None)
        if suffix is None or (suffix == ".webp" and data[8:12] != b"WEBP"):
            raise Invalid("the file is not a PNG, JPEG or WebP picture")
        path = os.path.join(self._folder, id + suffix)
        with open(path, "wb") as file:
            file.write(data)
        with self._changed:
            self._forget_old()
            old = self._files.get(id)
            self._files[id] = (path, self._clock())
        if old is not None and old[0] != path:
            _remove(old[0])

    def add(self, id, model_type, kind, settings, files):
        """Queues a job. The same id again changes nothing."""
        with self._changed:
            self._forget_old()
            if id in self._jobs:
                return self._jobs[id].describe()
            inputs = {}
            for name, ids in files.items():
                if not isinstance(ids, list) or not all(isinstance(file, str) for file in ids):
                    raise Invalid('"files" must have a list of ids for every input')
                missing = [file for file in ids if file not in self._files]
                if missing:
                    raise Invalid(f"the file {missing[0]!r} was not uploaded")
                inputs[name] = [self._files[file][0] for file in ids]
        # Outside of the lock, because it can take a moment.
        prepared, stills = self.engine.prepare(model_type, kind, settings, inputs)
        with self._changed:
            if id not in self._jobs:
                for ids in files.values():
                    for file in ids:
                        self._files.pop(file, None)
                job = Job(id, prepared, [path for paths in inputs.values() for path in paths], stills)
                self._jobs[id] = job
                self._queue.append(job)
                self._changed.notify_all()
            return self._jobs[id].describe()

    def get(self, id):
        with self._changed:
            self._forget_old()
            job = self._jobs.get(id)
            return job and job.describe()

    def output(self, id, index):
        """The path of a result."""
        with self._changed:
            job = self._jobs.get(id)
            if job is None or not 0 <= index < len(job.files):
                return None
            return job.files[index]

    def remove(self, id):
        """Cancels a job, or forgets it when it has ended. Returns whether it was known."""
        with self._changed:
            job = self._jobs.get(id)
            if job is None:
                return False
            job.cancelled = True
            if job.status in ENDED:
                self._forget(job)
            elif job in self._queue:
                self._queue.remove(job)
                self._end(job, "cancelled")
            self._changed.notify_all()
            return True

    def _forget_old(self):
        limit = self._clock() - KEEP_SECONDS
        for job in list(self._jobs.values()):
            if job.finished_at is not None and job.finished_at < limit:
                self._forget(job)
        for id, (path, added) in list(self._files.items()):
            if added < limit:
                del self._files[id]
                _remove(path)

    def _forget(self, job):
        del self._jobs[job.id]
        # Results of WanGP belong to its gallery, but not these.
        for path in job.taken:
            _remove(path)

    def _end(self, job, status, error=None, files=()):
        job.status, job.error, job.files = status, error, list(files)
        if status == "completed":
            job.progress = 100
        job.phase = None
        job.finished_at = self._clock()
        for path in job.inputs:
            _remove(path)

    def _work(self):
        while True:
            with self._changed:
                self._changed.wait_for(lambda: self._queue or self._closed)
                if self._closed:
                    return
                job = self._queue.popleft()
                job.status = "in_progress"
            try:
                end = self._run(job)
            except Exception as error:
                end = ("failed", str(error) or type(error).__name__)
            with self._changed:
                self._end(job, *end)

    def _run(self, job):
        running = self.engine.session().submit_task(job.settings)
        asked = False
        while not running.done:
            if job.cancelled and not asked:
                running.cancel()
                asked = True
            event = running.events.get(timeout=0.2)
            if event is not None and event.kind == "progress":
                with self._changed:
                    job.progress = min(99, max(0, int(event.data.progress)))
                    job.phase = event.data.phase
            elif event is None and running.events.closed:
                # Its result is set a moment later.
                time.sleep(0.01)
        result = running.result()
        if result.success and result.generated_files:
            if job.stills:
                prefix = os.path.join(self._folder, f"{job.id}_still")
                job.taken = self._extract(result.generated_files[0], job.stills, prefix)
                return "completed", None, job.taken
            return "completed", None, result.generated_files
        if job.cancelled or result.cancelled:
            return "cancelled", None
        message = "; ".join(str(error) for error in result.errors)
        return "failed", message or "WanGP made no file"


def _remove(path):
    try:
        os.remove(path)
    except OSError:
        pass
