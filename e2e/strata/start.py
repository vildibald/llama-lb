"""Starts Strata's server with the engine of its own tests, which needs no GPU: `start.py KEY SHORT_ANSWERS`.

That engine is a process like the real one and speaks the same protocol, but its answers are fixed:
first as many short ones as asked for, then long ones.
"""

import json
import os
import sys
from pathlib import Path

ROOT = Path("/strata/terminal")
sys.path[:0] = [str(ROOT), str(ROOT / "tools")]

from serve.test_ling32_serve_e2e import ROLE_END, small_tokenizer  # noqa: E402

SHORT = "ok, done." + ROLE_END
# Longer than any request wants it, so that it does not end before a client leaves.
LONG = "ok, " + "la " * 2000

# The engine reads prompts in no time, which leaves no speed to report.
ENGINE = f"""#!{sys.executable}
import sys, time
sys.path.insert(0, "{ROOT}/tools")
import ling32_mock_engine as engine
say = engine.say
def slowly(line):
    if line.startswith("PP "):
        time.sleep(0.02)
    say(line)
engine.say = slowly
sys.exit(engine.main())
"""

key, short_answers = sys.argv[1:]
answers = [SHORT] * int(short_answers) + [LONG]

directory = Path("/tmp/strata")
directory.mkdir()
tokenizer, ids = small_tokenizer(directory / "tokenizer")
script = directory / "script.json"
script.write_text(json.dumps([tokenizer.encode(answer, parse_special=True) for answer in answers]))
engine = directory / "strata-ling32"
engine.write_text(ENGINE)
engine.chmod(0o755)
model = directory / "model.strata"
model.write_bytes(b"STRATA\x00\x01")
config = directory / "config.json"
config.write_text(json.dumps({
    "exe": str(engine),
    "arch": "ling32",
    "tokenizer": str(directory / "tokenizer"),
    "model_name": "strata",
    "args": ["--model", str(model), "--ctx", "32768", "--chunk", "16", "--script", str(script), "--delay", "0.02"],
    "open_browser": False,
}))
os.environ.update(
    PYTHONPATH=str(ROOT),
    STRATA_DATA_DIR=str(directory / "data"),
    LING32_MOCK_END_IDS=f"{ids[ROLE_END]},{ids['<|endoftext|>']}",
    LING32_MOCK_PAD_ID=str(ids["<|image_pad|>"]),
)
os.execv(sys.executable, [
    sys.executable, str(ROOT / "serve/server.py"), "--engine", "strata", "--config", str(config),
    "--host", "0.0.0.0", "--port", "8080", "--api-key", key,
])
