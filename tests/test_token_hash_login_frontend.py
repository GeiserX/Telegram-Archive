"""A ``#token=`` typed into an open sign-in page signs in without a reload (#998).

The share-link auto-login used to run once, inside ``onMounted``. Nothing
listened for ``hashchange``, so changing the address of an open sign-in page
to ``/#token=...`` did nothing until a reload. The real ``onMounted`` runs here
under node, then the test changes the hash and fires the page's listeners.
"""

import pytest
from test_frontend_audit_fixes import INDEX_HTML, _extract_const_arrow_function, _run_node
from test_frontend_bootstrap import _setup_function

HTML = INDEX_HTML.read_text(encoding="utf-8")
TOKEN = "tok_example_123456789"

PRELUDE = """
"use strict";
const assert = require('node:assert/strict');
const console = { error: () => {}, log: () => {}, warn: () => {} };
const ref = (value) => ({ value });
let MOUNT = null;
const onMounted = (fn) => { MOUNT = fn; };
const navigator = {};
let notificationClickReady = false;
let pendingNotificationClick = null;
const openNotificationTarget = async () => {};
const authRequired = ref(false);
const oidcEnabled = ref(false);
const isAuthenticated = ref(false);
const userRole = ref('');
const currentUsername = ref('');
const noDownload = ref(false);
const loginError = ref('');
const authCheckFailed = ref(false);
const loadingAuth = ref(true);
const checkingSession = ref(true);
const LISTENERS = {};
const window = {
    location: new URL('https://archive.example/'),
    addEventListener(type, fn) { (LISTENERS[type] = LISTENERS[type] || []).push(fn); },
    history: { replaceState(_s, _t, url) { window.location = new URL(String(url)); } },
};
const history = window.history;
let VIEWS = 0;
const openInitialView = async () => { VIEWS += 1; };
const initNotifications = async () => {};
const initWebSocket = () => {};
const flushPendingNotificationClick = async () => {};
const finishInitialization = () => {};
const takeSessionEndedNotice = () => false;
const POSTS = [];
const fetch = async (url, options = {}) => {
    if (url === '/api/auth/check') return { ok: true, json: async () => ({ authenticated: false, auth_required: true }) };
    if (url === '/auth/token') {
        POSTS.push(JSON.parse(options.body).token);
        return { ok: true, status: 200, json: async () => ({ success: true, role: 'token', username: '' }) };
    }
    throw new Error('unexpected fetch ' + url);
};
const flush = () => new Promise((resolve) => setImmediate(resolve));
const fire = async (type) => { for (const fn of LISTENERS[type] || []) await fn({}); await flush(); };
"""


def _program(epilogue: str) -> str:
    parts = [PRELUDE]
    if "const startSession = " in HTML:
        parts.append(_extract_const_arrow_function(HTML, "startSession", asynchronous=False))
        parts.append("let waitingLinkToken = null; let exchangingLink = false")
    for name in ("signInWithLinkToken", "onLinkTokenHashChange"):
        if f"const {name} = " in HTML:
            parts.append(_extract_const_arrow_function(HTML, name, asynchronous=True))
    call = HTML.index("onMounted(async () =>", HTML.index("// Auth check on mount"))
    parts.append(_setup_function(HTML[call:], "onMounted(async () =>") + ");")
    parts.append(
        ";(async () => {\n"
        + epilogue
        + "\n})().catch((e) => { process.stderr.write(String(e && e.stack || e)); process.exit(1); });\n"
    )
    return ";\n".join(parts)


def test_a_token_hash_on_an_open_sign_in_page_signs_in() -> None:
    _run_node(
        _program(
            f"""
            await MOUNT();
            assert.equal(isAuthenticated.value, false);
            assert.deepEqual(POSTS, []);
            window.location.hash = '#token={TOKEN}';
            await fire('hashchange');
            assert.deepEqual(POSTS, ['{TOKEN}'], 'a #token= hash on an open page sent no POST /auth/token');
            assert.equal(isAuthenticated.value, true);
            assert.equal(VIEWS, 1, 'the signed-in view did not open');
            assert.equal(window.location.hash, '', 'the token stayed in the address');
            """
        )
    )


def test_other_hash_changes_send_nothing() -> None:
    _run_node(
        _program(
            """
            await MOUNT();
            window.location.hash = '#settings';
            await fire('hashchange');
            assert.deepEqual(POSTS, []);
            assert.equal(isAuthenticated.value, false);
            """
        )
    )


