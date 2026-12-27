"""What WanGP needs to know to make something, and what its models can do."""

import threading

# What a client may set. Everything else keeps the default of the model. The settings of WanGP can
# also name files and addresses, so new ones must be added here with care.
NUMBERS = {
    "seed": int,
    "num_inference_steps": int,
    "batch_size": int,
    "guidance_scale": float,
    "flow_shift": float,
    "denoising_strength": float,
}
TEXTS = ("prompt", "negative_prompt", "resolution", "sample_solver")
OTHERS = ("video_length", "loras")
# Inputs, and whether they can be several pictures.
FILES = {"image_start": False, "image_end": False, "image_guide": False, "image_refs": True}
KINDS = ("image", "video")
MAX_REFERENCES = 16
# WanGP passes seeds on to numpy, which takes no larger ones. ComfyUI's have 64 bits.
SEEDS = 1 << 32
# Pictures out of one video, if the model cannot make a video of a single frame.
STILLS = 5


class Invalid(Exception):
    """A request that the client has to change."""


class UnknownModel(Exception):
    pass


class NotReady(Exception):
    pass


def _values(choices):
    """The flags that a choice in the description of a model offers."""
    if not isinstance(choices, dict):
        return []
    values = []
    for choice in choices.get("choices") or []:
        if isinstance(choice, dict):
            choice = choice.get("value")
        elif isinstance(choice, (list, tuple)):
            choice = choice[-1] if choice else None
        values.append(str(choice or ""))
    return values + [str(value or "") for value in choices.get("selection") or []]


def _guide_flags(definition):
    """The flags with which a model starts from a picture instead of noise, if it can: "V" is the
    picture, "G" that it is only partly replaced, and "U" that it is taken as it is."""
    # Where another strength has the same name, a higher one keeps more of the picture, not less.
    if "denoising_strength" in definition or definition.get("one_image_ref_needed"):
        return None
    # Such a model takes a video instead, also to make a picture.
    if definition.get("image_outputs") and definition.get("reference_video_enabled"):
        return None
    custom = definition.get("guide_custom_choices_image") or definition.get("guide_custom_choices")
    for choices in (custom, definition.get("guide_preprocessing")):
        for flags in _values(choices):
            # WanGP drops the letters that are not in the filter.
            allowed = choices.get("letters_filter") or flags
            if set(flags) - {"U"} == {"V", "G"} and set(flags) <= set(allowed):
                return flags
    return None


def _needs_start(definition):
    """Whether a video model only works with a picture to start from. Its metadata calls it a text to
    video model all the same, because it takes a prompt too."""
    allowed = str(definition.get("image_prompt_types_allowed") or "")
    return "S" in allowed and "T" not in allowed and not definition.get("black_frame")


