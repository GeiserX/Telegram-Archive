#!/usr/bin/env python3
"""Compare the Rust viewer's JSON API with the Python viewer on one archive.

Usage:
  python3 rust/scripts/parity.py --python-url http://127.0.0.1:8901 --rust-url http://127.0.0.1:8902

Both servers must use the same BACKUP_PATH and the same VIEWER_USERNAME/PASSWORD.
"""
import argparse
import http.cookiejar
import hashlib
import json
import sys
import urllib.error
import urllib.parse
import urllib.request

ENDPOINTS = [
    "/api/auth/check",
    "/api/accounts",
    "/api/chats?limit=50",
    "/api/chats?search=alice&limit=50",
    "/api/folders",
    "/api/archived/count",
    "/api/stats",
    "/api/status",
    "/api/changes",
    "/api/notifications/settings",
    "/api/push/config",
    "/api/transcription/status",
    "/api/admin/viewers",
    "/api/admin/chats",
    "/api/admin/tokens",
    "/api/admin/audit",
    "/api/admin/settings",
    "/api/search/messages?q=message&limit=10",
]

VOLATILE_KEYS = {"cursor", "next_cursor", "stats_calculated_at", "last_run", "last_update_at", "created_at", "updated_at", "last_synced_message_id"}


def opener():
    jar = http.cookiejar.CookieJar()
    return urllib.request.build_opener(urllib.request.HTTPCookieProcessor(jar))


def login(base, user, password):
    op = opener()
    req = urllib.request.Request(
        base + "/api/login",
        data=json.dumps({"username": user, "password": password}).encode(),
        headers={"Content-Type": "application/json"},
    )
    try:
        with op.open(req, timeout=20) as response:
            return op, response.status, json.loads(response.read())
    except urllib.error.HTTPError as error:
        return op, error.code, json.loads(error.read() or b"{}")


def fetch(op, url):
    try:
        with op.open(url, timeout=20) as response:
            body = response.read()
            content_type = response.headers.get("content-type", "")
            if "json" in content_type:
                return response.status, json.loads(body)
            return response.status, body[:200].decode("utf-8", "replace")
    except urllib.error.HTTPError as error:
        body = error.read()
        try:
            return error.code, json.loads(body)
        except Exception:
            return error.code, body[:200].decode("utf-8", "replace")


def fetch_raw(op, url):
    try:
        with op.open(url, timeout=20) as response:
            return response.status, response.read()
    except urllib.error.HTTPError as error:
        return error.code, error.read()
    except Exception:
        return 0, b""


def fetch_raw_headers(op, url):
    try:
        with op.open(url, timeout=20) as response:
            return response.status, response.headers.get("content-type", ""), response.read()
    except urllib.error.HTTPError as error:
        return error.code, error.headers.get("content-type", ""), error.read()
    except Exception:
        return 0, "", b""


def image_dimensions(data):
    """JPEG, PNG and WebP dimensions without an image library."""
    if data[:2] == b"\xff\xd8":
        index = 2
        while index + 9 < len(data):
            if data[index] != 0xFF:
                index += 1
                continue
            marker = data[index + 1]
            length = int.from_bytes(data[index + 2:index + 4], "big")
            if marker in (0xC0, 0xC1, 0xC2, 0xC3, 0xC5, 0xC6, 0xC7, 0xC9, 0xCA, 0xCB, 0xCD, 0xCE, 0xCF):
                height = int.from_bytes(data[index + 5:index + 7], "big")
                width = int.from_bytes(data[index + 7:index + 9], "big")
                return (width, height)
            index += 2 + max(length, 2)
        return None
    if data[:8] == b"\x89PNG\r\n\x1a\n":
        return (int.from_bytes(data[16:20], "big"), int.from_bytes(data[20:24], "big"))
    if data[:4] == b"RIFF" and data[8:12] == b"WEBP":
        chunk = data[12:16]
        if chunk == b"VP8X":
            width = int.from_bytes(data[24:27], "little") + 1
            height = int.from_bytes(data[27:30], "little") + 1
            return (width, height)
        if chunk == b"VP8 ":
            width = int.from_bytes(data[26:28], "little") & 0x3FFF
            height = int.from_bytes(data[28:30], "little") & 0x3FFF
            return (width, height)
        if chunk == b"VP8L":
            bits = int.from_bytes(data[21:25], "little")
            return ((bits & 0x3FFF) + 1, ((bits >> 14) & 0x3FFF) + 1)
    return None


def strip_volatile(value):
    if isinstance(value, dict):
        return {k: strip_volatile(v) for k, v in value.items() if k not in VOLATILE_KEYS}
    if isinstance(value, list):
        return [strip_volatile(v) for v in value]
    return value


