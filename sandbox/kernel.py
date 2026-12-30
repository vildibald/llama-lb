"""Runs the code of a model in one IPython, so that variables stay."""

import base64
import json
import os
import signal
import struct
import sys

from IPython.core.displayhook import DisplayHook
from IPython.core.displaypub import DisplayPublisher
from IPython.core.interactiveshell import InteractiveShell

images = []


def show(data):
    """Keeps the picture if there is one, or prints the text."""
    image = data.get("image/png")
    if image is not None:
        images.append(base64.b64encode(image).decode() if isinstance(image, bytes) else image)
    elif "text/plain" in data:
        print(data["text/plain"])


class Hook(DisplayHook):
    def write_output_prompt(self):
        pass

    def write_format_data(self, format_dict, md_dict=None):
        show(format_dict)


class Publisher(DisplayPublisher):
    def publish(self, data, *args, **kwargs):
        show(data)


class Shell(InteractiveShell):
    displayhook_class = Hook
    display_pub_class = Publisher

    def enable_gui(self, gui=None):
        pass


def main():
    code_in, reply = os.fdopen(int(sys.argv[1]), "rb"), os.fdopen(int(sys.argv[2]), "w")
    for stream in (code_in, reply):
        os.set_inheritable(stream.fileno(), False)
    sys.argv = [""]
    shell = Shell.instance(colors="nocolor")
    shell.history_manager.enabled = False
    while True:
        # An interrupt that comes too late must not end the wait for the next code.
        signal.signal(signal.SIGINT, signal.SIG_IGN)
        length = code_in.read(4)
        if len(length) < 4:
            return
        code = code_in.read(struct.unpack(">I", length)[0]).decode(errors="replace")
        failed = True
        try:
            signal.signal(signal.SIGINT, signal.default_int_handler)
            failed = not shell.run_cell(code, store_history=True).success
            signal.signal(signal.SIGINT, signal.SIG_IGN)
        except KeyboardInterrupt:
            signal.signal(signal.SIGINT, signal.SIG_IGN)
        sys.stdout.flush()
        sys.stderr.flush()
        reply.write(json.dumps({"failed": failed, "images": images}) + "\n")
        reply.flush()
        images.clear()


if __name__ == "__main__":
    main()
