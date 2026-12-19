# SPDX-License-Identifier: GPL-3.0-or-later
"""Drive both implementations through the same HTTP and WebSocket clients."""

import base64
import hashlib
import hmac
import inspect
import json
import re
from dataclasses import replace
from urllib.parse import urljoin, urlsplit

import httpx
from websockets.exceptions import ConnectionClosed, InvalidStatus
from websockets.sync.client import connect

from .scenarios import CALLBACK, EPOCH, TOKENS, VIEWERS, Case


def compare(left, right, path="$"):
    """Point to the first difference without dumping responses or session values."""
    if type(left) is not type(right):
        raise AssertionError(f"{path}: {type(left).__name__} != {type(right).__name__}")
    if isinstance(left, dict):
        if left.keys() != right.keys():
            raise AssertionError(f"{path}: different fields {sorted(left.keys() ^ right.keys())}")
        for key in left:
            compare(left[key], right[key], f"{path}.{key}")
    elif isinstance(left, list):
        if len(left) != len(right):
            raise AssertionError(f"{path}: length {len(left)} != {len(right)}")
        for index, (a, b) in enumerate(zip(left, right, strict=True)):
            compare(a, b, f"{path}[{index}]")
    elif left != right:
        raise AssertionError(
            f"{path}: different {type(left).__name__} values: expected {shown(path, left)}, actual {shown(path, right)}"
        )


REQUEST_BASE = "http://viewer.invalid"

# Never print what could be a credential, even a test one.
PRIVATE = re.compile(r"cookie|token|auth|secret|password|session|signature", re.IGNORECASE)


def shown(path, value):
    if PRIVATE.search(path):
        return "<hidden>"
    text = repr(value)
    return text if len(text) <= 120 else text[:117] + "..."


def expect(actual, expected):
    if actual != expected:
        raise AssertionError(f"expected {expected}, received {actual}")


def signed_headers(key, body):
    signed = f"sample.{EPOCH}.".encode() + body
    digest = hmac.digest(key, signed, "sha256")
    return {
        "webhook-id": "sample",
        "webhook-timestamp": str(EPOCH),
        "webhook-signature": "v1," + base64.b64encode(digest).decode(),
    }


