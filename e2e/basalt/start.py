"""Starts Basalt's server with the engine of its own tests, which needs no GPU: `start.py KEY SLOTS`.

That engine is a process like the real one and speaks the same protocol, but its answers are fixed.
"""

import sys
import threading
from pathlib import Path

from serve.engine.process import ProcessEngine
from serve.frontend import ChatTemplate
from serve.handler import serve
from serve.service import Service
from serve.tests.test_parallel import FAKE_BATCH
from serve.util.text import ByteTokenizer

# Its answer to a prompt with LONGREPLY. Longer here, so that it does not end before a client leaves.
LONG = 'b"la " * 15'
CONTEXT = 32768

key, slots = sys.argv[1:]
assert LONG in FAKE_BATCH
engine = Path("/tmp/engine.py")
source = FAKE_BATCH.replace(LONG, 'b"la " * 1000')
engine.write_text(f"#!{sys.executable}\n{source}", encoding="utf-8")
engine.chmod(0o755)

service = Service(
    # One token at a time.
    ProcessEngine(str(engine), ["--max-running", slots, "--ready", str(CONTEXT), "--multi", "1"]),
    ByteTokenizer(),
    ChatTemplate.from_file(Path("serve/chat_template.jinja")),
    model_name="basalt",
)
service.api_key = key
serve(service, host="0.0.0.0", port=8080)
threading.Event().wait()
