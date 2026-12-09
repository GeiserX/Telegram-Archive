"""Run the project's in-process HTTP tests against the real Rust viewer.

This is a pytest plugin (loaded with ``-p rust_shim``) that replaces
:class:`httpx.ASGITransport` with a transport which, when the app under test is
the project's own ``telegram_archive.web.main.app``, forwards the request over
TCP to a ``telegram-archive viewer`` process started on the same database the
Python adapter is bound to.  Every other app keeps the real ASGI transport, so
plugins and fake ASGI apps in the suite are untouched.

Gating
------
The plugin is a complete no-op unless ``TA_RUST_HTTP=1`` is set: without it
``httpx`` is not modified at all.

Limits the shim cannot carry
----------------------------
A test that rewrites the in-process principal through
``web_main.app.dependency_overrides`` is testing an identity the viewer has no
way to receive through a socket (arbitrary account/ref grants, ``no_download``
tokens).  Rather than silently answer as the wrong principal, the shim raises
``pytest.skip`` with reason ``shim: dependency_overrides``.  For the two
files spiked here, ``TA_RUST_TRANSLATE_OVERRIDES=1`` additionally translates
the representable case (an unrestricted ``master`` override) to the viewer's
trusted-proxy master; see ``_translate_overrides``.

Neither mode ever edits the upstream tests.
"""

from __future__ import annotations

import atexit
import os
import re
import socket
import subprocess
import time
from dataclasses import dataclass, field
from pathlib import Path

import httpx as _httpx
import pytest

# Capture the genuine transport before this module replaces it.
_OriginalASGITransport = _httpx.ASGITransport
_OriginalAsyncHTTPTransport = _httpx.AsyncHTTPTransport
_ORIGINAL_ASYNC_HTTP_HANDLE = _httpx.AsyncHTTPTransport.handle_async_request

PROJECT_ROOT = Path(__file__).resolve().parent.parent
VIEWER_BIN = Path(
    os.environ.get("TA_RUST_VIEWER_BIN")
    or PROJECT_ROOT / "rust" / "target" / "release" / "telegram-archive"
)
LOG_DIR = PROJECT_ROOT / "tmp" / "agent-e"

ENABLED = os.environ.get("TA_RUST_HTTP") == "1"
TRANSLATE_OVERRIDES = os.environ.get("TA_RUST_TRANSLATE_OVERRIDES") == "1"

# Auth modes the viewer can be started in, keyed by what identity the test
# expects.  ``anon`` = the reader the app gives when auth is off;
# ``auth`` = the env master (login required, cookie not exercised by the
# shim); ``proxy-master`` = an unrestricted master delivered through the
# viewer's trusted-proxy header, used only by the optional override
# translation.
ANON = "anon"
AUTH = "auth"
PROXY_MASTER = "proxy-master"

PROXY_HEADER_NAME = "X-Viewer-User"
PROXY_PRINCIPAL = "test"


@dataclass
class _Server:
    mode: str
    port: int
    proc: subprocess.Popen
    log_path: Path
    extra_headers: dict[str, str] = field(default_factory=dict)
    test_id: str = ""


_SERVERS: dict[tuple[str, str, str], _Server] = {}

# The test currently running.  Upstream fixtures are function-scoped: they clear
# ``web_main._sessions``/``_login_attempts`` and restore caches around every
# test.  A single long-lived viewer would carry sessions and the 15/5min login
# rate limit across tests, so the shim gives every test its own process on the
# same database — the socket equivalent of that per-test reset.
_CURRENT_TEST = "<no-test>"


def pytest_runtest_setup(item):  # pragma: no cover - pytest hook
    global _CURRENT_TEST
    _CURRENT_TEST = item.nodeid
    _shutdown_other_tests(_CURRENT_TEST)
    _skip_in_process_assertions(item)


# Test bodies that read or assert on state living only in the Python process.
# The Rust viewer cannot expose these through a socket, so the test is skipped
# with a reason naming the dependency rather than silently passing on Python.
_IN_PROCESS_MARKERS = {
    "web_main._sessions": "asserts the in-process _sessions cache",
    "close_for": "asserts the in-process ws_manager.close_for() spy",
    "_revalidate_all_cached_sessions": "drives the in-process session revalidation",
    "_SESSION_REVALIDATE_SECONDS": "manipulates the in-process session cache clock",
}


