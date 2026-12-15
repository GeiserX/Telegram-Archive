# SPDX-License-Identifier: GPL-3.0-or-later
"""Plant defects in real Python HTTP replies and require the driver to catch each."""

import argparse
import io
import shutil
import zipfile
from contextlib import contextmanager, redirect_stdout
from pathlib import Path
from unittest.mock import patch

import httpx
from PIL import Image

from . import __main__ as driver
from .compare import POSTER


def repaint(data):
    with Image.open(io.BytesIO(data)) as img:
        image = img.convert("RGB")
    image.putpixel((0, 0), (255, 0, 255))
    out = io.BytesIO()
    image.save(out, format="WEBP", lossless=True)
    return out.getvalue()


def corrupt_zip(data, cold):
    out = io.BytesIO()
    with zipfile.ZipFile(io.BytesIO(data)) as source, zipfile.ZipFile(out, "w") as target:
        for info in source.infolist():
            body = source.read(info)
            if cold and info.filename.endswith(POSTER):
                body = repaint(body)
            elif info.filename.endswith("/files/205_1.png") and not cold:
                body = body[:-1] + bytes([body[-1] ^ 1])
            elif info.filename.endswith(("/css/style.css", "/messages.html", "/index.html")):
                body += b" "
            target.writestr(info, body)  # Recompute CRCs so a valid ZIP reaches the comparisons.
    return out.getvalue()


def mutate(response, cold):
    path = response.request.url.path
    data = response.content
    if response.headers.get("content-type") == "application/zip":
        data = corrupt_zip(data, cold)
    elif (
        path.startswith("/media/thumb/") and path.endswith(("/200_photo", "/203_video")) and response.status_code == 200
    ):
        data = repaint(data)
    elif path.endswith("/434_video") and response.status_code == 404:
        data = b'{"detail":"wrong explanation"}'
    elif path.endswith("/205_document") and not path.startswith("/media/thumb/"):
        data = data[::-1]
    else:
        return response
    headers = response.headers.copy()
    if "content-length" in headers:
        headers["content-length"] = str(len(data))
    # Keep streamed responses streamed. Passing content= would invent a Content-Length.
    changed = httpx.Response(
        response.status_code, headers=headers, stream=httpx.ByteStream(data), request=response.request
    )
    changed.read()
    return changed


start_pair = driver.viewers


@contextmanager
def planted(*args, cold=False):
    with start_pair(*args, cold=cold) as peers:
        client = peers[1].client
        send = client.send

        def changed(*args, **kwargs):
            return mutate(send(*args, **kwargs), cold)

        with patch.object(client, "send", changed):
            yield peers


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--demo", required=True, type=Path)
    args = parser.parse_args()
    if not (ffmpeg := shutil.which("ffmpeg")):
        parser.error("ffmpeg required")
    output = io.StringIO()
    with patch.object(driver, "viewers", planted), redirect_stdout(output):
        failed = driver.run(args.demo, driver.PYTHON, Path(ffmpeg).absolute())
    lines = output.getvalue().splitlines()
    failures = {line.split()[1]: line for line in lines if line.startswith("FAIL ")}
    expected = {
        "thumbnail/200_photo": ["WebP"],
        "thumbnail/203_video": ["WebP"],
        "original/205_document": ["original differs"],
        "download/205_document": ["original differs"],
        "range/205_document": ["original differs"],
        "unavailable/434_video": ["detail"],
        "unavailable/thumb/434_video": ["detail"],
        "zip/text": ["messages.html", "css/style.css", "index.html"],
        "zip/links": ["files/205_1.png"],
        "zip/missing": ["messages.html", "css/style.css", "index.html"],
        "zip/voice-stickers": ["messages.html", "css/style.css", "index.html"],
        "zip/warm-poster": ["files/205_1.png"],
        "zip/cold-poster": [POSTER, "WebP", "messages.html", "css/style.css", "index.html"],
    }
    if (
        not failed
        or failures.keys() != expected.keys()
        or any(token not in failures[name] for name, tokens in expected.items() for token in tokens)
    ):
        raise AssertionError(output.getvalue())
    print(f"Detected all {len(expected)} planted failures")


if __name__ == "__main__":
    main()
