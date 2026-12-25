"""The WanGP side: starts the server once the user interface is ready."""

import atexit
import os

from shared.utils.plugins import WAN2GPPlugin

from .engine import Engine
from .jobs import Jobs
from .server import start


class LlamaLbPlugin(WAN2GPPlugin):
    def __init__(self):
        super().__init__()
        self.name = "llama-lb backend"
        self.version = "1.0.0"
        self.description = "Lets a llama-lb server on another machine use the models of this WanGP."
        self.type = ["extension"]
        self._server = None

    def post_ui_setup(self, components):
        # WanGP can build its interface more than once in a process.
        if self._server is None:
            # The session exists only a moment after this, so it is opened when it is needed.
            jobs = Jobs(Engine(lambda: self.deepy.web_session()))
            host = os.environ.get("LLAMA_LB_WAN2GP_HOST") or "127.0.0.1"
            port = int(os.environ.get("LLAMA_LB_WAN2GP_PORT") or 7990)
            self._server = start(jobs, host, port, os.environ.get("LLAMA_LB_WAN2GP_KEY") or "")
            atexit.register(jobs.close)
            print(f"[llama-lb] listening on http://{host}:{port}")
        return {}
