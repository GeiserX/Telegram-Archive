"""The sign-in page says the session ended, once, after the reload (#976).

A 401 sets ``isAuthenticated`` to false, and the watch on it reloads the page.
That unmounted the admin dialog together with its message, so the reader landed
on a bare sign-in form. The notice now crosses the reload in session storage.
The template's own watch handler, sign-out, "end every session" and first
session check run here under node, over page loads that share one storage.
"""

from test_frontend_audit_fixes import INDEX_HTML, _extract_const_arrow_function, _run_node, with_i18n_stubs
from test_frontend_bootstrap import _setup_function

HTML = INDEX_HTML.read_text(encoding="utf-8")

PRELUDE = """
"use strict";
const assert = require('node:assert/strict');
const console = { error: () => {}, log: () => {}, warn: () => {} };
const ref = (value) => ({ value });
const ENDED = 'Your session ended. Sign in again.';
const STORE = new Map();
let STORAGE_FAILS = false;
const guarded = (fn) => (...args) => { if (STORAGE_FAILS) throw new Error('SecurityError'); return fn(...args); };
const sessionStorage = {
    getItem: guarded((k) => STORE.get(k) ?? null),
    setItem: guarded((k, v) => { STORE.set(k, String(v)); }),
    removeItem: guarded((k) => { STORE.delete(k); }),
};
const localStorage = { removeItem() {} };
const navigator = {};
let CLOCK = 1000000;
Date.now = () => CLOCK;
let RELOADS = 0;
const history = { replaceState() {} };
const window = { location: Object.assign(new URL('https://archive.example/'), { assign() {} }), addEventListener() {}, history };
window.location.reload = () => { RELOADS += 1; };
let AUTH = () => ({ ok: true, status: 200, json: async () => ({ authenticated: SIGNED_IN, auth_required: true }) });
let SIGNED_IN = true;
let END_ALL = () => ({ ok: true, status: 200, json: async () => ({ current_session_ended: true, ended: 1 }) });
let DURING_LOGOUT = () => {};
"""

# One page load: every setup-scope name starts fresh, session storage stays.
PAGE_STATE = """
let MOUNT = null;
const onMounted = (fn) => { MOUNT = fn; };
let notificationClickReady = false;
let pendingNotificationClick = null;
const openNotificationTarget = async () => {};
const authRequired = ref(false), oidcEnabled = ref(false), noDownload = ref(false);
const userRole = ref(''), currentUsername = ref(''), loginError = ref('');
const authCheckFailed = ref(false), loadingAuth = ref(true), checkingSession = ref(true);
const showAdminPanel = ref(true), adminSessionsError = ref(''), adminSessionsMessage = ref('');
let live = false;
let appGuardActive = false;
const isAuthenticated = {
    get value() { return live; },
    // Vue runs the watch after the code that set the value, as a microtask.
    set value(now) { const before = live; live = now; if (now !== before) queueMicrotask(() => reloadWhenSessionEnds(now, before)); },
};
const signInWithLinkToken = async () => { if (LINK_ERROR) loginError.value = LINK_ERROR; };
const onLinkTokenHashChange = async () => {};
const openInitialView = async () => {}, initNotifications = async () => {};
const flushPendingNotificationClick = async () => {}, finishInitialization = () => {};
const noteViewPick = () => {}, unsubscribeFromPush = async () => {}, loadAdminAudit = async () => {};
const askConfirm = async () => true;
const fetch = async (url) => {
    if (url === '/api/auth/check') return AUTH();
    if (url === '/api/logout') { DURING_LOGOUT(isAuthenticated); return { ok: true, json: async () => ({}) }; }
    if (url.startsWith('/api/admin/sessions/end-all')) return END_ALL();
    throw new Error('unexpected fetch ' + url);
};
"""


def _line(declaration: str) -> str:
    """A one-line setup-scope declaration, or nothing when the page has none."""
    start = HTML.find(declaration)
    return "" if start < 0 else HTML[start : HTML.index("\n", start)]


def _page() -> str:
    mount = HTML.index("onMounted(async () =>", HTML.index("// Auth check on mount"))
    parts = [
        PAGE_STATE,
        _line("const SESSION_END_RELOAD_KEY = "),
        _line("const SESSION_END_RELOAD_GUARD_MS = "),
        _line("const SESSION_ENDED_NOTICE_KEY = "),
        _line("let signingOut = "),
        _extract_const_arrow_function(HTML, "reloadWhenSessionEnds", asynchronous=False),
        _extract_const_arrow_function(HTML, "performLogout", asynchronous=True),
        _extract_const_arrow_function(HTML, "adminSessionEnded", asynchronous=False),
        _extract_const_arrow_function(HTML, "endAllSessions", asynchronous=True),
        _setup_function(HTML[mount:], "onMounted(async () =>") + ");",
    ]
    if "const takeSessionEndedNotice = " in HTML:
        parts.append(_extract_const_arrow_function(HTML, "takeSessionEndedNotice", asynchronous=False))
    return ";\n".join(parts)


