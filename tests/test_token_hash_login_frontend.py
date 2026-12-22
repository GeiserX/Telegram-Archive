"""A ``#token=`` typed into an open sign-in page signs in without a reload (#998).

The share-link auto-login used to run once, inside ``onMounted``. Nothing
listened for ``hashchange``, so changing the address of an open sign-in page
to ``/#token=...`` did nothing until a reload. The real ``onMounted`` runs here
under node, then the test changes the hash and fires the page's listeners.
"""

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
    return "\n".join(parts)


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