# Two links pasted quickly: the server's cookie is set by the exchange that
# answers last, and a socket belongs to the cookie of the moment it opens.
TWO_LINKS = """
let COOKIE = '';
let AUTH_REQUIRED_NOW = true;
const DELAYS = { linkA: 20, linkB: 5 };
const REFUSED = new Set();
let RUNNING = 0, MOST = 0;
const answerToken = async (token) => {
    RUNNING += 1; MOST = Math.max(MOST, RUNNING);
    await new Promise((resolve) => setTimeout(resolve, DELAYS[token]));
    RUNNING -= 1;
    if (REFUSED.has(token)) return { ok: false, status: 401, json: async () => ({}) };
    COOKIE = token;
    return { ok: true, status: 200, json: async () => ({ success: true, role: 'token', username: token }) };
};
const SOCKETS = [];
class WebSocket {
    constructor() { this.cookie = COOKIE; this.open = true; SOCKETS.push(this); }
    send() {}
    close() { this.open = false; }
}
const openSockets = () => SOCKETS.filter((socket) => socket.open).map((socket) => socket.cookie);
let ws = null, wsReconnectTimer = null;
const selectedChat = ref(null);
const handleWebSocketMessage = () => {};
const sessionStillLive = async () => true;
const paste = (token) => { window.location.hash = '#token=' + token; for (const fn of LISTENERS.hashchange || []) fn({}); };
const settle = () => new Promise((resolve) => setTimeout(resolve, 80));
"""


def _two_links(epilogue: str) -> str:
    program = _program(epilogue)
    program = program.replace("const initWebSocket = () => {};\n", "")
    # A ref with a watcher, and a token route that takes its time.
    program = program.replace(
        "const isAuthenticated = ref(false);",
        "let live = false;\n"
        "const isAuthenticated = { get value() { return live; }, set value(now) {"
        " const before = live; live = now; if (now !== before) queueMicrotask(() => followSessionForLiveUpdates(now)); } };",
    )
    program = program.replace(
        "        return { ok: true, status: 200, json: async () => ({ success: true, role: 'token', username: '' }) };",
        "        return answerToken(JSON.parse(options.body).token);",
    )
    assert "answerToken(JSON" in program and "queueMicrotask" in program
    socket = ";\n".join(
        _extract_const_arrow_function(HTML, name, asynchronous=False)
        for name in ("stopWebSocket", "initWebSocket", "followSessionForLiveUpdates")
    )
    head = PRELUDE.rstrip().splitlines()[-1]
    return program.replace(head, head + "\n" + TWO_LINKS + socket + ";", 1)


@pytest.mark.parametrize("slow", ["linkA", "linkB"])
def test_of_two_quick_links_the_newest_wins_with_one_socket_of_its_own(slow: str) -> None:
    _run_node(
        _two_links(
            f"""
            DELAYS.linkA = DELAYS.linkB = 5;
            DELAYS.{slow} = 25;
            await MOUNT();
            paste('linkA');
            await flush();
            paste('linkB');
            await settle();
            assert.deepEqual(openSockets(), [COOKIE], 'the live socket belongs to another session than the cookie');
            assert.equal(COOKIE, 'linkB', 'the older link won');
            assert.equal(currentUsername.value, 'linkB');
            assert.equal(MOST, 1, 'two exchanges ran at the same time');
            assert.equal(VIEWS, 1);
            assert.equal(window.location.hash, '');
            """
        )
    )


def test_a_link_pasted_while_the_page_signs_in_with_another_is_taken() -> None:
    _run_node(
        _two_links(
            """
            window.location.hash = '#token=linkA';
            const mounted = MOUNT();
            await new Promise((resolve) => setTimeout(resolve, 5));
            paste('linkB');
            await mounted;
            await settle();
            assert.deepEqual(POSTS, ['linkA', 'linkB'], 'the second link was dropped');
            assert.equal(COOKIE, 'linkB');
            assert.deepEqual(openSockets(), ['linkB']);
            assert.equal(currentUsername.value, 'linkB');
            assert.equal(VIEWS, 1);
            """
        )
    )


def test_a_refused_newest_link_leaves_the_page_on_the_session_the_cookie_holds() -> None:
    _run_node(
        _two_links(
            """
            REFUSED.add('linkB');
            await MOUNT();
            paste('linkA');
            await flush();
            paste('linkB');
            await settle();
            assert.equal(COOKIE, 'linkA');
            assert.equal(isAuthenticated.value, true);
            assert.equal(currentUsername.value, 'linkA');
            assert.deepEqual(openSockets(), ['linkA']);
            """
        )
    )


def test_a_good_link_after_a_refused_one_leaves_no_error() -> None:
    _run_node(
        _two_links(
            """
            REFUSED.add('linkA');
            await MOUNT();
            paste('linkA');
            await flush();
            paste('linkB');
            await settle();
            assert.equal(isAuthenticated.value, true);
            assert.equal(loginError.value, '');
            assert.deepEqual(openSockets(), ['linkB']);
            """
        )
    )


def test_a_link_that_replaces_a_password_session_gets_its_own_socket() -> None:
    # The form signs in while a link is still being exchanged; the link's answer
    # then replaces the cookie of a page that already holds a socket.
    _run_node(
        _two_links(
            """
            await MOUNT();
            paste('linkA');
            await flush();
            COOKIE = 'password';
            isAuthenticated.value = true;
            await flush();
            assert.deepEqual(openSockets(), ['password']);
            await settle();
            assert.equal(COOKIE, 'linkA');
            assert.deepEqual(openSockets(), ['linkA'], 'the page kept the socket of the replaced session');
            assert.equal(currentUsername.value, 'linkA');
            """
        )
    )
