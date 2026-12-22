"""The share-link form stops a past expiry before it sends (#966).

The ``datetime-local`` field had no ``min``, so the picker offered past times,
and ``createToken`` posted them. The server then answered 400 with an English
``detail`` that the form showed as is. The form now checks the time first and
shows a translated message; the server's 400 stays as the backstop.
The real handler runs here under node with a stubbed ``fetch``.
"""

import json
import re

from test_frontend_audit_fixes import INDEX_HTML, _extract_const_arrow_function, _run_node

HTML = INDEX_HTML.read_text(encoding="utf-8")
PAST = "Pick an expiry time in the future."
PARTIAL = "Enter both the date and the time, or clear the field."
I18N = INDEX_HTML.parent.parent / "static" / "i18n"

PRELUDE = """
"use strict";
const assert = require('node:assert/strict');
const console = { error: () => {}, log: () => {}, warn: () => {} };
const ref = (value) => ({ value });
const t = (key) => 'T:' + key;
const isAuthenticated = ref(true);
const adminTokenError = ref('');
const adminNewToken = ref('');
const adminTokenFormOpen = ref(true);
const adminTokenForm = ref({ label: 'test-token', allowed_chat_refs: ['123456789'], no_download: false, expires_at: '' });
const adminSessionEnded = () => false;
const loadAdminTokens = async () => {};
const POSTS = [];
const fetch = async (url, init) => { POSTS.push(init && init.body); return { ok: false, status: 400, json: async () => ({ detail: 'expires_at must be in the future' }) }; };
const pad = (n) => String(n).padStart(2, '0');
const local = (d) => `${d.getFullYear()}-${pad(d.getMonth() + 1)}-${pad(d.getDate())}T${pad(d.getHours())}:${pad(d.getMinutes())}`;
"""


def _run(epilogue: str) -> None:
    body = _extract_const_arrow_function(HTML, "createToken", asynchronous=True)
    if "const localDateTimeNow = " in HTML:
        body = _extract_const_arrow_function(HTML, "localDateTimeNow", asynchronous=False) + "\n" + body
    _run_node(
        PRELUDE
        + body
        + "\n;(async () => {\n"
        + epilogue
        + "\n})().catch((e) => { process.stderr.write(String(e && e.stack || e)); process.exit(1); });\n"
    )


def test_a_past_expiry_sends_nothing_and_says_why_in_the_users_language() -> None:
    for when in ("new Date(Date.now() - 60 * 60 * 1000)", "new Date(Date.now() - 60 * 1000)"):
        _run(
            f"""
            adminTokenForm.value.expires_at = local({when});
            await createToken();
            assert.equal(POSTS.length, 0, 'a past expiry was posted to the server');
            assert.equal(adminTokenError.value, {json.dumps("T:" + PAST)});
            assert.equal(adminTokenFormOpen.value, true);
            """
        )


def test_the_form_leaves_the_checks_to_the_page() -> None:
    # With min set, Chromium stops a past time on its own, in its own bubble,
    # and the submit handler never runs.
    match = re.search(r'<form\b[^>]*@submit\.prevent="createToken"[^>]*>', HTML)
    assert match, "the share-link form is gone"
    assert re.search(r"\snovalidate[\s>]", match.group(0)), match.group(0)


def test_a_half_typed_expiry_is_not_sent_as_no_expiry() -> None:
    # A day without a time reads as an empty value; only validity.badInput
    # tells it from a field left empty. Sent as is, the link never expires.
    _run(
        f"""
        const field = {{ validity: {{ badInput: true }} }};
        await createToken({{ target: {{ querySelector: () => field }} }});
        assert.equal(POSTS.length, 0, 'a half-typed expiry was posted as no expiry');
        assert.equal(adminTokenError.value, {json.dumps("T:" + PARTIAL)});
        field.validity.badInput = false;
        await createToken({{ target: {{ querySelector: () => field }} }});
        assert.equal(POSTS.length, 1, 'an empty expiry never reached the server');
        """
    )


def test_an_expiry_the_browser_cannot_read_is_reported() -> None:
    _run(
        f"""
        adminTokenForm.value.expires_at = '12026-01-01T10:00';
        await createToken();
        assert.equal(POSTS.length, 0);
        assert.equal(adminTokenError.value, {json.dumps("T:" + PAST)});
        """
    )


def test_a_future_or_empty_expiry_still_reaches_the_server() -> None:
    for value in ("local(new Date(Date.now() + 2 * 24 * 60 * 60 * 1000))", "''"):
        _run(
            f"""
            adminTokenForm.value.expires_at = {value};
            await createToken();
            assert.equal(POSTS.length, 1, {json.dumps(value)} + ' never reached the server');
            """
        )


def test_the_picker_offers_no_past_time() -> None:
    match = re.search(r'<input v-model="adminTokenForm\.expires_at"[^>]*>', HTML)
    assert match, "the expiry field is gone"
    assert ':min="localDateTimeNow()"' in match.group(0), match.group(0)
    _run(
        """
        const before = local(new Date());
        const min = localDateTimeNow();
        const after = local(new Date());
        assert.ok(min === before || min === after, 'min is ' + min + ', not the local time now');
        """
    )


def test_the_expiry_messages_are_in_every_dictionary() -> None:
    for code in ("en", "es", "ar", "zh-hans", "zh-hant"):
        entries = json.loads((I18N / f"{code}.json").read_text(encoding="utf-8"))
        assert PAST in entries and PARTIAL in entries, code