def _skip_in_process_assertions(item) -> None:
    import inspect

    function = getattr(item, "function", None)
    if function is None:
        return
    try:
        source = inspect.getsource(function)
    except (OSError, TypeError):  # pragma: no cover - dynamically created tests
        return
    for marker, reason in _IN_PROCESS_MARKERS.items():
        if marker in source:
            pytest.skip(f"shim: {reason} (`{marker}`), unreachable over a socket")



def _free_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as sock:
        sock.bind(("127.0.0.1", 0))
        return sock.getsockname()[1]


def _db_url(adapter) -> str:
    """The adapter's SQLAlchemy URL rendered as a viewer ``DATABASE_URL``."""
    url = adapter.db_manager.engine.url
    backend = url.get_backend_name()
    if backend == "sqlite":
        return url.set(drivername="sqlite").render_as_string(hide_password=False)
    if backend in ("postgresql", "postgres"):
        return url.set(drivername="postgres").render_as_string(hide_password=False)
    raise RuntimeError(f"shim: unsupported database backend {backend!r}")


def _override_principal(web_main):
    """The UserContext a ``require_auth`` override returns, or ``None``."""
    override = web_main.app.dependency_overrides.get(web_main.require_auth)
    if override is None:
        return None
    result = override()
    if hasattr(result, "__await__"):  # async override; the tests' lambdas are not
        return None
    return result


def _translate_overrides(web_main) -> str | None:
    """Auth mode that carries the dependency override exactly, else ``None``.

    Only an unrestricted master is representable: the trusted-proxy header
    yields ``UserContext::master`` (role master, no account/ref grant, no
    ``no_download``).  Anything narrower — allowed_accounts, allowed_chat_refs,
    no_download — is a grant the socket path cannot express, so it must skip.
    """
    user = _override_principal(web_main)
    if user is None:
        return None
    if (
        getattr(user, "role", None) == "master"
        and getattr(user, "allowed_accounts", None) is None
        and getattr(user, "allowed_chat_refs", None) is None
        and not getattr(user, "no_download", False)
    ):
        return PROXY_MASTER
    return None


def _resolve_mode(web_main) -> str:
    """Pick the viewer auth mode for this request, or skip the test."""
    if web_main.app.dependency_overrides:
        if TRANSLATE_OVERRIDES:
            mode = _translate_overrides(web_main)
            if mode is not None:
                return mode
        pytest.skip("shim: dependency_overrides")
    if not web_main.AUTH_ENABLED and web_main.ALLOW_ANONYMOUS_VIEWER:
        return ANON
    return AUTH


def _shutdown_other_tests(current: str) -> None:
    stale = [key for key, server in _SERVERS.items() if server.test_id != current]
    for key in stale:
        server = _SERVERS.pop(key)
        if server.proc.poll() is None:
            server.proc.terminate()
            try:
                server.proc.wait(timeout=5)
            except subprocess.TimeoutExpired:  # pragma: no cover - stuck child
                server.proc.kill()
                server.proc.wait(timeout=5)


def _safe(test_id: str) -> str:
    return re.sub(r"[^A-Za-z0-9_.-]+", "_", test_id)[-80:]


def _test_backup_path(test_id: str, media_root: Path | None) -> Path:
    """A BACKUP_PATH whose ``media`` entry is the test's media root.

    Rust derives ``cfg.media_path`` as ``BACKUP_PATH/media`` and the Python
    tests only expose their media directory as ``web_main._media_root``.  A
    per-test directory with a symlink bridges the two.
    """
    root = PROJECT_ROOT / "tmp" / "agent-k" / "shim-servers" / _safe(test_id)
    root.mkdir(parents=True, exist_ok=True)
    media_link = root / "media"
    if media_root is not None and media_root.exists():
        if media_link.is_symlink() or media_link.exists():
            media_link.unlink()
        media_link.symlink_to(media_root, target_is_directory=True)
    return root


