"""The admin's Sessions tab: ending every session, or every one but this."""

from page import INDEX_HTML
from test_frontend_audit_fixes import _extract_const_arrow_function, _run_node

_JS_PRELUDE = """
"use strict";
const assert = require('node:assert/strict');
const ref = value => ({ value });
const isAuthenticated = ref(true);
const userRole = ref('master');
const currentUsername = ref('test-master');
const showAdminPanel = ref(true);
let auditLoads = 0;
const loadAdminAudit = async () => { auditLoads += 1; };
let confirmAnswer = true;
// The question is the dialog-shaped askConfirm now, never the browser's box.
const askConfirm = async () => confirmAnswer;
const calls = [];
let nextResponse = null;
const fetch = async (url, options) => { calls.push({ url, options }); return nextResponse; };
const reply = (status, body) => ({ ok: status < 400, status, json: async () => body });
let unsubscribes = 0;
const unsubscribeFromPush = async () => { unsubscribes += 1; };
const removedKeys = [];
let signingOut = false;
const localStorage = { removeItem: key => removedKeys.push(key) };
"""


def _end_all_script(body: str) -> str:
    html = INDEX_HTML.read_text(encoding="utf-8")
    function = _extract_const_arrow_function(html, "endAllSessions", asynchronous=True)
    refs = "const adminSessionsError = ref('');\nconst adminSessionsMessage = ref('');\n"
    runner = f"(async () => {{\n{body}\n}})().catch(error => {{ process.stderr.write(`${{error.stack}}\\n`); process.exitCode = 1; }});"
    ended = _extract_const_arrow_function(html, "adminSessionEnded", asynchronous=False)
    return "\n".join([_JS_PRELUDE, refs, ended + ";", function, runner])


def test_admin_panel_has_the_sessions_tab():
    html = INDEX_HTML.read_text(encoding="utf-8")
    assert '@click="endAllSessions(false)"' in html
    assert '@click="endAllSessions(true)"' in html
    assert "endAllSessions," in html


def test_ending_every_session_returns_to_the_login_page():
    _run_node(
        _end_all_script(
            """
nextResponse = reply(200, { success: true, ended: 3, current_session_ended: true });
await endAllSessions(false);
assert.equal(unsubscribes, 1);
assert.deepEqual(removedKeys, ['push_enabled']);
assert.equal(calls.length, 1);
assert.equal(calls[0].url, '/api/admin/sessions/end-all?keep_current=false');
assert.equal(calls[0].options.method, 'POST');
assert.equal(isAuthenticated.value, false);
assert.equal(showAdminPanel.value, false);
assert.equal(userRole.value, '');
"""
        )
    )


def test_a_session_that_ends_in_the_tab_reloads_the_page():
    """Logout, end-all and every 401 flip isAuthenticated; the flip must reload.

    Showing only the login form kept the open chat, its messages and the
    decoded media in memory, so the next login on the tab saw them again.
    """
    html = INDEX_HTML.read_text(encoding="utf-8")
    assert "watch(isAuthenticated, reloadWhenSessionEnds)" in html
    function = _extract_const_arrow_function(html, "reloadWhenSessionEnds", asynchronous=False)
    _run_node(
        "\n".join(
            [
                '"use strict";',
                "const assert = require('node:assert/strict');",
                "let reloads = 0;",
                "const window = { location: { reload: () => { reloads += 1 } } };",
                "const store = new Map();",
                "const sessionStorage = { getItem: k => store.get(k) ?? null, setItem: (k, v) => store.set(k, v) };",
                "const SESSION_END_RELOAD_KEY = 'session_end_reload_at';",
                "const SESSION_END_RELOAD_GUARD_MS = 10000;",
                "const SESSION_ENDED_NOTICE_KEY = 'session_ended_notice';",
                "let signingOut = false;",
                "let appGuardActive = false;",
                "const t = key => key;",
                "const loginError = { value: '' };",
                "let clock = 1000000;",
                "Date.now = () => clock;",
                function,
                "reloadWhenSessionEnds(true, false);",
                "reloadWhenSessionEnds(false, false);",
                "assert.equal(reloads, 0);",
                # A plain reload keeps the address, so the chat ref in it survives.
                "reloadWhenSessionEnds(false, true);",
                "assert.equal(reloads, 1);",
                # The server called the session live on load and then refused it:
                # a second flip right after the reload stays put.
                "clock += 2000;",
                "reloadWhenSessionEnds(false, true);",
                "assert.equal(reloads, 1);",
                "clock += 10000;",
                "reloadWhenSessionEnds(false, true);",
                "assert.equal(reloads, 2);",
            ]
        )
    )
    assert "const SESSION_END_RELOAD_KEY = 'session_end_reload_at'" in html
    assert "const SESSION_END_RELOAD_GUARD_MS = 10000" in html


def test_keeping_this_session_reports_the_count_and_stays():
    _run_node(
        _end_all_script(
            """
nextResponse = reply(200, { success: true, ended: 2, current_session_ended: false });
await endAllSessions(true);
assert.equal(unsubscribes, 0);
assert.deepEqual(removedKeys, []);
assert.equal(calls[0].url, '/api/admin/sessions/end-all?keep_current=true');
assert.equal(isAuthenticated.value, true);
assert.equal(showAdminPanel.value, true);
assert.equal(adminSessionsMessage.value, 'Ended 2 sessions.');
assert.equal(auditLoads, 1);
"""
        )
    )


def test_session_that_did_not_end_keeps_its_push():
    """A proxy admin ends everything but has no session of its own, so its push stays."""
    _run_node(
        _end_all_script(
            """
nextResponse = reply(200, { success: true, ended: 3, current_session_ended: false });
await endAllSessions(false);
assert.equal(unsubscribes, 0);
assert.deepEqual(removedKeys, []);
assert.equal(isAuthenticated.value, true);
assert.equal(adminSessionsMessage.value, 'Ended 3 sessions.');
"""
        )
    )


def test_cancelled_confirm_sends_nothing_and_errors_are_shown():
    _run_node(
        _end_all_script(
            """
confirmAnswer = false;
await endAllSessions(false);
assert.equal(calls.length, 0);
assert.equal(unsubscribes, 0);

confirmAnswer = true;
nextResponse = reply(403, { detail: 'Admin access required' });
await endAllSessions(false);
assert.equal(adminSessionsError.value, 'Admin access required');
assert.equal(isAuthenticated.value, true);

nextResponse = { ok: false, status: 500, json: async () => { throw new Error('not json'); } };
await endAllSessions(false);
assert.equal(adminSessionsError.value, 'Failed to end sessions');

nextResponse = null;
await endAllSessions(false);
assert.equal(adminSessionsError.value, 'Network error');

// None of the failures touched this browser's push channel.
assert.equal(unsubscribes, 0);
assert.deepEqual(removedKeys, []);
"""
        )
    )
