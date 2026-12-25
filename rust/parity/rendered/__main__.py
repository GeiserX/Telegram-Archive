# SPDX-License-Identifier: GPL-3.0-or-later
"""Exercise two loopback viewers on isolated copies of a generated SQLite demo."""

import argparse
import inspect
import re
import secrets
import shutil
import socket
import sqlite3
import subprocess
import sys
import tempfile
import time
from contextlib import ExitStack, closing, contextmanager
from email.utils import parsedate_to_datetime
from pathlib import Path
from urllib.parse import quote

from ..viewer.__main__ import HOST, PYTHON, environment, ready, start, stop
from ..viewer.scenarios import EPOCH, get, post
from ..viewer.wire import Peer, compare, expect
from .compare import POSTER, archive, archive_diffs, check_time, verify_archive, webp_diff

BOOK = "Book Club"
MISSING = "orsonquill"
HIKERS = "Weekend Hikers"
KINDS = "&media=photo,video,gif,file,sticker,voice,video_note"
FOLDERS = {
    "photo": "photos",
    "video": "video_files",
    "animation": "animations",
    "document": "files",
    "sticker": "stickers",
    "voice": "voice_messages",
}


def prepare(demo, dest):
    src = demo / "backups"
    marker = src / ".telegram-archive-demo"
    if marker.read_bytes() != b"demo archive written by scripts/generate_dummy_db.py\n":
        raise ValueError("expected a marked synthetic demo")
    wal = src / "telegram_backup.db-wal"
    if wal.exists() and wal.stat().st_size:
        raise ValueError("use a closed, checkpointed demo")
    dest.mkdir()
    media = dest / "media"
    shutil.copytree(src / "media", media, ignore=shutil.ignore_patterns(".thumbs"))
    shutil.copyfile(src / "telegram_backup.db", dest / "archive.db")
    refs = {}
    files = {BOOK: {}, MISSING: {}, HIKERS: {}}
    with closing(sqlite3.connect(dest / "archive.db")) as db:
        states = db.execute(
            """SELECT m.message_id,m.type,m.downloaded,m.skip_reason
               FROM media m JOIN chats c ON (m.chat_id,m.account_id)=(c.id,c.account_id)
               WHERE c.username=? AND m.message_id BETWEEN 431 AND 434 ORDER BY m.message_id""",
            (MISSING,),
        ).fetchall()
        expect(
            states,
            [
                (431, "photo", 0, "oversize"),
                (432, "document", 0, "filtered"),
                (433, "photo", 0, None),
                (434, "video", 1, None),
            ],
        )
        rows = db.execute(
            """SELECT coalesce(c.title,c.username),c.ref,m.id,m.account_id,m.message_id,m.type,m.file_path
               FROM media m JOIN chats c ON (m.chat_id,m.account_id)=(c.id,c.account_id)
               WHERE m.downloaded=1 ORDER BY m.message_id"""
        ).fetchall()
        for chat, ref, key, account, message, kind, stored in rows:
            if chat not in files or kind not in FOLDERS:
                continue
            expect(refs.setdefault(chat, ref), ref)
            path = media / stored
            if not path.resolve().is_relative_to(media):
                raise ValueError("expected demo-relative media")
            if chat == MISSING and message == 434:
                expect(path.exists(), False)
                continue
            if chat == BOOK and message == 205:
                # A real PNG in deeper storage, still addressed by the opaque chat ref and media key.
                nested = path.parent / "imports" / "book club" / path.name
                nested.parent.mkdir(parents=True)
                path.rename(nested)
                path = nested
                db.execute(
                    "UPDATE media SET file_path=? WHERE account_id=? AND id=?",
                    (str(path.relative_to(media)), account, key),
                )
            files[chat][f"{FOLDERS[kind]}/{message}_1{path.suffix}"] = path.read_bytes()
        db.commit()
    expect({chat: len(items) for chat, items in files.items()}, {BOOK: 7, MISSING: 2, HIKERS: 15})
    return refs, files