class Engine:
    def __init__(self, open_session):
        self._open = open_session
        self._session = None
        self._models = {}
        self._lock = threading.Lock()

    def session(self):
        with self._lock:
            if self._session is None:
                try:
                    self._session = self._open()
                except Exception as error:
                    raise NotReady(str(error)) from error
            return self._session

    def model(self, model_type):
        """A description of a model. It does not load the model."""
        session = self.session()
        with self._lock:
            known = self._models.get(model_type)
            if known is None:
                known = self._describe(session, model_type)
                self._models[model_type] = known
            return known

    def loras(self, model_type):
        """The names of the LoRAs for a model."""
        if not self.model(model_type)["capabilities"]["loras"]:
            return []
        return list(self.session().list_loras(model_type)["loras"])

    @staticmethod
    def _describe(session, model_type):
        definition = session.get_model_def(model_type)
        if definition is None:
            raise UnknownModel(model_type)
        metadata = session.get_model_metadata(model_type)
        defaults = session.get_default_settings(model_type)
        makes = [kind for kind in KINDS if kind in metadata["main_output"]]
        image = metadata["media_inputs"]["image"]
        references = 0
        if image.get("reference"):
            references = 1 if image.get("single_reference") else MAX_REFERENCES
        can = metadata.get("capabilities", {})
        flags = _guide_flags(definition) if "image" in makes else None
        needs_start = "video" in makes and _needs_start(definition)
        from_text = bool(can.get("text_to_video")) and not needs_start
        capabilities = {
            "image_generation": "image" in makes and bool(can.get("text_to_image")),
            "image_edit": "image" in makes and references > 0,
            "video_generation": "video" in makes,
            "default_size": defaults.get("resolution"),
            "default_steps": defaults.get("num_inference_steps"),
            "loras": bool(can.get("lora")),
        }
        if "image" in makes:
            capabilities["max_images"] = max(1, int(definition.get("image_batch_size_max", 16)))
            capabilities["max_reference_images"] = references
            capabilities["image_to_image"] = flags is not None
        # Without pictures of its own, a model can still make a short video, whose frames are pictures.
        shortest = 0
        if makes == ["video"] and from_text:
            shortest = max(1, int(definition.get("frames_minimum") or 5))
            capabilities["max_images"] = min(STILLS, shortest)
            capabilities["max_reference_images"] = 0
        capabilities["image_from_video"] = shortest > 0
        if "video" in makes:
            capabilities["text_to_video"] = from_text
            capabilities["first_frame"] = bool(image.get("start"))
            capabilities["last_frame"] = bool(image.get("end"))
            capabilities["fps"] = definition.get("fps", 16)
            capabilities["default_frames"] = defaults.get("video_length")
        for name in ("max_width", "max_height", "resolution_budget", "allowed_resolutions"):
            if metadata.get(name):
                capabilities[name] = metadata[name]
        return {
            "capabilities": capabilities,
            "makes": makes,
            "guide_flags": flags,
            "shortest": shortest,
            "needs_start": needs_start,
        }

    def prepare(self, model_type, kind, settings, files):
        """Checks a request, and returns the settings for WanGP, and how many pictures to take out of the
        video, if any. `files` has a list of paths per input."""
        if not isinstance(settings, dict):
            raise Invalid('"settings" must be an object')
        model = self.model(model_type)
        from_video = kind == "image" and model["shortest"] > 0
        if kind not in model["makes"] and not from_video:
            raise Invalid(f"this model does not make a {kind}")
        task = {"model_type": model_type, "image_mode": 1 if kind == "image" and not from_video else 0}
        for name, value in settings.items():
            if name in TEXTS:
                if not isinstance(value, str):
                    raise Invalid(f'"{name}" must be a text')
                task[name] = value
            elif name in NUMBERS:
                task[name] = _number(name, value)
            elif name not in OTHERS:
                raise Invalid(f'"{name}" is not a known setting')
        if task.get("seed", -1) >= SEEDS:
            task["seed"] %= SEEDS
        if not task.get("prompt", "").strip():
            raise Invalid('"prompt" must not be empty')
        # Otherwise, WanGP makes a request of its own out of every paragraph.
        task["multi_prompts_gen_type"] = "FG"
        if "resolution" in task:
            sides = task["resolution"].split("x")
            if len(sides) != 2 or not all(s.isascii() and s.isdigit() and 0 < int(s) <= 16384 for s in sides):
                raise Invalid("the size must be a width and a height, such as 1024x1024")
        if task.get("num_inference_steps", 1) < 1:
            raise Invalid('"num_inference_steps" must be at least 1')
        if not 0 <= task.get("denoising_strength", 1) <= 1:
            raise Invalid('"denoising_strength" must be between 0 and 1')
        self._add_length(task, kind, settings)
        self._add_loras(task, model, settings.get("loras"))
        self._add_files(task, model, kind, files)
        stills = 0
        if from_video:
            stills = task.pop("batch_size", model["capabilities"]["max_images"])
            task["video_length"] = model["shortest"]
        try:
            merged = self.session().merge_settings_with_defaults(task)
        except ValueError as error:
            raise Invalid(str(error)) from error
        if "image_refs" in task:
            # The default of some models, which would edit only what is in front.
            merged["remove_background_images_ref"] = 0
        else:
            # Some models expect reference pictures by default, and fail without any.
            flags = str(merged.get("video_prompt_type") or "")
            merged["video_prompt_type"] = "".join(flag for flag in flags if flag not in "IKF")
        return merged, stills

    @staticmethod
    def _add_length(task, kind, settings):
        length = settings.get("video_length")
        if kind == "image":
            if length is not None:
                raise Invalid("a picture has no length")
            if not 1 <= task.get("batch_size", 1):
                raise Invalid("the number of pictures must be at least 1")
            return
        if "batch_size" in task:
            raise Invalid("only one video can be made at a time")
        if length is None:
            return
        # Frames, or a number of seconds such as "5s".
        seconds = isinstance(length, str) and length.endswith("s")
        value = _number("video_length", length[:-1] if seconds else length, float if seconds else int)
        if not value > 0:
            raise Invalid("the length of the video must be more than 0")
        task["video_length"] = f"{value:.3f}s" if seconds else value

    def _add_loras(self, task, model, loras):
        if not loras:
            return
        if not isinstance(loras, list):
            raise Invalid('"loras" must be a list')
        if not model["capabilities"]["loras"]:
            raise Invalid("this model has no LoRAs")
        # WanGP would download other names if they are addresses.
        known = self.loras(task["model_type"])
        names, multipliers = [], []
        for lora in loras:
            name = lora.get("name") if isinstance(lora, dict) else None
            if name not in known:
                raise Invalid(f"there is no LoRA {name!r} for this model")
            names.append(name)
            multipliers.append(f"{_number('scale', lora.get('scale', 1), float):g}")
        task["activated_loras"] = names
        task["loras_multipliers"] = " ".join(multipliers)

    @staticmethod
    def _add_files(task, model, kind, files):
        can = model["capabilities"]
        for name, paths in files.items():
            if name not in FILES:
                raise Invalid(f'"{name}" is not a known input')
            if not paths or (len(paths) > 1 and not FILES[name]):
                raise Invalid(f'"{name}" takes one picture')
            wanted = "image" if name in ("image_refs", "image_guide") else "video"
            if kind != wanted:
                raise Invalid(f'"{name}" is not for a {kind}')
            task[name] = list(paths) if FILES[name] else paths[0]
        if kind == "video" and model["needs_start"] and "image_start" not in files:
            raise Invalid("this model needs a picture to start with")
        if "image_start" in files and not can["first_frame"]:
            raise Invalid("this model cannot start with a picture")
        if "image_end" in files and not can["last_frame"]:
            raise Invalid("this model cannot end with a picture")
        if kind == "image" and task.get("batch_size", 1) > can["max_images"]:
            raise Invalid(f"this model makes at most {can['max_images']} pictures at once")
        references = len(files.get("image_refs", ()))
        if references > can.get("max_reference_images", 0):
            raise Invalid(f"this model takes at most {can['max_reference_images']} reference pictures")
        if "image_guide" in files:
            if references or model["guide_flags"] is None:
                raise Invalid("this model cannot start from a picture")
            task["video_prompt_type"] = model["guide_flags"]
        elif "denoising_strength" in task:
            raise Invalid('"denoising_strength" needs a picture to start from')


def _number(name, value, kind=None):
    kind = kind or NUMBERS[name]
    message = f'"{name}" must be a {"whole " if kind is int else ""}number'
    if isinstance(value, bool) or not isinstance(value, (int, float, str)):
        raise Invalid(message)
    try:
        number = float(value)
        if kind is int:
            if isinstance(value, float) and not value.is_integer():
                raise ValueError
            # Not from the float, which cannot hold every large number.
            return int(value)
    except (ValueError, OverflowError) as error:
        raise Invalid(message) from error
    if number != number or number in (float("inf"), float("-inf")):
        raise Invalid(message)
    return number
