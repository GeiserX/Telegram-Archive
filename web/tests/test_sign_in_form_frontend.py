"""The sign-in inputs are empty after a sign-in and when a session ends.

The page's own watches, its Back guard and "End every session" run here on the
page's own copy of Vue, so the order in which they fire is the real one. The
browser's history and reload are small models: as in Chromium, a
``history.back()`` cancels a reload that has started and not finished.
"""

from test_frontend_audit_fixes import INDEX_HTML, _extract_const_arrow_function, _run_node
from test_linked_message_frontend import _VUE_RUNTIME

HTML = INDEX_HTML.read_text(encoding="utf-8")

PRELUDE = """
const assert = require('node:assert/strict');
const { ref, computed, watch, nextTick } = Vue;
let reloading = false;
let backs = 0;
const store = new Map();
const sessionStorage = { getItem: (k) => store.get(k) ?? null, setItem: (k, v) => store.set(k, v), removeItem: (k) => store.delete(k) };
const localStorage = { removeItem() {} };
const window = {
    location: { reload: () => { reloading = true; }, assign() {} },
    history: { state: null, pushState(state) { this.state = state; }, back() { backs += 1; reloading = false; } },
    addEventListener() {},
};
const t = (key) => key;
const isAuthenticated = ref(true), userRole = ref('master'), currentUsername = ref('demo');
const loginError = ref(''), loadingAuth = ref(false), loginMode = ref('password'), tokenInput = ref('');
const loginForm = ref({ username: '', password: '' });
const showAdminPanel = ref(false), adminSessionsError = ref(''), adminSessionsMessage = ref('');
const selectedChat = ref(null);
const askConfirm = async () => true, unsubscribeFromPush = async () => {};
const loadAdminAudit = async () => {}, openInitialView = async () => {}, initNotifications = async () => {};
const startSession = () => { isAuthenticated.value = true; };
let answer = { ok: true, status: 200, json: async () => ({ success: true, current_session_ended: true, ended: 1 }) };
const fetch = async () => answer;
const hasAppBack = computed(() => showAdminPanel.value || !!selectedChat.value);
// The form is in the page while nobody is signed in. What it held when it left
// is what a password manager reads.
mount('<form v-if="!isAuthenticated" :user="loginForm.username" :pass="loginForm.password"></form>', () => ({ isAuthenticated, loginForm }));
const inputs = () => ({ ...loginForm.value, token: tokenInput.value });
const type = () => { loginForm.value.username = 'demo'; loginForm.value.password = 'typed-text'; tokenInput.value = 'typed-token'; };
const EMPTY = { username: '', password: '', token: '' };
"""


def _between(start: str, end: str) -> str:
    at = HTML.index(start)
    return HTML[at : HTML.index(end, at)]


def _run(body: str) -> None:
    script = "\n".join(
        [
            '"use strict";',
            _VUE_RUNTIME,
            # A scope of its own: Vue looks for a global `window`.
            "(async () => {",
            PRELUDE,
            _between("const SESSION_END_RELOAD_KEY = ", "const performLogin = async"),
            _extract_const_arrow_function(HTML, "performLogin", asynchronous=True),
            _extract_const_arrow_function(HTML, "performLogout", asynchronous=True),
            _extract_const_arrow_function(HTML, "adminSessionEnded", asynchronous=False),
            _extract_const_arrow_function(HTML, "endAllSessions", asynchronous=True),
            _between("let appGuardActive = false", "// Leave an open forum topic"),
            "watch(hasAppBack, (open) => { if (open) ensureAppGuard(); else dropAppGuard(); });",
            body,
            "process.exit(0);",
            "})().catch((e) => { process.stderr.write(String(e.stack)); process.exit(1); });",
        ]
    )
    _run_node(script)


def test_the_guard_watch_is_the_one_run_here() -> None:
    watch = _between("watch(hasAppBack, (open) => {", "})\n")
    assert " ".join(watch.split()) == "watch(hasAppBack, (open) => { if (open) ensureAppGuard() else dropAppGuard()"


def test_ending_every_session_with_no_chat_open_reloads_and_empties_the_inputs() -> None:
    _run(
        """
        type();
        showAdminPanel.value = true;
        await nextTick();
        assert.ok(window.history.state.tgAppGuard, 'the open panel arms the Back guard');
        await endAllSessions(false);
        await nextTick();
        assert.equal(isAuthenticated.value, false);
        assert.equal(reloading, true, 'a step back in the history cancelled the reload');
        assert.equal(backs, 0);
        assert.deepEqual(inputs(), EMPTY);
        """
    )


def test_the_inputs_are_empty_after_a_sign_in_once_the_form_has_left() -> None:
    _run(
        """
        isAuthenticated.value = false;
        await nextTick();
        type();
        await nextTick();
        await performLogin();
        await nextTick();
        const form = REMOVED.find((n) => n.tag === 'form');
        assert.deepEqual([form.props.user, form.props.pass], ['demo', 'typed-text'], 'the form was emptied while it was in the page');
        assert.deepEqual(inputs(), EMPTY);
        """
    )


def test_the_inputs_are_empty_after_a_sign_out_and_a_session_ended_elsewhere() -> None:
    _run(
        """
        for (const end of [performLogout, async () => { isAuthenticated.value = false; }]) {
            for (const held of [false, true]) {
                isAuthenticated.value = true;
                await nextTick();
                store.clear();
                if (held) store.set('session_end_reload_at', String(Date.now()));
                reloading = false;
                type();
                await end();
                await nextTick();
                assert.equal(reloading, !held);
                assert.deepEqual(inputs(), EMPTY);
            }
        }
        """
    )


def test_a_failed_sign_in_keeps_what_was_typed() -> None:
    _run(
        """
        isAuthenticated.value = false;
        await nextTick();
        type();
        answer = { ok: false, status: 401, json: async () => ({}) };
        await performLogin();
        await nextTick();
        assert.equal(loginError.value, 'Invalid username or password');
        assert.equal(loginForm.value.username, 'demo');
        """
    )
