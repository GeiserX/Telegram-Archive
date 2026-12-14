# SPDX-License-Identifier: GPL-3.0-or-later
"""Compare streamed exports by their contents, without extracting any paths."""

import io
import re
import zipfile
from datetime import UTC, datetime
from hashlib import sha256

from PIL import Image, ImageChops, ImageStat

from ..viewer.wire import expect

STAMP = re.compile(rb"(?m)^<p>Exported (\d{4}-\d\d-\d\d \d\d:\d\d:\d\d) UTC by Telegram-Archive ")
POSTER = "video_files/203_1_thumb.webp"
PAGES = {"index.html", "messages.html", "css/style.css"}


def check_time(value, start, end, precision):
    if not start - precision < value <= end:
        raise AssertionError(f"generation time {value} outside request {start}..{end}")


def archive(data, start, end, root):
    result = {}
    prefix = f"ChatExport_{root}/"
    with zipfile.ZipFile(io.BytesIO(data)) as z:
        for info in z.infolist():
            name = info.filename.removeprefix(prefix)
            if not info.filename.startswith(prefix) or name in result or info.orig_filename != info.filename:
                raise AssertionError(f"unexpected or duplicate entry {info.filename!r}")
            check_time(datetime(*info.date_time, tzinfo=UTC).timestamp(), start, end, 2)
            expect(info.external_attr >> 16, 0o100644)
            expect(info.compress_type, zipfile.ZIP_DEFLATED if name in PAGES else zipfile.ZIP_STORED)
            body = z.read(info)  # Read through EOF to verify CRC, even for the poster.
            if not body:
                raise AssertionError(f"empty ZIP member {name}")
            if name == "index.html":
                (match,) = STAMP.finditer(body)
                when = datetime.fromisoformat(match[1].decode()).replace(tzinfo=UTC)
                check_time(when.timestamp(), start, end, 1)
                body = body[: match.start(1)] + b"<generated>" + body[match.end(1) :]
            result[name] = body
    return result


def verify_archive(entries, files, *, poster=False, missing=False):
    expected = PAGES | files.keys() | ({POSTER} if poster else set())
    if expected != entries.keys():
        raise AssertionError(f"ZIP member mismatch {sorted(expected ^ entries.keys())}")
    page = entries["messages.html"]
    index = entries["index.html"]
    if b'href="messages.html"' not in index or b'id="message' not in page or b'href="css/style.css"' not in page:
        raise AssertionError("missing page, messages or stylesheet link")
    for name, source in files.items():
        if entries[name] != source:
            raise AssertionError(f"{name} differs from demo file")
        if f'href="{name}"'.encode() not in page:
            raise AssertionError(f"missing attachment link to {name}")
    if poster:
        if f'poster="{POSTER}"'.encode() not in page or b"<video" not in page:
            raise AssertionError("missing video player or poster link")
    elif b"<video" in page:
        raise AssertionError("unexpected video player")
    if missing:
        reason = b"Missing from the archive&#x27;s storage"
        if reason + b": 1" not in index or reason not in page or b"Not downloaded to the archive: 3" not in index:
            raise AssertionError("missing storage or download explanation")


def webp_diff(left, right, size):
    images = []
    for data in (left, right):
        with Image.open(io.BytesIO(data), formats=["WEBP"]) as image:
            expect(image.size, size)
            expect(image.n_frames, 1)
            images.append(image.convert("RGBA"))
    if left == right:
        return ""
    delta = ImageChops.difference(*images)
    maximum = max(hi for _, hi in delta.getextrema())
    mean = sum(ImageStat.Stat(delta).mean[:3]) / 3
    return (
        f"WebP {size[0]}x{size[1]} {left[12:16]!r}/{right[12:16]!r} bytes {len(left)}/{len(right)}, "
        f"mean absolute RGB error {mean:.4f}, max RGBA error {maximum}"
    )


def archive_diffs(left, right):
    if list(left) != list(right):
        yield "different ordered ZIP member names"
    for name, body in left.items():
        if name not in right:
            continue
        other = right[name]
        if name == POSTER:
            if diff := webp_diff(body, other, (320, 180)):
                yield f"{name}: {diff}"
        elif body != other:
            offset = next(
                (i for i, (a, b) in enumerate(zip(body, other, strict=False)) if a != b), min(len(body), len(other))
            )
            if name in PAGES:
                a, b = body[offset:], other[offset:]
                tail = 0
                while tail < min(len(a), len(b)) and a[-1 - tail] == b[-1 - tail]:
                    tail += 1
                a, b = a[: len(a) - tail], b[: len(b) - tail]
                yield f"{name} at byte {offset}: {len(a)} bytes {a[:32]!r} vs {len(b)} bytes {b[:32]!r}"
            else:
                yield f"{name} at byte {offset}: SHA256 {sha256(body).hexdigest()} vs {sha256(other).hexdigest()}"
