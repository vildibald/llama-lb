"""A stand-in for WanGP, with the parts of its Python API that the plugin uses."""

import copy
import queue
import tempfile
import threading
from pathlib import Path
from types import SimpleNamespace

MODELS = {
    "qwen_image": {"main_output": ["image"], "reference": True},
    # With a choice of guides like that of the real models.
    "wan_pictures": {"main_output": ["image", "video"], "guides": ["", "GUV", "GVA"], "letters": "GUVA"},
    "minimax": {"main_output": ["image", "video"], "guides": ["", "V-U", "GV"], "letters": "GPDEV+*-U12"},
    "ltx2_pictures": {"main_output": ["image", "video"], "guides": ["", "DVG", "VG"], "own_strength": True},
    "krea2": {"main_output": ["image"], "guides": ["", "V", "VG"], "letters": "V"},
    "one_reference": {"main_output": ["image"], "reference": True, "single_reference": True},
    "ltx2": {"main_output": ["video"], "start": True, "end": True},
    "wan_t2v": {"main_output": ["video"]},
    "one_frame": {"main_output": ["video"], "frames": 1},
    "from_picture": {"main_output": ["video"], "start": True, "text": False},
    "music": {"main_output": ["audio"]},
}
PNG = b"\x89PNG\r\n\x1a\n" + bytes(range(256))


class Events:
    def __init__(self):
        self._queue = queue.Queue()
        self.closed = False

    def put(self, kind, data=None):
        self._queue.put(SimpleNamespace(kind=kind, data=data))

    def get(self, timeout=None):
        try:
            return self._queue.get(timeout=min(timeout, 0.01))
        except queue.Empty:
            return None


class FakeJob:
    def __init__(self, settings):
        self.settings = settings
        self.events = Events()
        self._ended = threading.Event()
        self._result = None

    @property
    def done(self):
        return self._ended.is_set()

    def result(self):
        self._ended.wait()
        return self._result

    def end(self, files=(), errors=(), cancelled=False):
        self._result = SimpleNamespace(
            success=not errors, generated_files=[str(file) for file in files], errors=list(errors), cancelled=cancelled
        )
        self.events.closed = True
        self._ended.set()

    def cancel(self):
        self.end(errors=["Generation was cancelled"], cancelled=True)


class FakeSession:
    def __init__(self, automatic=False):
        self.jobs = []
        self.automatic = automatic
        self._folder = tempfile.TemporaryDirectory()
        self.outputs = Path(self._folder.name)

    def get_model_def(self, model_type):
        model = MODELS.get(model_type)
        if model is None:
            return None
        letters = ("T" if model.get("text", True) else "") + ("S" if model.get("start") else "")
        definition = {
            "fps": 24,
            "image_batch_size_max": 4,
            "frames_minimum": model.get("frames", 17),
            "image_prompt_types_allowed": letters,
        }
        if "guides" in model:
            choices = [(f"Guide {flags}", flags) for flags in model["guides"]]
            definition["guide_custom_choices"] = {"choices": choices, "letters_filter": model.get("letters")}
        if model.get("own_strength"):
            definition["denoising_strength"] = {"label": "Control Video Strength (higher = closer to the Control Video)"}
        return definition

    def get_model_metadata(self, model_type):
        model = MODELS[model_type]
        flags = ("start", "end", "reference", "single_reference")
        return {
            "main_output": model["main_output"],
            "media_inputs": {"image": {flag: model.get(flag, False) for flag in flags}},
            "capabilities": {"text_to_image": True, "text_to_video": "video" in model["main_output"], "lora": model_type != "wan_t2v"},
        }

    def get_default_settings(self, model_type):
        return {
            "model_type": model_type,
            "resolution": "832x480",
            "num_inference_steps": 8,
            "video_length": 81,
            "remove_background_images_ref": 1,
            "video_prompt_type": "KI" if MODELS[model_type].get("reference") else "",
        }

    def merge_settings_with_defaults(self, settings):
        return {**self.get_default_settings(settings["model_type"]), **copy.deepcopy(settings)}

    def list_loras(self, _model_type):
        return {"loras": ["style.safetensors", "sub/fast.safetensors"]}

    def submit_task(self, settings):
        job = FakeJob(settings)
        self.jobs.append(job)
        if self.automatic:
            job.end(self.save(len(self.jobs), settings.get("batch_size", 1)))
        return job

    def extract(self, path, count, prefix):
        """Stands in for the frames of a video, which this one does not have."""
        self.extracted = (path, count)
        paths = [f"{prefix}_{index}.png" for index in range(count)]
        for path in paths:
            Path(path).write_bytes(PNG)
        return paths

    def save(self, number, count=1):
        paths = [self.outputs / f"{number}_{index}.png" for index in range(count)]
        for path in paths:
            path.write_bytes(PNG)
        return paths
