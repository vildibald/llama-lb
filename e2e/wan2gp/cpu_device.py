"""Lets WanGP run without a GPU: whatever it wants to do on a CUDA device happens on the CPU.

Only for the end-to-end test. WanGP supports no CPU, but its code reaches the GPU through a few
functions of PyTorch, which are replaced here before WanGP uses them. Copies between RAM and GPU
become copies in RAM, or nothing at all, and streams and events have nothing left to wait for.
"""

import contextlib
import os
import sys
import time
import types

import torch
import torch.cuda.amp

# What WanGP is told about the GPU. The generation decides on the number format: from 8 on, bfloat16.
CAPABILITY = (8, 6)
MEMORY = int(float(os.environ.get("E2E_VRAM_GB") or 12) * (1 << 30))

REAL_DEVICE = torch.device
CPU = REAL_DEVICE("cpu")


def moved(value):
    """The CPU for a CUDA device, and everything else unchanged."""
    if isinstance(value, str) and value.split(":")[0] == "cuda":
        return "cpu"
    if isinstance(value, REAL_DEVICE) and value.type == "cuda":
        return CPU
    return value


class _DeviceType(type):
    def __instancecheck__(cls, value):
        return isinstance(value, REAL_DEVICE)

    def __call__(cls, *args, **kwargs):
        name = args[0] if args else kwargs.get("type", kwargs.get("device"))
        # A number alone means a GPU.
        if isinstance(name, int) or moved(name) is not name:
            return CPU
        return REAL_DEVICE(*args, **kwargs)


class Device(metaclass=_DeviceType):
    """Stands in for `torch.device`, and makes real ones."""


class Event:
    def __init__(self, *_args, **_kwargs):
        self._time = 0.0

    def record(self, _stream=None):
        self._time = time.perf_counter()

    def wait(self, _stream=None):
        pass

    def synchronize(self):
        pass

    def query(self):
        return True

    def elapsed_time(self, end):
        return (end._time - self._time) * 1000


class Stream:
    cuda_stream = 0
    priority = 0
    device = CPU

    def __init__(self, *_args, **_kwargs):
        pass

    def record_event(self, event=None):
        event = event or Event()
        event.record()
        return event

    def wait_event(self, _event):
        pass

    def wait_stream(self, _stream):
        pass

    def synchronize(self):
        pass

    def query(self):
        return True


def _redirected(function):
    """The function, with every device among its arguments moved."""

    def call(*args, **kwargs):
        # There is no page-locked RAM without CUDA.
        kwargs.pop("pin_memory", None)
        return function(*map(moved, args), **{name: moved(value) for name, value in kwargs.items()})

    call.__name__ = getattr(function, "__name__", "call")
    call.__doc__ = function.__doc__
    return call


def _patch_cuda():
    cuda = torch.cuda
    stream = Stream()
    properties = types.SimpleNamespace(
        name="CPU",
        total_memory=MEMORY,
        major=CAPABILITY[0],
        minor=CAPABILITY[1],
        multi_processor_count=1,
        # Sizes the parts in which layers are computed.
        L2_cache_size=4 << 20,
        is_integrated=False,
    )

    def answer(value):
        return lambda *_args, **_kwargs: value

    replaced = {
        "is_available": answer(False),
        "is_initialized": answer(False),
        "is_bf16_supported": answer(True),
        "is_current_stream_capturing": answer(False),
        "device_count": answer(1),
        "current_device": answer(0),
        "current_stream": answer(stream),
        "default_stream": answer(stream),
        "get_device_capability": answer(CAPABILITY),
        "get_device_name": answer(properties.name),
        "get_device_properties": answer(properties),
        "mem_get_info": answer((MEMORY, MEMORY)),
        "memory_stats": answer({}),
        "stream": lambda *_args, **_kwargs: contextlib.nullcontext(),
        "device": lambda *_args, **_kwargs: contextlib.nullcontext(),
        # Page-locking RAM succeeds, and does nothing.
        "cudart": answer(
            types.SimpleNamespace(
                cudaHostRegister=answer(0), cudaHostUnregister=answer(0), cudaGetErrorString=answer("no CUDA")
            )
        ),
        "Event": Event,
        "Stream": Stream,
    }
    for name in ("memory_allocated", "memory_reserved", "max_memory_allocated", "max_memory_reserved"):
        replaced[name] = answer(0)
    for name in (
        "_lazy_init",
        "empty_cache",
        "ipc_collect",
        "manual_seed",
        "manual_seed_all",
        "reset_peak_memory_stats",
        "set_device",
        "synchronize",
    ):
        replaced[name] = answer(None)
    for name, value in replaced.items():
        setattr(cuda, name, value)


