"""Tries the image of the sandboxes, above all what code must not be able to do.

    python3 sandbox/test_sandbox.py [Use | Attack]

Needs Docker. SANDBOX_IMAGE is the image to try, and SANDBOX_APPARMOR the AppArmor profile to use, see
docs/code-interpreter.md.
"""

import base64
import http.client
import json
import os
import pathlib
import shutil
import signal
import socket
import subprocess
import threading
import time
import unittest
import uuid

HERE = pathlib.Path(__file__).resolve().parent
# Not in /tmp, which some installations of Docker do not see.
SOCKETS = HERE.parent / "target" / f"sandbox-{uuid.uuid4().hex[:8]}"
TOKEN = uuid.uuid4().hex
IMAGE = os.environ.get("SANDBOX_IMAGE", "llama-lb-sandbox:dev")
NAME = SOCKETS.name


def request(method, path, body=None, token=TOKEN):
    connection = http.client.HTTPConnection("sandbox", timeout=120)
    connection.sock = socket.socket(socket.AF_UNIX)
    connection.sock.settimeout(120)
    connection.sock.connect(str(SOCKETS / "sandbox.sock"))
    if isinstance(body, dict):
        body = json.dumps(body)
    connection.request(method, path, body, {"Authorization": f"Bearer {token}"})
    response = connection.getresponse()
    data = response.read()
    connection.close()
    is_json = response.getheader("Content-Type") == "application/json"
    return response.status, json.loads(data) if is_json else data


def processes():
    """The command lines of all processes in the outer container, with one line for each thread."""
    done = subprocess.run(
        ["docker", "top", NAME, "-eLo", "pid,args"], capture_output=True, text=True, check=True
    )
    return done.stdout.splitlines()[1:]


def setUpModule():
    SOCKETS.mkdir(parents=True)
    SOCKETS.chmod(0o777)
    environment = {
        **os.environ,
        "SANDBOX_TOKEN": TOKEN,
        "SANDBOX_SOCKET_DIR": str(SOCKETS),
        "SANDBOX_MAX": "6",
    }
    override = SOCKETS / "override.json"
    service = {"image": IMAGE, "container_name": NAME, "restart": "no"}
    override.write_text(json.dumps({"services": {"sandbox": service}}))
    started = subprocess.run(
        ["docker", "compose", "-p", NAME, "-f", HERE / "compose.yaml", "-f", override, "up", "-d"],
        env=environment,
        check=False,
        capture_output=True,
        text=True,
    )
    if started.returncode:
        shutil.rmtree(SOCKETS)
        raise RuntimeError(started.stderr)
    for _ in range(100):
        try:
            if request("GET", "/health")[0] == 200:
                return
        except OSError:
            time.sleep(0.2)
    logs = subprocess.run(["docker", "logs", NAME], capture_output=True, text=True, check=False)
    tearDownModule()
    raise RuntimeError(f"the sandbox did not start: {logs.stdout}{logs.stderr}")


def tearDownModule():
    # A Docker from a snap may not end containers with a profile that it does not know.
    if subprocess.run(["docker", "rm", "-f", "-v", NAME], capture_output=True, check=False).returncode:
        state = ["docker", "inspect", "-f", "{{.State.Pid}}", NAME]
        pid = int(subprocess.run(state, capture_output=True, text=True, check=True).stdout)
        if pid:
            os.kill(pid, signal.SIGKILL)
        subprocess.run(["docker", "wait", NAME], capture_output=True, check=False)
        subprocess.run(["docker", "rm", "-v", NAME], capture_output=True, check=True)
    shutil.rmtree(SOCKETS)


class Case(unittest.TestCase):
    def start(self, memory_mb=1024, idle_secs=600):
        name = f"cntr_{uuid.uuid4().hex}"
        body = {"id": name, "memory_mb": memory_mb, "idle_secs": idle_secs}
        self.assertEqual(request("POST", "/containers", body), (201, {}))
        self.addCleanup(request, "DELETE", f"/containers/{name}")
        return name

    def run_code(self, name, code, timeout_secs=30):
        body = {"code": code, "timeout_secs": timeout_secs}
        status, answer = request("POST", f"/containers/{name}/run", body)
        self.assertEqual(status, 200, answer)
        return answer

    def logs(self, code):
        return self.run_code(self.start(), code)["logs"]