def _start(stack, command, home, source, password, key, callback, settings):
    if len(inspect.signature(start).parameters) >= 8:
        return start(stack, command, home, source, password, key, callback, settings)
    home.mkdir()
    archive = shutil.copytree(source, home / "data")
    with socket.socket() as sock:
        sock.bind((HOST, 0))
        port = sock.getsockname()[1]
    env = (
        environment(home)
        | {
            "BACKUP_PATH": str(archive),
            "DATABASE_PATH": str(archive / "archive.db"),
            "SESSION_DIR": str(home / "sessions"),
            "VIEWER_HOST": HOST,
            "VIEWER_PORT": str(port),
            "VIEWER_USERNAME": "sample-admin",
            "VIEWER_PASSWORD": password,
            "VIEWER_TIMEZONE": "UTC",
            "PARITY_EPOCH": str(EPOCH),
            "INTERNAL_PUSH_SECRET": key.hex(),
            "TRANSCRIPTION_ENABLED": str(callback).lower(),
            "PUSH_NOTIFICATIONS": "off",
            "MEDIA_OPEN_CMD": "test -f %PATH%",
            "MEDIA_OPEN_PATH_CMD": "test -d %DIR%",
        }
        | settings
    )
    log = stack.enter_context((home / "server.log").open("wb"))
    child = subprocess.Popen(command, env=env, stdin=subprocess.DEVNULL, stdout=log, stderr=subprocess.STDOUT)
    stack.callback(stop, child)
    return child, port


@contextmanager
def viewers(root, candidate, ffmpeg, *, cold=False):
    password = secrets.token_hex(16)
    key = secrets.token_bytes(32)
    login = post("/api/login", body={"username": "sample-admin", "password": password})
    with ExitStack() as stack:
        servers = []
        for side, command in (("python", PYTHON), ("candidate", candidate)):
            home = root / (f"cold-{side}" if cold else side)
            settings = {"PATH": f"{ffmpeg.parent}:/usr/bin:/bin", "THUMBNAIL_CACHE_DIR": str(home / "cache")}
            servers.append(_start(stack, command, home, root / "demo", password, key, False, settings))
        peers = []
        for child, port in servers:
            ready(child, port)
            peer = Peer(f"http://{HOST}:{port}", key)
            stack.callback(peer.close)
            peers.append(peer)
        compare(*(peer.step(login) for peer in peers))
        yield peers


def request(peer, url, status=200, headers=None):
    start_time = time.time()
    response = peer.client.get(url, headers=headers)
    end_time = time.time()
    expect(response.status_code, status)
    fields = (
        peer.headers(response, get(url, status))
        if len(inspect.signature(peer.headers).parameters) >= 2
        else peer.headers(response)
    )
    if "content-length" in fields:
        expect(fields["content-length"], [str(len(response.content))])
    return fields, response.content, start_time, end_time


def export(peers, ref, chat, options, files, *, poster=False, warm=None):
    url = f"/api/chats/{ref}/export?format=html{options}"
    results = []
    for i, peer in enumerate(peers):
        headers, data, begin, end = request(peer, url)
        expect(headers["content-type"], ["application/zip"])
        expect(headers["content-disposition"], [f"attachment; filename*=UTF-8''{quote(chat)}_export.zip"])
        expect(headers["cache-control"], ["private, no-store"])
        entries = archive(data, begin, end, chat)
        verify_archive(entries, files, poster=poster, missing=chat == MISSING)
        if warm is not None and entries[POSTER] != warm[i]:
            raise AssertionError("export did not reuse cached video thumbnail bytes")
        results.append((headers, entries))
    (a, left), (b, right) = results
    compare(a, b)
    diffs = list(archive_diffs(left, right))
    if diffs:
        raise AssertionError(" | ".join(diffs))


def original(peers, url, source, *, partial=False):
    responses = []
    for peer in peers:
        headers, body, _, _ = request(peer, url, 206 if partial else 200, {"Range": "bytes=7-39"} if partial else {})
        if body != (source[7:40] if partial else source):
            raise AssertionError("original differs from demo file")
        responses.append(headers)
    compare(*responses)


def unavailable(peers, url, detail):
    responses = [peer.step(get(url, 404)) for peer in peers]
    compare(*responses)
    compare(responses[0]["body"], {"detail": detail})


def thumbnail(peer, suffix):
    url = f"/media/thumb/320/{suffix}"
    headers, body, begin, end = request(peer, url)
    expect(headers["content-type"], ["image/webp"])
    expect(headers["content-length"], [str(len(body))])
    expect(headers["cache-control"], ["private, no-cache"])
    (tag,) = headers["etag"]
    if not re.fullmatch(r'"[0-9a-f]{32}"', tag):
        raise AssertionError("invalid thumbnail ETag")
    (stamp,) = headers["last-modified"]
    check_time(parsedate_to_datetime(stamp).timestamp(), begin, end, 1)
    alias, cached, _, _ = request(peer, f"/media/thumb/200/{suffix}")
    compare(headers, alias)
    if body != cached:
        raise AssertionError("cache alias changed WebP bytes")
    conditional, empty, _, _ = request(peer, f"/media/thumb/400/{suffix}", 304, {"If-None-Match": tag})
    expect(empty, b"")
    expect(conditional.pop("etag"), [tag])
    expect(conditional["cache-control"], ["private, no-cache"])
    del headers["etag"], headers["last-modified"], headers["content-length"]
    return (headers, conditional), body


