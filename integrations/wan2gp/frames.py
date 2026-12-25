"""Pictures out of a video, for models that make nothing else."""

import os


def extract(path, count, prefix):
    """Saves pictures spread evenly over a video, with the first and the last one, and returns their
    paths. A shorter video gives all it has."""
    import cv2

    # What a file says about its length is not always right.
    total = sum(1 for _ in _frames(cv2, path, lambda video: video.grab()))
    wanted = positions(total, count)
    pictures = []
    for index, (_, frame) in enumerate(_frames(cv2, path, lambda video: video.read())):
        if index not in wanted:
            continue
        encoded, data = cv2.imencode(".png", frame)
        if not encoded:
            raise RuntimeError("a frame of the video cannot be saved")
        pictures.append(f"{prefix}_{len(pictures)}.png")
        with open(pictures[-1], "wb") as file:
            file.write(data.tobytes())
    if not pictures:
        raise RuntimeError(f"{os.path.basename(path)} has no frames")
    return pictures


def positions(total, count):
    count = min(total, count)
    return [index * (total - 1) // max(1, count - 1) for index in range(count)]


def _frames(cv2, path, step):
    video = cv2.VideoCapture(path)
    try:
        while True:
            result = step(video)
            if not (result[0] if isinstance(result, tuple) else result):
                return
            yield result
    finally:
        video.release()