class Use(Case):
    def test_keeps_variables_and_shows_the_last_value(self):
        name = self.start()
        first = self.run_code(name, "x = 20\nprint('hello')\nx + 1")
        self.assertEqual((first["status"], first["logs"]), ("completed", "hello\n21\n"))
        self.assertEqual(self.run_code(name, "x * 2")["logs"], "40\n")
        failed = self.run_code(name, "1 / 0")
        self.assertEqual(failed["status"], "failed")
        self.assertIn("ZeroDivisionError", failed["logs"])
        self.assertNotIn("\x1b", failed["logs"])
        self.assertIn("SyntaxError", self.run_code(name, "def")["logs"])
        self.assertEqual(self.run_code(name, "import os; _ = os.system('echo shell')")["logs"], "shell\n")
        self.assertEqual(self.run_code(name, "x")["logs"], "20\n")

    def test_has_the_packages(self):
        name = self.start()
        code = """
import docx, matplotlib, numpy, openpyxl, pandas, PIL, pypdf, scipy.stats, sklearn.linear_model, sympy
data = pandas.DataFrame({"a": [1.0, 2, 3], "b": [2.0, 4, 6]})
model = sklearn.linear_model.LinearRegression().fit(data[["a"]], data["b"])
print(round(model.coef_[0], 3), sympy.integrate("x"), numpy.linalg.det(numpy.eye(300)))
data"""
        answer = self.run_code(name, code)
        self.assertEqual(answer["status"], "completed", answer["logs"])
        self.assertTrue(answer["logs"].startswith("2.0 x**2/2 1.0\n"), answer["logs"])
        self.assertIn("a    b", answer["logs"])

    def test_gives_pictures(self):
        name = self.start()
        code = "import matplotlib.pyplot as plt\nplt.plot([1, 3, 2])\nplt.title('ľalia')\nplt.show()"
        answer = self.run_code(name, code)
        self.assertEqual((answer["status"], answer["logs"]), ("completed", ""))
        (image,) = answer["images"]
        self.assertTrue(base64.b64decode(image).startswith(b"\x89PNG"))
        # Also without `show`, and not again those of before.
        self.assertEqual(len(self.run_code(name, "_ = plt.plot([1, 2])")["images"]), 1)
        self.assertEqual(self.run_code(name, "1")["images"], [])

    def test_takes_and_gives_files(self):
        name = self.start()
        files = f"/containers/{name}/files"
        data = os.urandom(3 << 20)
        self.assertEqual(request("PUT", f"{files}/in%20%C5%BE.bin", data)[0], 200)
        code = """
import shutil
shutil.copy("/mnt/data/in ž.bin", "copy.bin")
import os
os.makedirs("a/b"); open("a/b/c.txt", "w").write("x")
os.symlink("/etc/passwd", "link"); open(".hidden", "w").close()"""
        answer = self.run_code(name, code)
        made = [{"path": "copy.bin", "bytes": len(data)}, {"path": "a/b/c.txt", "bytes": 1}]
        self.assertEqual(answer["files"], made, answer["logs"])
        self.assertEqual(request("GET", f"{files}/copy.bin"), (200, data))
        self.assertEqual(request("GET", f"{files}/a/b/c.txt"), (200, b"x"))
        self.assertEqual(len(request("GET", files)[1]["files"]), 3)
        self.assertEqual(request("DELETE", f"{files}/copy.bin")[0], 200)
        self.assertEqual(request("GET", f"{files}/copy.bin")[0], 404)
        for path in ["../etc/passwd", "a/../../x", "/etc/passwd", "a//b", ""]:
            self.assertEqual(request("PUT", f"{files}/{path}", b"x")[0], 400, path)
        self.assertEqual(self.run_code(name, "pass")["files"], [])

    def test_interrupts_code_that_takes_too_long(self):
        name = self.start()
        self.run_code(name, "x = 1")
        start = time.monotonic()
        answer = self.run_code(name, "while True: pass", timeout_secs=2)
        self.assertEqual((answer["status"], answer["lost_state"]), ("timeout", False))
        self.assertLess(time.monotonic() - start, 5)
        self.assertEqual(self.run_code(name, "x")["logs"], "1\n")
        # Files can be read meanwhile.
        stubborn = "while True:\n  try:\n    while True: pass\n  except KeyboardInterrupt: pass"
        thread = threading.Thread(target=lambda: self.run_code(name, stubborn, 2))
        thread.start()
        self.assertEqual(request("GET", f"/containers/{name}/files")[0], 200)
        thread.join()
        self.assertIn("NameError", self.run_code(name, "x")["logs"])

    def test_runs_one_call_after_the_other(self):
        name = self.start(256)
        slow = threading.Thread(target=self.run_code, args=(name, "import time; time.sleep(2); x = 1"))
        slow.start()
        time.sleep(0.5)
        self.assertEqual(self.run_code(name, "x", timeout_secs=3)["logs"], "1\n")
        slow.join()

    def test_goes_on_after_the_process_has_ended(self):
        name = self.start()
        answer = self.run_code(name, "open('a', 'w').write('1')\nimport os; os._exit(3)")
        self.assertEqual((answer["status"], answer["lost_state"]), ("ended", True))
        self.assertEqual(self.run_code(name, "open('a').read()")["logs"], "'1'\n")

    def test_shortens_long_output(self):
        answer = self.run_code(self.start(), "print('a' * 10**6); print('b' * 10**6)")
        self.assertLess(len(answer["logs"]), 110_000)
        self.assertRegex(answer["logs"], r"(?s)^a+\n\[\.\.\. \d+ bytes left out \.\.\.\]\nb+\n$")

    def test_limits_the_number_of_sandboxes(self):
        names = [self.start(256) for _ in range(6)]
        body = {"id": "one-more", "memory_mb": 256, "idle_secs": 600}
        self.assertEqual(request("POST", "/containers", body)[0], 503)
        self.assertEqual(request("POST", "/containers", {**body, "id": names[0]})[0], 409)
        request("DELETE", f"/containers/{names[0]}")
        self.assertEqual(request("GET", f"/containers/{names[0]}/files")[0], 410)
        self.assertEqual(request("POST", "/containers", {**body, "memory_mb": 9999})[0], 400)

    def test_ends_idle_ones(self):
        name = self.start(256, idle_secs=1)
        time.sleep(1.5)
        self.assertEqual(request("GET", f"/containers/{name}/files")[0], 410)
        for _ in range(50):
            left = [process for process in processes() if "runsc" in process]
            if not left:
                break
            time.sleep(0.1)
        self.assertEqual(left, [])


