"""Starts QEngine's server with the mock engine of its own tests, which needs no GPU: `start.py SHORT_ANSWERS`.

The mock is a library with the C API of the real engine, but its answers are fixed: first as many
short ones as asked for, then long ones.
"""

import os
import sys
import time
from pathlib import Path

sys.path.insert(0, "/qengine/server")

from tokenizers import Tokenizer  # noqa: E402

import engine  # noqa: E402

END = "<|im_end|>"
SHORT = "Fine.\n</think>\n\nok, done." + END
# Longer than any request wants it, so that it does not end before a client leaves.
LONG = "Fine.\n</think>\n\nok, " + "".join(f"{number} " for number in range(3000)) + END

answers = [SHORT] * int(sys.argv[1]) + [LONG]
tokenizer = Tokenizer.from_file("/model/tokenizer.json")
script = Path("/tmp/script.txt")
script.write_text("".join(
    ",".join(map(str, tokenizer.encode(answer, add_special_tokens=False).ids)) + "\n" for answer in answers
))
os.environ.update(QE_MOCK_SCRIPT=str(script), QE_WARMUP="0")


def slowly(call):
    def slow(*args, **kwargs):
        time.sleep(0.02)
        return call(*args, **kwargs)

    return slow


# The mock takes no time, which leaves no speed to report and no time to leave.
for name in ("start_finish", "step"):
    setattr(engine.Engine, name, slowly(getattr(engine.Engine, name)))

from core import app  # noqa: E402

sys.argv[1:] = [
    "--model", "/model", "--engine-lib", "/qengine/mock.so", "--host", "0.0.0.0", "--port", "8080",
    "--metrics-host", "0.0.0.0", "--metrics-port", "9393", "--log-file", "off", "--stats-file", "/tmp/stats.json",
]
app.main()