class Peer:
    def __init__(self, url, key, provider=None):
        self.provider = provider
        self.client = httpx.Client(
            base_url=url,
            trust_env=False,
            follow_redirects=False,
            timeout=60,
            headers={"Host": "viewer.invalid", "Accept-Encoding": "identity"},
        )
        self.key = key
        self.sessions = {}
        self.bindings = {}
        self.token = None
        self.socket = None

    def close(self):
        if self.socket:
            self.socket.close()
        self.client.close()

    def headers(self, response, case=None, request_url=None):
        login = bool(case and case.operation == ("GET", "/api/oidc/login") and case.status == 302)
        if login:
            cookie = response.cookies["oidc_state"]
            self.bindings["state"], self.bindings["code"], normalized = self.provider.login(
                response.headers["location"], cookie
            )
        if case and case.operation == ("GET", "/api/oidc/callback") and case.status == 302:
            if response.headers["location"] != "/" or self.bindings["code"] in self.provider.pending:
                raise AssertionError("OIDC exchange did not complete")
        result = {}
        for name, value in response.headers.multi_items():
            if name in {"date", "server", "connection", "transfer-encoding"}:
                continue
            if login and name == "location":
                # Provider.login already compared the full redirect including PKCE.
                value = "<validated authorization URL>"
            elif name == "location" and response.is_redirect:
                if request_url is None:
                    try:
                        request = response.request
                    except RuntimeError:
                        request = None
                    if request is not None:
                        request_url = request.url
                if request_url is None and case is not None:
                    request_url = case.url
                if request_url is None:
                    raise AssertionError("redirect response is missing its request URL")
                request_path = urlsplit(str(request_url)).path or "/"
                value = urljoin(urljoin(REQUEST_BASE, request_path), value)
            if login and name == "set-cookie" and value.startswith("oidc_state="):
                value = value.replace(cookie, normalized, 1)
            if name == "set-cookie" and value.startswith("viewer_auth="):
                pair, sep, flags = value.partition(";")
                token = pair.removeprefix("viewer_auth=")
                if token not in ("", '""'):
                    if not re.fullmatch("[A-Za-z0-9_-]{43}", token):
                        raise AssertionError("invalid generated session value")
                    binding = self.sessions.setdefault(token, len(self.sessions))
                    value = f"viewer_auth=<session-{binding}>{sep}{flags}"
            result.setdefault(name, []).append(value)
        return result

    def step(self, case: Case):
        if case.method == "WS":
            return self.upgrade(case)
        headers = case.headers.copy()
        body = case.body
        if case.target == "/auth/token" and body is None:
            if self.token is None:
                raise AssertionError("no share value to exchange")
            body = {"token": self.token}
        raw = None
        if body is not None:
            raw = json.dumps(body, separators=(",", ":")).encode()
            headers["Content-Type"] = "application/json"
        if case.target == CALLBACK and case.status in (204, 401):
            headers.update(signed_headers(self.key if case.status == 204 else b"invalid", raw))
        if case.target == "/internal/push" and case.status == 200:
            headers["Authorization"] = "Bearer " + self.key.hex()
        url = replace(case, params=self.bindings | case.params).url
        response = self.client.request(case.method, url, content=raw, headers=headers)
        expect(response.status_code, case.status)
        if response.content and response.headers.get("content-type", "").split(";")[0] == "application/json":
            payload = response.json()
            if case.operation == ("GET", "/api/changes") and case.status == 200:
                self.bind_cursors(payload)
            if case.method == "POST" and case.target in (VIEWERS, TOKENS) and case.status == 200:
                key = "viewer_id" if case.target == VIEWERS else "token_id"
                self.bindings[key] = str(payload["id"])
            if case.operation == ("POST", TOKENS) and case.status == 200:
                self.token = payload["token"]
                if not re.fullmatch("[a-f0-9]{64}", self.token):
                    raise AssertionError("invalid generated share value")
                payload["token"] = "<share>"
        else:
            payload = hashlib.sha256(response.content).digest()
        result = {"status": response.status_code, "body": payload, "headers": self.headers(response, case, url)}
        if self.socket and case.target == "/internal/push":
            result["event"] = self.receive(body["type"])
        if self.socket and case.target == "/api/logout":
            try:
                self.socket.recv(timeout=30)
            except ConnectionClosed as closed:
                if closed.rcvd is None:
                    raise AssertionError("missing close frame")
                expect(closed.rcvd.code, 4001)
                result["close"] = [closed.rcvd.code, closed.rcvd.reason]
            else:
                raise AssertionError("expected session revocation")
        return result

    def bind_cursors(self, payload):
        # Opaque values have a fresh nonce per row. Validate the link to
        # the last event, then follow each server's own value on page two.
        rows = payload["changes"]
        next_value = payload["next_cursor"]
        if next_value is not None:
            if not rows or next_value != rows[-1]["cursor"]:
                raise AssertionError("next_cursor does not point to the last row")
            self.bindings["cursor"] = next_value
            payload["next_cursor"] = "<last>"
        for index, row in enumerate(rows):
            if not re.fullmatch("[A-Za-z0-9_-]+", row["cursor"]):
                raise AssertionError("invalid change cursor")
            row["cursor"] = f"<cursor-{index}>"

    def receive(self, kind):
        text = self.socket.recv(timeout=30)
        if not isinstance(text, str):
            raise AssertionError("expected text frame")
        frame = json.loads(text)
        expect(frame["type"], kind)
        return frame

    def upgrade(self, case):
        headers = case.headers.copy()
        if cookie := self.client.cookies.get("viewer_auth"):
            headers["Cookie"] = f"viewer_auth={cookie}"
        url = str(self.client.base_url.copy_with(scheme="ws", path=case.url))
        # Older synchronous clients have neither proxy discovery nor keepalive.
        params = inspect.signature(connect).parameters
        options = {key: None for key in ("proxy", "ping_interval") if key in params}
        try:
            self.socket = connect(url, additional_headers=headers, open_timeout=30, close_timeout=2, **options)
        except InvalidStatus as error:
            expect(error.response.status_code, case.status)
            return {"status": error.response.status_code, "body": bytes(error.response.body)}
        expect(101, case.status)
        frames = []
        for action, ref, kind in [
            ("ping", None, "pong"),
            ("subscribe", "missing", "subscribe_denied"),
            ("subscribe", "sample-room", "subscribed"),
            ("unsubscribe", "sample-room", "unsubscribed"),
            ("subscribe", "sample-room", "subscribed"),
        ]:
            message = {"action": action}
            if ref:
                message["chat_ref"] = ref
            self.socket.send(json.dumps(message))
            frames.append(self.receive(kind))
        return {"status": 101, "frames": frames}
