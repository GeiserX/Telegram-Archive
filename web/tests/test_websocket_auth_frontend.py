"""The live-update socket waits for a session (#948).

The server refuses ``/ws/updates`` with 403 before sign-in. The sign-in page
used to open the socket anyway and retry every 5 seconds for as long as it
stayed open. The template's own ``initWebSocket`` runs here under node with a
stubbed ``WebSocket`` and ``setTimeout``, so these pin behaviour, not markup.
"""

import json

from test_frontend_audit_fixes import INDEX_HTML, _extract_const_arrow_function, _matching_closing_brace, _run_node

HTML = INDEX_HTML.read_text(encoding="utf-8")

PRELUDE = """
"use strict";
const assert = require('node:assert/strict');
const console = { error: () => {}, log: () => {}, warn: () => {} };
const WATCHERS = [];
const ref = (initial) => {
    let value = initial;
    const box = {
        get value() { return value; },
        set value(next) {
            const before = value;
            value = next;
            for (const { source, callback } of WATCHERS) if (source === box && before !== next) callback(next, before);
        },
    };
    return box;
};
const watch = (source, callback) => { WATCHERS.push({ source, callback }); };
const isAuthenticated = ref(false);
const selectedChat = ref(null);
const handleWebSocketMessage = () => {};
const window = { location: { protocol: 'https:', host: 'archive.example' } };
const SOCKETS = [];
class WebSocket {
    constructor(url) { this.url = url; this.closed = false; SOCKETS.push(this); }
    send() {}
    close() { this.closed = true; }
}
let TIMERS = [];
const setTimeout = (fn, ms) => { TIMERS.push({ fn, ms }); return TIMERS.length; };
const clearTimeout = (id) => { if (TIMERS[id - 1]) TIMERS[id - 1].cancelled = true; };
const pending = () => TIMERS.filter((timer) => !timer.cancelled);
const fireTimers = () => { const due = pending(); TIMERS = []; for (const timer of due) timer.fn(); };
let SESSION_LIVE = true;
const FETCHES = [];
const fetch = async (url) => {
    FETCHES.push(url);
    return { ok: true, json: async () => ({ authenticated: SESSION_LIVE, auth_required: true }) };
};
let ws = null;
let wsReconnectTimer = null;
const flush = () => new Promise((resolve) => setImmediate(resolve));
"""


def _declarations() -> str:
    parts = []
    for name in ("stopWebSocket", "sessionStillLive", "followSessionForLiveUpdates"):
        if f"const {name} = " in HTML:
            parts.append(_extract_const_arrow_function(HTML, name, asynchronous=name == "sessionStillLive"))
    parts.append(_extract_const_arrow_function(HTML, "initWebSocket", asynchronous=False))
    if "watch(isAuthenticated, followSessionForLiveUpdates)" in HTML:
        parts.append("watch(isAuthenticated, followSessionForLiveUpdates)")
    return "\n".join(parts)


def _run(epilogue: str) -> None:
    _run_node(
        PRELUDE
        + _declarations()
        + "\n;(async () => {\n"
        + epilogue
        + "\n})().catch((e) => { process.stderr.write(String(e && e.stack || e)); process.exit(1); });\n"
    )


def test_sign_in_page_opens_no_socket_and_sign_in_opens_exactly_one() -> None:
    _run(
        """
        // The mount path on the signed-out sign-in page.
        initWebSocket();
        fireTimers();
        assert.equal(SOCKETS.length, 0, 'the sign-in page opened /ws/updates before sign-in');
        assert.equal(pending().length, 0, 'a reconnect timer is pending on the sign-in page');
        // Signing in opens the socket once, without a reload.
        isAuthenticated.value = true;
        assert.equal(SOCKETS.length, 1, 'sign-in did not open exactly one socket');
        assert.equal(SOCKETS[0].url, 'wss://archive.example/ws/updates');
        // The session ending closes it, and nothing retries.
        isAuthenticated.value = false;
        assert.equal(SOCKETS[0].closed, true, 'the socket stayed open after the session ended');
        fireTimers();
        assert.equal(SOCKETS.length, 1);
        """
    )


def test_refused_handshake_of_an_ended_session_stops_retrying() -> None:
    _run(
        """
        isAuthenticated.value = true;
        initWebSocket();
        const opened = SOCKETS.length;
        // The server ended the session: the handshake is refused (403) before it opens.
        SESSION_LIVE = false;
        SOCKETS[SOCKETS.length - 1].onclose();
        await flush();
        assert.deepEqual(FETCHES, ['/api/auth/check'], 'a refused handshake did not ask whether the session is live');
        assert.equal(isAuthenticated.value, false, 'an ended session still counts as signed in');
        fireTimers();
        assert.equal(SOCKETS.length, opened, 'a refused handshake retried on the 5 s loop');
        assert.equal(pending().length, 0);
        """
    )


def test_a_dropped_live_socket_still_reconnects() -> None:
    _run(
        """
        isAuthenticated.value = true;
        initWebSocket();
        const socket = SOCKETS[SOCKETS.length - 1];
        socket.onopen();
        socket.onclose();
        await flush();
        assert.deepEqual(FETCHES, [], 'a socket that had opened asked the session check');
        assert.equal(pending().length, 1, 'a dropped live socket did not schedule its reconnect');
        assert.equal(pending()[0].ms, 5000);
        fireTimers();
        assert.equal(SOCKETS.length >= 2, true, 'the reconnect did not open a new socket');
        assert.equal(SOCKETS[SOCKETS.length - 1].url, 'wss://archive.example/ws/updates');
        """
    )


def test_mount_leaves_the_socket_to_the_session_watcher() -> None:
    # onMounted sets isAuthenticated from /api/auth/check. A direct call after
    # that would open a second socket next to the watcher's.
    start = HTML.index("onMounted(async () => {")
    body = HTML[start : _matching_closing_brace(HTML, HTML.index("{", start)) + 1]
    assert "initWebSocket()" not in body, json.dumps(body[-400:])