def _patch_autocast():
    real = torch.autocast

    class Autocast(real):
        def __init__(self, device_type="cuda", *args, **kwargs):
            super().__init__(moved(device_type), *args, **kwargs)
            # The weights are bfloat16, and only a GPU accepts them where float16 is asked for.
            if self.fast_dtype == torch.float16:
                self.fast_dtype = torch.bfloat16

    class CudaAutocast(Autocast):
        def __init__(self, enabled=True, dtype=torch.bfloat16, cache_enabled=True):
            super().__init__("cuda", dtype=dtype, enabled=enabled, cache_enabled=cache_enabled)

    torch.autocast = torch.amp.autocast = torch.amp.autocast_mode.autocast = Autocast
    torch.cuda.amp.autocast = torch.cuda.amp.autocast_mode.autocast = CudaAutocast


def _patch_tensors():
    def pin_memory(self, *_args, **_kwargs):
        return self

    def cuda(self, *_args, **_kwargs):
        return self

    real_to = torch.Tensor.to

    def to(self, *args, **kwargs):
        device = kwargs.get("device", args[0] if args else None)
        # WanGP's memory manager uses the RAM of a block for the next one as soon as it is on the
        # GPU, so there it has to be a real copy. Whether `to` made one cannot be seen: for quantized
        # weights, it can return another object with the same memory.
        if moved(device) is not device and sys._getframe(1).f_globals.get("__name__", "").startswith("mmgp"):
            kwargs["copy"] = True
        return real_to(self, *map(moved, args), **{name: moved(value) for name, value in kwargs.items()})

    torch.Tensor.to = to
    torch.nn.Module.to = _redirected(torch.nn.Module.to)
    torch.Tensor.cuda = torch.nn.Module.cuda = cuda
    torch.Tensor.new_empty = _redirected(torch.Tensor.new_empty)
    torch.Tensor.new_zeros = _redirected(torch.Tensor.new_zeros)
    torch.Tensor.pin_memory = pin_memory

    makers = """arange as_tensor empty empty_like empty_strided eye frombuffer full full_like linspace logspace
        ones ones_like rand rand_like randint randn randn_like randperm tensor zeros zeros_like
        load set_default_device hann_window"""
    for name in makers.split():
        setattr(torch, name, _redirected(getattr(torch, name)))

    real = torch.Generator

    class Generator(real):
        def __new__(cls, device="cpu"):
            return super().__new__(cls, moved(device))

    torch.Generator = Generator


def _patch_norms():
    """A GPU converts the weights to the format of the input, or the other way round."""

    def matching(function):
        def norm(input, size, weight=None, bias=None, *args, **kwargs):
            weight, bias = (part if part is None else part.to(input.dtype) for part in (weight, bias))
            return function(input, size, weight, bias, *args, **kwargs)

        return norm

    functional = torch.nn.functional
    functional.layer_norm = matching(functional.layer_norm)
    functional.group_norm = matching(functional.group_norm)


def install():
    _patch_cuda()
    _patch_autocast()
    _patch_tensors()
    _patch_norms()
    torch.device = Device
    print(f"[e2e] CUDA is replaced by the CPU, with {torch.get_num_threads()} threads", flush=True)