def _run(epilogue: str) -> None:
    _run_node(
        with_i18n_stubs(
            PRELUDE
            + "let LINK_ERROR = '';\nconst load = async () => {\n"
            + _page()
            + """
;await MOUNT();
return { isAuthenticated, loginError, performLogout, endAllSessions, settle: () => new Promise((r) => setImmediate(r)) };
};
(async () => {
"""
            + epilogue
            + "\n})().catch((e) => { process.stderr.write(String(e && e.stack || e)); process.exit(1); });\n"
        )
    )


def test_an_ended_session_says_so_on_the_sign_in_page_once() -> None:
    _run(
        """
        const app = await load();
        SIGNED_IN = false;
        app.isAuthenticated.value = false;
        await app.settle();
        assert.equal(RELOADS, 1);
        assert.equal((await load()).loginError.value, ENDED, 'the sign-in page after the reload does not say the session ended');
        assert.equal((await load()).loginError.value, '', 'the notice came back after another reload');
        """
    )


def test_the_notice_shows_when_the_reload_is_held_back() -> None:
    _run(
        """
        STORE.set('session_end_reload_at', String(CLOCK - 2000));
        const app = await load();
        app.isAuthenticated.value = false;
        await app.settle();
        assert.equal(RELOADS, 0);
        assert.equal(app.loginError.value, ENDED, 'the held-back page does not say the session ended');
        SIGNED_IN = false;
        assert.equal((await load()).loginError.value, '', 'the notice came back after a reload');
        """
    )


def test_the_notice_survives_a_failed_session_check() -> None:
    for answer in ("() => ({ ok: false, status: 502 })", "() => { throw new TypeError('offline'); }"):
        _run(
            f"""
            const app = await load();
            app.isAuthenticated.value = false;
            await app.settle();
            AUTH = {answer};
            assert.equal((await load()).loginError.value, ENDED);
            """
        )


def test_a_first_visit_and_a_new_sign_in_say_nothing() -> None:
    _run(
        """
        SIGNED_IN = false;
        assert.equal((await load()).loginError.value, '');
        // The session came back before the reload: signed in, and nothing is kept for later.
        SIGNED_IN = true;
        const app = await load();
        app.isAuthenticated.value = false;
        await app.settle();
        assert.equal((await load()).loginError.value, '');
        SIGNED_IN = false;
        assert.equal((await load()).loginError.value, '', 'an old notice was kept');
        """
    )


def test_signing_out_on_purpose_says_nothing() -> None:
    for leave in ("performLogout()", "endAllSessions(false)"):
        for guard in ("", "STORE.set('session_end_reload_at', String(CLOCK - 2000));"):
            _run(
                f"""
                {guard}
                const app = await load();
                await app.{leave};
                await app.settle();
                assert.equal(app.isAuthenticated.value, false);
                assert.equal(app.loginError.value, '');
                SIGNED_IN = false;
                assert.equal((await load()).loginError.value, '', {leave!r} + ' was reported as an ended session');
                """
            )


def test_a_poll_refused_while_signing_out_says_nothing() -> None:
    _run(
        """
        DURING_LOGOUT = (isAuthenticated) => { isAuthenticated.value = false; };
        const app = await load();
        await app.performLogout();
        await app.settle();
        SIGNED_IN = false;
        assert.equal((await load()).loginError.value, '');
        """
    )


def test_a_refused_end_all_does_not_hide_a_later_ended_session() -> None:
    for answer in (
        "() => ({ ok: false, status: 500, json: async () => ({}) })",
        "() => { throw new TypeError('offline'); }",
        "() => ({ ok: true, status: 200, json: async () => ({ current_session_ended: false, ended: 0 }) })",
        "() => ({ ok: false, status: 401, json: async () => ({}) })",
    ):
        _run(
            f"""
            END_ALL = {answer};
            const app = await load();
            await app.endAllSessions(false);
            app.isAuthenticated.value = false;
            await app.settle();
            SIGNED_IN = false;
            assert.equal((await load()).loginError.value, ENDED);
            """
        )


def test_a_link_error_is_not_replaced_by_the_notice() -> None:
    _run(
        """
        const app = await load();
        app.isAuthenticated.value = false;
        await app.settle();
        SIGNED_IN = false;
        LINK_ERROR = 'This link has expired or was revoked.';
        assert.equal((await load()).loginError.value, LINK_ERROR);
        """
    )


def test_without_session_storage_the_page_still_loads_and_reloads() -> None:
    _run(
        """
        STORAGE_FAILS = true;
        const app = await load();
        app.isAuthenticated.value = false;
        await app.settle();
        assert.equal(RELOADS, 1);
        assert.equal((await load()).loginError.value, '');
        """
    )