def _start_server(db_url: str, mode: str, test_id: str) -> _Server:
    key = (db_url, mode, test_id)
    server = _SERVERS.get(key)
    if server is not None and server.proc.poll() is None:
        return server

    from telegram_archive.web import main as web_main

    LOG_DIR.mkdir(parents=True, exist_ok=True)
    port = _free_port()
    log_path = LOG_DIR / f"viewer-{port}.log"
    media_root = getattr(web_main, "_media_root", None)
    env = os.environ.copy()
    env["DATABASE_URL"] = db_url
    env["BACKUP_PATH"] = str(_test_backup_path(test_id, media_root))
    display = getattr(getattr(web_main, "config", None), "display_chat_ids", None)
    if display:
        env["DISPLAY_CHAT_IDS"] = ",".join(str(chat) for chat in sorted(display))
    else:
        env.pop("DISPLAY_CHAT_IDS", None)
    extra_headers: dict[str, str] = {}

    if mode == ANON:
        env["ALLOW_ANONYMOUS_VIEWER"] = "true"
        env.pop("VIEWER_USERNAME", None)
        env.pop("VIEWER_PASSWORD", None)
        env.pop("AUTH_PROXY_HEADER", None)
    elif mode == AUTH:
        env["VIEWER_USERNAME"] = str(getattr(web_main, "VIEWER_USERNAME", "") or "test")
        env["VIEWER_PASSWORD"] = str(getattr(web_main, "VIEWER_PASSWORD", "") or "testpass")
        env.pop("ALLOW_ANONYMOUS_VIEWER", None)
        env.pop("AUTH_PROXY_HEADER", None)
    elif mode == PROXY_MASTER:
        env["ALLOW_ANONYMOUS_VIEWER"] = "true"
        env["AUTH_PROXY_HEADER"] = PROXY_HEADER_NAME
        env["AUTH_PROXY_ADMIN_USERS"] = PROXY_PRINCIPAL
        extra_headers = {PROXY_HEADER_NAME: PROXY_PRINCIPAL}
    else:  # pragma: no cover - programming error
        raise RuntimeError(f"shim: unknown auth mode {mode!r}")

    # Trusted-proxy config lives on web_main; mirror it into the viewer's env so
    # tests that enable proxy auth per test are expressible over the socket.
    if getattr(web_main, "_PROXY_AUTH_ENABLED", False) and getattr(
        web_main, "AUTH_PROXY_HEADER", ""
    ):
        env["AUTH_PROXY_HEADER"] = str(web_main.AUTH_PROXY_HEADER)
        env["AUTH_PROXY_ADMIN_USERS"] = ",".join(
            sorted(getattr(web_main, "AUTH_PROXY_ADMIN_USERS", set()) or ())
        )
        env["AUTH_PROXY_DEFAULT_ACCESS"] = str(
            getattr(web_main, "AUTH_PROXY_DEFAULT_ACCESS", "none") or "none"
        )
    else:
        env.pop("AUTH_PROXY_HEADER", None)

    log_file = log_path.open("wb")
    proc = subprocess.Popen(
        [str(VIEWER_BIN), "viewer", "--port", str(port), "--host", "127.0.0.1"],
        cwd=str(PROJECT_ROOT),
        env=env,
        stdout=log_file,
        stderr=subprocess.STDOUT,
        stdin=subprocess.DEVNULL,
    )
    server = _Server(
        mode=mode,
        port=port,
        proc=proc,
        log_path=log_path,
        extra_headers=extra_headers,
        test_id=test_id,
    )
    _SERVERS[key] = server
    _wait_for_health(server)
    return server


def _wait_for_health(server: _Server, timeout: float = 10.0) -> None:
    """Poll the viewer without going through httpx.

    Some upstream fixtures patch ``httpx.HTTPTransport.handle_request`` to
    assert the *Python app* makes no outbound request.  The shim's own health
    probe and proxy hop are not part of that app, so they must not be caught by
    the guard; use ``http.client`` and a saved transport method instead.
    """
    import http.client

    deadline = time.monotonic() + timeout
    last_error: object = None
    while time.monotonic() < deadline:
        if server.proc.poll() is not None:
            raise RuntimeError(
                f"shim: viewer exited with {server.proc.returncode}; see {server.log_path}"
            )
        try:
            connection = http.client.HTTPConnection("127.0.0.1", server.port, timeout=0.5)
            try:
                connection.request("GET", "/api/health")
                response = connection.getresponse()
                response.read()
                status = response.status
            finally:
                connection.close()
            if status == 200:
                return
            last_error = f"health returned {status}"
        except Exception as exc:  # noqa: BLE001 - startup race
            last_error = exc
        time.sleep(0.1)
    raise RuntimeError(f"shim: viewer on port {server.port} never became healthy ({last_error}); see {server.log_path}")


