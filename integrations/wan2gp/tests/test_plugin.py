import http.client
import importlib.util
import json
import os
import time
import unittest
from types import SimpleNamespace
from unittest import mock

from ..engine import Engine
from ..frames import extract, positions
from ..jobs import KEEP_SECONDS, Jobs
from ..server import _part, start
from .fake import PNG, FakeSession

KEY = "secret-ü"


class PluginTest(unittest.TestCase):
    def setUp(self):
        self.wangp = FakeSession()
        self.now = 0
        self.jobs = Jobs(Engine(lambda: self.wangp), clock=lambda: self.now, extract=self.wangp.extract)
        self.server = start(self.jobs, "127.0.0.1", 0, KEY, poll_interval=0.01)
        self.addCleanup(self.stop)

    def stop(self):
        self.server.shutdown()
        self.server.server_close()
        self.jobs.close()
        self.wangp._folder.cleanup()

    def send(self, method, path, body=None, *, key=KEY, headers=None):
        connection = http.client.HTTPConnection(*self.server.server_address, timeout=5)
        self.addCleanup(connection.close)
        if isinstance(body, dict):
            body = json.dumps(body).encode()
        headers = {"authorization": f"Bearer {key}".encode(), **(headers or {})}
        connection.request(method, path, body, headers)
        response = connection.getresponse()
        return response.status, response.read(), response.headers

    def ask(self, method, path, body=None):
        status, data, _ = self.send(method, path, body)
        return status, json.loads(data)

    def submit(self, id, model="ltx2", kind="video", files=None, **settings):
        settings = {"prompt": "waves", **settings}
        return self.ask("PUT", f"/jobs/{id}", {"model": model, "kind": kind, "settings": settings, "files": files or {}})

    def upload(self, id):
        self.assertEqual(self.send("PUT", f"/files/{id}", PNG)[0], 200)

    def wait(self, condition):
        for _ in range(200):
            if condition():
                return
            time.sleep(0.01)
        self.fail("did not happen within 2 seconds")

    def state(self, id):
        return self.ask("GET", f"/jobs/{id}")[1]

    def running(self, count):
        self.wait(lambda: len(self.wangp.jobs) == count)
        return self.wangp.jobs[-1]

    def refused(self, answer, *words):
        status, body = answer
        self.assertEqual(status, 400, body)
        for word in words:
            self.assertIn(word, body["error"]["message"])

    def test_every_request_needs_the_key(self):
        for key in ("", "wrong", KEY + "x"):
            for line in (("GET", "/health"), ("GET", "/jobs/a"), ("PUT", "/files/a", PNG), ("DELETE", "/jobs/a")):
                self.assertEqual(self.send(*line, key=key)[0], 401)
        self.assertEqual(self.ask("GET", "/health"), (200, {"status": "ok"}))
        with self.assertRaises(ValueError):
            start(self.jobs, "0.0.0.0", 0, "")

    def test_wangp_may_need_a_moment(self):
        def fail():
            raise RuntimeError("starting")

        self.jobs.engine._open = fail
        self.assertEqual(self.ask("GET", "/health")[0], 503)
        self.jobs.engine._open = lambda: self.wangp
        self.assertEqual(self.ask("GET", "/health")[0], 200)

    def test_models_are_described(self):
        image = self.ask("GET", "/models/qwen_image")[1]["capabilities"]
        self.assertTrue(image["image_generation"] and image["image_edit"])
        self.assertEqual((image["video_generation"], image["max_images"]), (False, 4))
        video = self.ask("GET", "/models/ltx2")[1]["capabilities"]
        self.assertTrue(video["video_generation"] and video["first_frame"] and video["last_frame"])
        self.assertEqual((video["fps"], video["default_size"]), (24, "832x480"))
        self.assertEqual(self.ask("GET", "/models/nope")[0], 404)
        self.assertIn("style.safetensors", self.ask("GET", "/models/ltx2")[1]["loras"])
        self.assertEqual(self.ask("GET", "/models/wan_t2v")[1]["loras"], [])

    def test_only_some_guides_start_from_a_picture(self):
        for model, can in (
            ("wan_pictures", True),
            ("minimax", True),
            ("qwen_image", False),
            # A higher strength keeps more of the picture.
            ("ltx2_pictures", False),
            # WanGP drops the "G".
            ("krea2", False),
        ):
            capabilities = self.ask("GET", f"/models/{model}")[1]["capabilities"]
            self.assertEqual(capabilities["image_to_image"], can, model)
        self.upload("a")
        files = {"image_guide": ["a"]}
        self.refused(self.submit("x", model="ltx2_pictures", kind="image", files=files), "start from a picture")

    def test_a_video_from_a_picture(self):
        self.upload("in1")
        status, job = self.submit("j1", files={"image_start": ["in1"]}, video_length="2.5s", seed=2**60 + 5)
        self.assertEqual((status, job["status"] in ("queued", "in_progress")), (202, True))
        task = self.running(1)
        settings = task.settings
        self.assertEqual((settings["video_length"], settings["seed"]), ("2.500s", 5))
        self.assertEqual((settings["image_mode"], settings["num_inference_steps"]), (0, 8))
        self.assertEqual(settings["multi_prompts_gen_type"], "FG")
        with open(settings["image_start"], "rb") as file:
            self.assertEqual(file.read(), PNG)
        task.events.put("progress", type("P", (), {"progress": 40, "phase": "inference"}))
        self.wait(lambda: self.state("j1")["progress"] == 40)
        self.assertEqual(self.state("j1")["phase"], "inference")
        task.end(self.wangp.save(1))
        self.wait(lambda: self.state("j1")["status"] == "completed")
        self.assertFalse(os.path.exists(settings["image_start"]))
        status, data, headers = self.send("GET", "/jobs/j1/files/0")
        self.assertEqual((status, data, headers["content-type"]), (200, PNG, "image/png"))
        self.assertEqual(self.send("GET", "/jobs/j1/files/1")[0], 404)

    def test_jobs_run_one_after_the_other(self):
        for id in ("a", "b", "c"):
            self.submit(id, prompt=id)
        first = self.running(1)
        time.sleep(0.05)
        self.assertEqual(len(self.wangp.jobs), 1)
        self.assertEqual(self.state("b")["status"], "queued")
        first.end(self.wangp.save("a"))
        second = self.running(2)
        self.assertEqual(second.settings["prompt"], "b")
        second.end(errors=["out of memory"])
        self.running(3).end(self.wangp.save("c"))
        self.wait(lambda: self.state("c")["status"] == "completed")
        self.assertEqual([self.state(id)["files"] for id in "abc"], [["a_0.png"], [], ["c_0.png"]])
        self.assertEqual(self.state("b")["error"], {"message": "out of memory"})

    def test_the_same_id_starts_one_job(self):
        self.submit("a")
        self.running(1)
        self.assertEqual(self.submit("a")[1]["status"], "in_progress")
        self.wangp.jobs[0].end(self.wangp.save("a"))
        self.wait(lambda: self.state("a")["status"] == "completed")
        self.assertEqual(self.submit("a")[1]["status"], "completed")
        self.assertEqual(len(self.wangp.jobs), 1)

    def test_jobs_can_be_cancelled(self):
        self.submit("running")
        self.running(1)
        self.submit("waiting")
        self.assertEqual(self.ask("DELETE", "/jobs/waiting")[0], 200)
        self.assertEqual(self.state("waiting")["status"], "cancelled")
        self.assertEqual(self.ask("DELETE", "/jobs/running")[0], 200)
        self.wait(lambda: self.state("running")["status"] == "cancelled")
        self.assertEqual(len(self.wangp.jobs), 1)
        # Now it is only forgotten.
        self.assertEqual(self.ask("DELETE", "/jobs/running")[0], 200)
        self.assertEqual(self.ask("GET", "/jobs/running")[0], 404)
        self.assertEqual(self.ask("DELETE", "/jobs/running")[0], 404)

    def test_an_error_of_wangp_does_not_stop_the_queue(self):
        submit = self.wangp.submit_task
        self.wangp.submit_task = lambda _settings: 1 / 0
        self.submit("bad")
        self.wait(lambda: self.state("bad")["status"] == "failed")
        self.wangp.submit_task = submit
        self.submit("good")
        self.running(1)

    def test_files_and_unknown_settings_are_refused(self):
        for name, value in (
            ("image_start", "/etc/passwd"),
            ("video_source", "/etc/passwd"),
            ("activated_loras", ["https://example.com/x.safetensors"]),
            ("mode", "edit_remux"),
            ("model_type", "other"),
        ):
            self.refused(self.submit("x", **{name: value}), name)
        self.refused(self.submit("x", loras=[{"name": "https://example.com/x"}]), "LoRA")
        self.refused(self.submit("x", files={"image_start": ["/etc/passwd"]}), "not uploaded")
        self.refused(self.submit("x", files={"image_start": "in1"}), "list")
        self.upload("in1")
        self.refused(self.submit("x", files={"video_source": ["in1"]}), "video_source")
        self.refused(self.ask("PUT", "/files/a", b"#!/bin/sh"), "PNG")
        for id in ("..%2fx", "a.b", "a" * 101):
            self.assertEqual(self.send("PUT", f"/files/{id}", PNG)[0], 404)
        self.assertEqual(self.wangp.jobs, [])

    def test_wrong_values_are_refused(self):
        for settings, word in (
            ({"prompt": " "}, "prompt"),
            ({"prompt": 1}, "prompt"),
            ({"seed": 1.5}, "seed"),
            ({"seed": True}, "seed"),
            ({"guidance_scale": "nan"}, "guidance_scale"),
            ({"num_inference_steps": 0}, "num_inference_steps"),
            ({"resolution": "big"}, "size"),
            ({"resolution": "0x5"}, "size"),
            ({"video_length": "-1s"}, "length"),
            ({"video_length": "s"}, "video_length"),
            ({"batch_size": 2}, "one video"),
            ({"denoising_strength": 0.5}, "picture"),
        ):
            self.refused(self.submit("x", **settings), word)
        self.refused(self.submit("x", model="from_picture", kind="image"), "image")
        self.refused(self.submit("x", model="music", kind="audio"), "audio")
        self.refused(self.submit("x", model="qwen_image", kind="image", batch_size=5), "4")
        self.assertEqual(self.submit("x", model="nope")[0], 404)
        self.assertEqual(self.ask("PUT", "/jobs/x", b"{")[0], 400)
        self.assertEqual(self.ask("PUT", "/jobs/x", b"[]")[0], 400)

    def test_a_model_can_need_a_picture_to_start_with(self):
        can = self.ask("GET", "/models/from_picture")[1]["capabilities"]
        self.assertEqual((can["text_to_video"], can["first_frame"], can["image_from_video"]), (False, True, False))
        self.refused(self.submit("x", model="from_picture"), "start")
        self.upload("a")
        self.assertEqual(self.submit("x", model="from_picture", files={"image_start": ["a"]})[0], 202)

    def test_inputs_must_fit_the_model(self):
        for id in ("a", "b"):
            self.upload(id)
        self.refused(self.submit("x", model="wan_t2v", files={"image_start": ["a"]}), "start")
        self.refused(self.submit("x", model="wan_t2v", files={"image_end": ["a"]}), "end")
        self.refused(self.submit("x", files={"image_start": ["a", "b"]}), "one picture")
        self.refused(self.submit("x", files={"image_refs": ["a"]}), "video")
        two = {"image_refs": ["a", "b"]}
        self.refused(self.submit("x", model="one_reference", kind="image", files=two), "1")
        # What was refused can be sent again.
        self.assertEqual(self.submit("x", model="qwen_image", kind="image", files=two)[0], 202)
        settings = self.running(1).settings
        self.assertEqual((len(settings["image_refs"]), settings["video_prompt_type"]), (2, "KI"))
        self.assertEqual(settings["remove_background_images_ref"], 0)

    def test_pictures_with_and_without_a_start(self):
        self.submit("plain", model="qwen_image", kind="image", batch_size=3)
        task = self.running(1)
        self.assertEqual((task.settings["image_mode"], task.settings["video_prompt_type"]), (1, ""))
        task.end(self.wangp.save("p", 3))
        self.upload("a")
        files = {"image_guide": ["a"]}
        self.submit("guided", model="wan_pictures", kind="image", files=files, denoising_strength=0.6)
        settings = self.running(2).settings
        self.assertEqual((settings["video_prompt_type"], settings["denoising_strength"]), ("GUV", 0.6))
        self.assertEqual(len(self.state("plain")["files"]), 3)

    def test_a_video_model_makes_pictures(self):
        capabilities = self.ask("GET", "/models/ltx2")[1]["capabilities"]
        self.assertTrue(capabilities["image_from_video"])
        self.assertFalse(capabilities["image_generation"] or capabilities["image_edit"])
        self.assertFalse(self.ask("GET", "/models/qwen_image")[1]["capabilities"]["image_from_video"])
        for number, (id, model, settings, frames, count) in enumerate((
            ("a", "ltx2", {}, 17, 5),
            ("b", "ltx2", {"batch_size": 2}, 17, 2),
            ("c", "one_frame", {}, 1, 1),
        ), 1):
            self.assertEqual(self.submit(id, model=model, kind="image", **settings)[0], 202)
            task = self.running(number)
            self.assertEqual((task.settings["image_mode"], task.settings["video_length"]), (0, frames))
            self.assertNotIn("batch_size", task.settings)
            video = self.wangp.save(id)[0]
            task.end([video])
            self.wait(lambda: self.state(id)["status"] == "completed")
            self.assertEqual(self.wangp.extracted, (str(video), count))
            self.assertEqual(self.state(id)["files"], [f"{id}_still_{index}.png" for index in range(count)])
            self.assertEqual(self.send("GET", f"/jobs/{id}/files/{count - 1}")[1], PNG)
            picture = self.jobs.output(id, 0)
            self.assertEqual(self.ask("DELETE", f"/jobs/{id}")[0], 200)
            self.assertFalse(os.path.exists(picture))
            self.assertTrue(video.exists())
        self.refused(self.submit("x", kind="image", batch_size=6), "5")
        self.refused(self.submit("x", model="one_frame", kind="image", batch_size=2), "1")
        self.refused(self.submit("x", kind="image", video_length=5), "length")
        self.upload("in1")
        for name in ("image_refs", "image_guide", "image_start"):
            self.refused(self.submit("x", kind="image", files={name: ["in1"]}))

    def test_a_video_that_cannot_be_read_fails(self):
        def fail(*_):
            raise RuntimeError("no frames")

        self.jobs._extract = fail
        self.submit("a", kind="image")
        self.running(1).end(self.wangp.save("a"))
        self.wait(lambda: self.state("a")["status"] == "failed")
        self.assertEqual(self.state("a")["error"], {"message": "no frames"})

    def test_frames_are_spread_evenly(self):
        for total, count, expected in (
            (17, 5, [0, 4, 8, 12, 16]),
            (124, 5, [0, 30, 61, 92, 123]),
            (3, 5, [0, 1, 2]),
            (17, 1, [0]),
            (1, 5, [0]),
            (0, 5, []),
        ):
            self.assertEqual(positions(total, count), expected)

    def test_frames_are_read_from_a_video(self):
        class Video:
            left = 0

            def __init__(self, _path):
                self.left = 17

            def grab(self):
                self.left -= 1
                return self.left >= 0

            def read(self):
                return (True, 17 - self.left) if self.grab() else (False, None)

            def release(self):
                pass

        encoded = SimpleNamespace(
            VideoCapture=Video, imencode=lambda _format, frame: (True, SimpleNamespace(tobytes=lambda: bytes([frame])))
        )
        with mock.patch.dict("sys.modules", cv2=encoded):
            paths = extract("video.mp4", 5, str(self.wangp.outputs / "x"))
        frames = []
        for path in paths:
            with open(path, "rb") as file:
                frames.append(file.read()[0] - 1)
        self.assertEqual(frames, [0, 4, 8, 12, 16])

    def test_large_seeds_are_reduced(self):
        for id, seed, expected in (("a", 2**32 - 1, 2**32 - 1), ("b", 2**32 + 7, 7), ("c", -1, -1)):
            self.submit(id, seed=seed)
            job = self.running("abc".index(id) + 1)
            self.assertEqual(job.settings["seed"], expected)
            job.end(self.wangp.save(id))

    def test_loras_have_a_scale(self):
        loras = [{"name": "style.safetensors", "scale": 0.8}, {"name": "sub/fast.safetensors"}]
        self.submit("a", loras=loras)
        settings = self.running(1).settings
        self.assertEqual(settings["activated_loras"], ["style.safetensors", "sub/fast.safetensors"])
        self.assertEqual(settings["loras_multipliers"], "0.8 1")
        self.refused(self.submit("b", model="wan_t2v", loras=loras), "LoRA")

    def test_old_jobs_and_files_are_forgotten(self):
        self.upload("unused")
        path = self.jobs._files["unused"][0]
        self.submit("a")
        output = self.wangp.save("a")[0]
        self.running(1).end([output])
        self.wait(lambda: self.state("a")["status"] == "completed")
        self.now = KEEP_SECONDS + 1
        self.assertEqual(self.ask("GET", "/jobs/a")[0], 404)
        self.assertFalse(os.path.exists(path))
        # It belongs to the gallery of WanGP.
        self.assertTrue(output.exists())

    def test_parts_of_a_file(self):
        self.submit("a")
        self.running(1).end(self.wangp.save("a"))
        self.wait(lambda: self.state("a")["status"] == "completed")
        status, data, headers = self.send("GET", "/jobs/a/files/0", headers={"range": "bytes=2-5"})
        self.assertEqual((status, data), (206, PNG[2:6]))
        self.assertEqual(headers["content-range"], f"bytes 2-5/{len(PNG)}")
        self.assertEqual(self.send("GET", "/jobs/a/files/0", headers={"range": "bytes=999-"})[0], 416)
        for header, expected in (
            ("bytes=-3", (7, 9)),
            ("bytes=-30", (0, 9)),
            ("bytes=4-", (4, 9)),
            ("bytes=4-99", (4, 9)),
            ("bytes=-0", ()),
            ("bytes=5-4", None),
            ("bytes=-", None),
            ("items=1-2", None),
            (None, None),
        ):
            self.assertEqual(_part(header, 10), expected, header)

    @unittest.skipUnless(importlib.util.find_spec("PIL"), "needs Pillow, which WanGP has")
    def test_pictures_are_converted(self):
        from PIL import Image

        path = self.wangp.outputs / "real.png"
        Image.new("RGBA", (4, 4), "red").save(path)
        self.submit("a")
        self.running(1).end([path])
        self.wait(lambda: self.state("a")["status"] == "completed")
        for wanted, start in (("png", b"\x89PNG"), ("jpeg", b"\xff\xd8\xff"), ("webp", b"RIFF")):
            status, data, headers = self.send("GET", f"/jobs/a/files/0?format={wanted}")
            self.assertEqual((status, headers["content-type"]), (200, f"image/{wanted}"))
            self.assertTrue(data.startswith(start))
        self.assertEqual(self.send("GET", "/jobs/a/files/0?format=gif")[0], 400)

    def test_a_connection_is_used_again(self):
        connection = http.client.HTTPConnection(*self.server.server_address, timeout=5)
        self.addCleanup(connection.close)
        for _ in range(3):
            connection.request("PUT", "/files/a", PNG, {"authorization": f"Bearer {KEY}".encode()})
            response = connection.getresponse()
            self.assertEqual((response.status, response.read()), (200, b'{"id": "a"}'))


if __name__ == "__main__":
    unittest.main()