class Checks:
    def __init__(self):
        self.total = self.failed = 0

    @contextmanager
    def case(self, label):
        self.total += 1
        try:
            yield
        except Exception as error:
            self.failed += 1
            print(f"FAIL {label} {type(error).__name__} {error}", flush=True)
        else:
            print(f"PASS {label}", flush=True)


def run(demo, candidate, ffmpeg):
    checks = Checks()
    with tempfile.TemporaryDirectory(prefix="rendered-") as directory:
        root = Path(directory).resolve()
        refs, files = prepare(demo, root / "demo")
        book = refs[BOOK]
        with viewers(root, candidate, ffmpeg) as peers:
            warm = None
            for key, size in [
                ("200_photo", (180, 320)),
                ("201_photo", (320, 16)),
                ("202_photo", (50, 50)),
                ("205_document", (320, 240)),
                ("203_video", (320, 180)),
            ]:
                with checks.case(f"thumbnail/{key}"):
                    (a, left), (b, right) = [thumbnail(peer, f"{book}/{key}") for peer in peers]
                    if key == "203_video":
                        warm = [left, right]
                    compare(list(a), list(b))
                    if diff := webp_diff(left, right, size):
                        raise AssertionError(diff)
            for key, name in [("205_document", "files/205_1.png"), ("203_video", "video_files/203_1.mp4")]:
                url = f"/media/{book}/{key}"
                with checks.case(f"original/{key}"):
                    original(peers, url, files[BOOK][name])
                with checks.case(f"download/{key}"):
                    original(peers, url + "?download=1", files[BOOK][name])
                with checks.case(f"range/{key}"):
                    original(peers, url, files[BOOK][name], partial=True)
            for key in ("431_photo", "432_document", "433_photo", "434_video"):
                suffix = f"{refs[MISSING]}/{key}"
                with checks.case(f"unavailable/{key}"):
                    unavailable(peers, f"/media/{suffix}", "File not found")
                with checks.case(f"unavailable/thumb/{key}"):
                    unavailable(peers, f"/media/thumb/320/{suffix}", "Thumbnail not available")
            with checks.case("zip/text"):
                export(peers, book, BOOK, "", {})
            with checks.case("zip/links"):
                export(peers, book, BOOK, KINDS + "&players=false", files[BOOK])
            with checks.case("zip/missing"):
                export(peers, refs[MISSING], MISSING, KINDS, files[MISSING])
            with checks.case("zip/voice-stickers"):
                export(peers, refs[HIKERS], HIKERS, KINDS, files[HIKERS])
            with checks.case("zip/warm-poster"):
                if warm is None:
                    raise AssertionError("video thumbnail unavailable")
                export(peers, book, BOOK, KINDS, files[BOOK], poster=True, warm=warm)
        # The reference populates its thumbnail cache during export. Exercise
        # the independent cache-miss path with fresh processes on both sides.
        with viewers(root, candidate, ffmpeg, cold=True) as peers, checks.case("zip/cold-poster"):
            export(peers, book, BOOK, KINDS, files[BOOK], poster=True)
    print(f"passed={checks.total - checks.failed}/{checks.total} failed={checks.failed}", flush=True)
    return bool(checks.failed)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--demo", required=True, type=Path, action="append", help="generated directory containing backups/"
    )
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument("--binary", type=Path)
    mode.add_argument("--self-check", action="store_true")
    args = parser.parse_args()
    if not (ffmpeg := shutil.which("ffmpeg")):
        parser.error("ffmpeg required for cold video and poster checks")
    candidate = PYTHON if args.self_check else [str(args.binary.resolve(strict=True))]
    failed = False
    for i, demo in enumerate(args.demo, 1):
        print(f"demo {i} Python vs {'Python' if args.self_check else 'external binary'}", flush=True)
        try:
            failed |= run(demo, candidate, Path(ffmpeg).absolute())
        except Exception as error:
            print(f"FAIL setup {type(error).__name__} {error}", file=sys.stderr)
            failed = True
    return int(failed)


if __name__ == "__main__":
    sys.exit(main())