def _shutdown_all() -> None:
    for server in _SERVERS.values():
        if server.proc.poll() is None:
            server.proc.terminate()
    for server in _SERVERS.values():
        try:
            server.proc.wait(timeout=5)
        except subprocess.TimeoutExpired:  # pragma: no cover - stuck child
            server.proc.kill()
            server.proc.wait(timeout=5)


atexit.register(_shutdown_all)


class _RustASGITransport(_OriginalASGITransport):
    """Drop-in ``httpx.ASGITransport`` that shells out to the Rust viewer for the app."""

    async def handle_async_request(self, request):
        from telegram_archive.web import main as web_main

        app = getattr(self, "app", None)
        if app is not web_main.app:
            if getattr(app, "app", None) is web_main.app:
                pytest.skip(
                    "shim: app wrapped in-process to observe paths/logs; "
                    "the wrapper never sees the Rust viewer's requests"
                )
            return await super().handle_async_request(request)
        return await _proxy_request(request)


async def _injected_session_token(web_main, adapter, request) -> str | None:
    """A cookie the test minted only in ``web_main._sessions``, or ``None``.

    Several fixtures build a ``SessionData`` directly in the in-process cache
    instead of calling ``_create_session``.  The viewer authenticates from the
    ``viewer_sessions`` table, so such a cookie is an identity the socket path
    has no way to receive.  Detect it and skip explicitly rather than letting
    the viewer answer 401.
    """
    raw = request.headers.get("cookie")
    if not raw:
        return None
    try:
        from http.cookies import SimpleCookie

        jar = SimpleCookie()
        jar.load(raw)
        morsel = jar.get(web_main.AUTH_COOKIE_NAME)
    except Exception:  # noqa: BLE001 - malformed cookie is just "no session"
        return None
    if morsel is None or morsel.value not in web_main._sessions:
        return None
    try:
        row = await adapter.get_session(morsel.value)
    except Exception:  # noqa: BLE001 - adapter shape varies; treat as unknown
        return None
    if row is None:
        return morsel.value
    return None


class _ShimHTTPTransport(_OriginalAsyncHTTPTransport):
    """The stock async transport, immune to a test's outbound-network guard.

    ``test_transcription_bubble.viewer`` patches
    ``httpx.AsyncHTTPTransport.handle_async_request`` on the class; a subclass
    calling the saved original keeps the shim's hop to its own viewer working
    while the guard still covers every request the Python app itself makes.
    """

    async def handle_async_request(self, request):
        return await _ORIGINAL_ASYNC_HTTP_HANDLE(self, request)


async def _proxy_request(request):
    from telegram_archive.web import main as web_main

    adapter = getattr(web_main, "db", None)
    if adapter is None:
        pytest.skip(
            "shim: web_main.db set to None in-process to simulate a database outage; "
            "the viewer keeps its own live connection"
        )

    if await _injected_session_token(web_main, adapter, request):
        pytest.skip(
            "shim: session cookie injected into web_main._sessions only "
            "(no viewer_sessions row), an identity unreachable over a socket"
        )

    db_url = _db_url(adapter)
    mode = _resolve_mode(web_main)
    server = _start_server(db_url, mode, _CURRENT_TEST)

    raw_path = request.url.raw_path
    if isinstance(raw_path, bytes):
        raw_path = raw_path.decode("latin-1")
    target = f"http://127.0.0.1:{server.port}{raw_path}"
    headers = [(k, v) for (k, v) in request.headers.raw if k.lower() != b"host"]
    for name, value in server.extra_headers.items():
        headers.append((name.encode(), value.encode()))
    body = await request.aread()

    async with _httpx.AsyncClient(
        timeout=30.0, follow_redirects=False, transport=_ShimHTTPTransport()
    ) as client:
        upstream = await client.request(request.method, target, headers=headers, content=body)

    return _httpx.Response(
        status_code=upstream.status_code,
        headers=upstream.headers.multi_items(),
        content=upstream.content,
        request=request,
    )