class Attack(Case):
    def test_needs_the_token(self):
        for token in ["", "wrong", TOKEN + "x"]:
            self.assertEqual(request("GET", "/containers/x/files", token=token)[0], 401)

    def test_has_no_network(self):
        logs = self.logs("""
import socket, os
print(sorted(os.listdir("/sys/class/net")) if os.path.exists("/sys/class/net") else [])
for address in ["1.1.1.1", "172.17.0.1", "192.168.1.1", "169.254.169.254"]:
    try:
        socket.create_connection((address, 80), timeout=2); print("REACHED", address)
    except OSError as error: print("no")
try: print("REACHED", socket.gethostbyname("example.com"))
except OSError: print("no")""")
        self.assertNotIn("REACHED", logs)
        self.assertEqual(logs.count("no\n"), 5, logs)

    def test_has_its_own_kernel_and_no_rights(self):
        logs = self.logs("""
import os, ctypes
print(os.uname().release, os.getuid(), sorted(os.environ))
print(open("/proc/self/status").read())
libc = ctypes.CDLL(None, use_errno=True)
print("mount", libc.mount(b"x", b"/tmp", b"tmpfs", 0, None), "setuid", libc.setuid(0))""")
        self.assertIn("gvisor", logs)
        self.assertRegex(logs, r"CapEff:\s+0+\n")
        self.assertIn("mount -1 setuid -1", logs)
        self.assertNotIn("TOKEN", logs)

    def test_sees_nothing_of_the_manager(self):
        logs = self.logs("""
import os
for path in ["/manager.py", "/work", "/run/sandbox", "/opt/gvisor", "/rootfs", "/var/run/docker.sock"]:
    print(path, os.path.exists(path))
for path in ["/x", "/opt/runner/runner.py", "/usr/local/bin/x", "/etc/passwd"]:
    try: open(path, "a").write("x"); print("WROTE", path)
    except OSError: pass
print("pids", sorted(p for p in os.listdir("/proc") if p.isdigit()))
print(b"runsc" in open("/proc/1/cmdline", "rb").read())""")
        self.assertNotIn("True", logs)
        self.assertNotIn("WROTE", logs)
        self.assertRegex(logs, r"pids \['1', '\d+'\]")

    def test_does_not_see_other_sandboxes(self):
        first, second = self.start(256), self.start(256)
        self.run_code(first, "open('/tmp/secret', 'w').write('1'); open('secret', 'w').write('1')")
        logs = self.run_code(second, "import os; print(os.listdir('/tmp'), os.listdir('.'))")["logs"]
        self.assertNotIn("secret", logs)

    def survives(self, code, memory_mb=512, timeout_secs=20):
        """Whatever the code does, a second sandbox and the manager go on."""
        other, name = self.start(256), self.start(memory_mb)
        self.run_code(other, "x = 1")
        body = {"code": code, "timeout_secs": timeout_secs}
        status, answer = request("POST", f"/containers/{name}/run", body)
        self.assertEqual(self.run_code(other, "x")["logs"], "1\n")
        self.assertEqual(request("GET", "/health")[0], 200)
        return name, status, answer

    def test_survives_too_much_memory(self):
        code = "x = [bytearray(100 << 20) for _ in range(100)]"
        _, status, answer = self.survives(code, memory_mb=1024)
        self.assertTrue(status == 500 or "MemoryError" in answer["logs"], answer)

    def test_survives_too_much_memory_of_many_processes(self):
        code = """
import os, time
for _ in range(20):
    if os.fork() == 0:
        x = bytearray(200 << 20); time.sleep(20); os._exit(0)
time.sleep(20)"""
        _, status, answer = self.survives(code)
        self.assertEqual((status, answer["error"]), (500, "it took too much memory"))

    def test_survives_a_full_disk(self):
        code = """
for path in ["/mnt/data/x", "/tmp/x"]:
    try:
        with open(path, "wb") as file:
            for _ in range(400): file.write(bytes(1 << 20))
        print("WROTE")
    except OSError as error: print(error.strerror)
    import os; os.remove(path)"""
        _, status, answer = self.survives(code)
        self.assertEqual((status, answer["logs"]), (200, "No space left on device\n" * 2))

    def test_survives_a_fork_bomb(self):
        code = "import os\nwhile True:\n  try: os.fork()\n  except OSError: pass"
        self.survives(code, timeout_secs=3)
        self.assertLess(len(processes()), 2000)

    def test_survives_much_output(self):
        code = "import os\nwhile True: os.write(1, b'x' * 65536)"
        _, status, answer = self.survives(code, timeout_secs=3)
        self.assertEqual((status, answer["status"]), (200, "timeout"))

    def test_does_not_trust_the_answers(self):
        # Code has the rights of the runner, so it can speak for it.
        forged = """
import os, struct
head = b'%s'
def write(data):
    with open("/proc/1/fd/1", "wb", buffering=0) as out: out.write(data)
write(struct.pack(">I", %d) + head + b"x" * 100)
import time; time.sleep(5)"""
        for head, length in [
            (b'{"id": 2, "ok": true, "size": 9999999999}', None),
            (b'{"id": 2, "ok": true, "size": -1}', None),
            (b'{"id": 2, "ok": true, "size": 3}', None),
            (b"[" * 5000, None),
            (b"x", 4_000_000_000),
        ]:
            code = forged % (head.decode(), length or len(head))
            _, status, _ = self.survives(code, 256, 5)
            self.assertIn(status, (200, 500, 502), head)

    def test_ends_with_its_runner(self):
        name, status, _ = self.survives("import os; os.kill(1, 9)", timeout_secs=3)
        self.assertIn(status, (200, 500))


if __name__ == "__main__":
    unittest.main()