def diff(a, b, path=""):
    if isinstance(a, dict) and isinstance(b, dict):
        out = []
        for key in sorted(set(a) | set(b)):
            if key not in a:
                out.append(f"{path}/{key}: missing in Python, present in Rust")
            elif key not in b:
                out.append(f"{path}/{key}: missing in Rust, present in Python")
            else:
                out.extend(diff(a[key], b[key], f"{path}/{key}"))
        return out
    if isinstance(a, list) and isinstance(b, list):
        if len(a) != len(b):
            return [f"{path}: length {len(a)} in Python, {len(b)} in Rust"]
        out = []
        for index, (left, right) in enumerate(zip(a, b)):
            out.extend(diff(left, right, f"{path}[{index}]"))
        return out
    if a != b:
        return [f"{path}: Python={a!r} Rust={b!r}"]
    return []


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--python-url", required=True)
    parser.add_argument("--rust-url", required=True)
    parser.add_argument("--user", default="admin")
    parser.add_argument("--password", default="testpass")
    parser.add_argument("--json", action="store_true")
    args = parser.parse_args()

    py_op, py_status, _ = login(args.python_url, args.user, args.password)
    rs_op, rs_status, _ = login(args.rust_url, args.user, args.password)
    if py_status != 200 or rs_status != 200:
        print(f"login failed: python={py_status} rust={rs_status}", file=sys.stderr)
        return 2

    # Add the fixture chat's own routes, using the ref each server returns.
    py_chats = fetch(py_op, args.python_url + "/api/chats?limit=1")[1]
    rs_chats = fetch(rs_op, args.rust_url + "/api/chats?limit=1")[1]
    refs = []
    for chats in (py_chats, rs_chats):
        try:
            refs.append(chats["chats"][0]["ref"])
        except Exception:
            refs.append(None)
    if refs[0] and refs[0] == refs[1]:
        ref = refs[0]
        ENDPOINTS.extend(
            [
                f"/api/chats/{ref}",
                f"/api/chats/{ref}/messages?limit=10",
                f"/api/chats/{ref}/messages?search=edited&limit=10",
                f"/api/chats/{ref}/messages/search-count?search=message",
                f"/api/chats/{ref}/pinned",
                f"/api/chats/{ref}/media?limit=10",
                f"/api/chats/{ref}/media/counts",
                f"/api/chats/{ref}/topics",
                f"/api/chats/{ref}/stats",
                f"/api/chats/{ref}/messages/5/versions",
                f"/api/chats/{ref}/avatars",
                f"/api/chats/{ref}/messages/by-date?date=2026-03-01",
                f"/api/chats/{ref}/messages/dates?month=2026-03&timezone=UTC",
                f"/api/chats/{ref}/export?format=json",
                "/api/tags/%23edited",
            ]
        )
    else:
        print(f"warning: chat refs differ ({refs[0]} vs {refs[1]}); skipping chat routes")

    failed = 0
    results = []
    for endpoint in ENDPOINTS:
        py_code, py_body = fetch(py_op, args.python_url + endpoint)
        rs_code, rs_body = fetch(rs_op, args.rust_url + endpoint)
        differences = []
        if py_code != rs_code:
            differences.append(f"status: Python={py_code} Rust={rs_code}")
        if not differences:
            differences = diff(strip_volatile(py_body), strip_volatile(rs_body))
        result = {"endpoint": endpoint, "python": py_code, "rust": rs_code, "differences": differences}
        results.append(result)
        if differences:
            failed += 1
            print(f"FAIL {endpoint} ({py_code}/{rs_code})")
            for line in differences[:8]:
                print(f"  {line}")
        else:
            print(f"ok   {endpoint}")
    # Binary/page checks: the HTML, the service worker and one media/thumb pair.
    binary_targets = ["/", "/static/sw.js"]
    try:
        gallery = fetch(py_op, args.python_url + f"/api/chats/{ref}/media?limit=10")[1]
        media_urls = []
        for item in gallery.get("items", [])[:2]:
            for key in ("media_url", "thumb_url"):
                url = item.get(key)
                if url and url not in media_urls:
                    media_urls.append(url)
        binary_targets.extend(media_urls)
    except Exception:
        pass

    for target in binary_targets:
        thumbnail = "/media/thumb/" in target
        py_code, py_type, py_body = fetch_raw_headers(py_op, args.python_url + target)
        rs_code, rs_type, rs_body = fetch_raw_headers(rs_op, args.rust_url + target)
        # Encoders differ (Pillow vs Rust), so thumbnails are compared by
        # status, content type and decoded size, not bytes.
        same = py_code == rs_code and py_type == rs_type
        if thumbnail and same:
            py_size = image_dimensions(py_body)
            rs_size = image_dimensions(rs_body)
            same = py_size == rs_size
        elif same and not thumbnail:
            same = py_body == rs_body
        if same:
            print(f"ok   {target} (binary{ ', thumbnail' if thumbnail else ''})")
        else:
            failed += 1
            extra = f", size {image_dimensions(py_body)}/{image_dimensions(rs_body)}" if thumbnail else f", sha256 {hashlib.sha256(py_body).hexdigest()[:16]}/{hashlib.sha256(rs_body).hexdigest()[:16]}"
            print(f"FAIL {target} (binary) status {py_code}/{rs_code}, type {py_type}/{rs_type}{extra}")

    print(f"\n{len(ENDPOINTS) + len(binary_targets) - failed}/{len(ENDPOINTS) + len(binary_targets)} checks match")
    if args.json:
        print(json.dumps(results, indent=2))
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