def _patch_testclient() -> None:
    """A ``TestClient(web_main.app)`` runs in-process, so it can never reach the viewer."""
    try:
        from starlette.testclient import TestClient
    except Exception:  # pragma: no cover - starlette always present with the tests
        return

    original_init = TestClient.__init__

    def guarded_init(self, app, *args, **kwargs):
        from telegram_archive.web import main as web_main

        if app is web_main.app:
            pytest.skip(
                "shim: starlette TestClient drives web_main.app in-process "
                "(websocket lifecycle / in-process state, unreachable over a socket)"
            )
        return original_init(self, app, *args, **kwargs)

    if getattr(TestClient.__init__, "_ta_shim", False):
        return
    guarded_init._ta_shim = True
    TestClient.__init__ = guarded_init


def _patch_monkeypatch() -> None:
    """Patching the DB adapter's methods only changes the Python process, not the viewer."""
    try:
        from _pytest.monkeypatch import MonkeyPatch
    except Exception:  # pragma: no cover - always importable under pytest
        return

    original_setattr = MonkeyPatch.setattr

    def guarded_setattr(self, target, name, value, raising=True):
        try:
            from telegram_archive.web import main as web_main

            adapter = getattr(web_main, "db", None)
        except Exception:  # noqa: BLE001 - best effort detection only
            adapter = None
        if adapter is not None and (
            target is adapter
            or hasattr(target, "async_session_factory")
            or hasattr(target, "db_manager")
        ):
            pytest.skip(
                "shim: monkeypatched database-adapter internals "
                f"({type(target).__name__}.{name}) are in-process only"
            )
        return original_setattr(self, target, name, value, raising=raising)

    if getattr(MonkeyPatch.setattr, "_ta_shim", False):
        return
    guarded_setattr._ta_shim = True
    MonkeyPatch.setattr = guarded_setattr


def _patch_file_response() -> None:
    """A test that constructs ``FileResponse`` itself never touches the viewer."""
    try:
        import starlette.responses as responses
    except Exception:  # pragma: no cover
        return
    original = responses.FileResponse

    class _GuardedFileResponse(original):
        def __init__(self, *args, **kwargs):
            import inspect

            caller = inspect.currentframe()
            caller = caller.f_back if caller is not None else None
            filename = (caller.f_code.co_filename if caller is not None else "").replace("\\", "/")
            if "/tests/" in filename:
                pytest.skip(
                    "shim: constructs a Starlette FileResponse in-process to inspect its headers"
                )
            super().__init__(*args, **kwargs)

    if getattr(original, "_ta_shim", False):
        return
    _GuardedFileResponse._ta_shim = True
    responses.FileResponse = _GuardedFileResponse


def _patch_subprocess_probe() -> None:
    """A child interpreter importing the Python module tests Python helpers, not the viewer."""
    import subprocess as _subprocess

    original_run = _subprocess.run

    def guarded_run(args, *rest, **kwargs):
        if isinstance(args, (list, tuple)):
            text = " ".join(part for part in args if isinstance(part, str))
            if "-c" in args and "telegram_archive.web.main" in text:
                pytest.skip(
                    "shim: child-interpreter probe of Python module helpers "
                    "(_inline_media_type and friends), not an HTTP surface"
                )
        return original_run(args, *rest, **kwargs)

    if getattr(_subprocess.run, "_ta_shim", False):
        return
    guarded_run._ta_shim = True
    _subprocess.run = guarded_run


def _patch_adapter_direct_calls() -> None:
    """Adapter-level unit tests call Python SQL internals, never HTTP."""
    try:
        from telegram_archive.db.adapter import DatabaseAdapter
    except Exception:  # pragma: no cover
        return
    original = DatabaseAdapter.delete_all_sessions

    async def guarded(self, *args, **kwargs):
        pytest.skip(
            "shim: direct DatabaseAdapter.delete_all_sessions unit test "
            "(Python adapter internals, no HTTP surface)"
        )

    if getattr(original, "_ta_shim", False):
        return
    guarded._ta_shim = True
    DatabaseAdapter.delete_all_sessions = guarded


if ENABLED:
    _httpx.ASGITransport = _RustASGITransport
    _patch_testclient()
    _patch_monkeypatch()
    _patch_file_response()
    _patch_subprocess_probe()
    _patch_adapter_direct_calls()
