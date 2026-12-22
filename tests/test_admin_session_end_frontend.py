"""An admin form says the session ended instead of a bare "Unauthorized" (#976).

Another sign-in can push the admin session out, or a logout in another tab can
end it. Every admin call then answers 401 ``{"detail": "Unauthorized"}``. The
rest of the app sets ``isAuthenticated`` to false on a 401, which sends the page
back to sign-in. The admin forms copied ``detail`` into their error box instead.
The real handlers run here under node with a stubbed ``fetch``.
"""

import json

import pytest
from test_frontend_audit_fixes import INDEX_HTML, _extract_const_arrow_function, _run_node

HTML = INDEX_HTML.read_text(encoding="utf-8")
ENDED = "Your session ended. Sign in again."

PRELUDE = """
"use strict";
const assert = require('node:assert/strict');
const console = { error: () => {}, log: () => {}, warn: () => {} };
const ref = (value) => ({ value });
const isAuthenticated = ref(true);
const adminError = ref('');
const adminTokenError = ref('');
const adminNewToken = ref('');
const adminEditingId = ref(null);
const adminFormOpen = ref(true);
const adminTokenFormOpen = ref(true);
const adminViewerAllAccounts = ref(true);
const emptyViewerForm = () => ({ username: '', password: '', allowed_chat_refs: [], allowed_accounts: [], is_active: true, no_download: false });
const adminViewerForm = ref({ username: 'viewer123', password: 'example-password-123', allowed_chat_refs: ['123456789'], allowed_accounts: [], is_active: true, no_download: false });
const adminTokenForm = ref({ label: 'test-token', allowed_chat_refs: ['123456789'], no_download: false, expires_at: '' });
const askConfirm = async () => true;
let RELOADS = 0;
const loadAdminViewers = async () => { RELOADS += 1; };
const loadAdminTokens = async () => { RELOADS += 1; };
const adminViewers = ref(['old']);
const adminChats = ref(['old']);
const adminTokens = ref(['old']);
const adminAuditLogs = ref(['old']);
const adminAuditCapped = ref(false);
const adminAuditFilter = ref('all');
let STATUS = 401;
let DETAIL = 'Unauthorized';
const fetch = async () => ({ ok: STATUS < 300, status: STATUS, json: async () => ({ detail: DETAIL }) });
"""

HANDLERS = ("saveViewer", "createToken", "deleteViewer", "revokeToken", "deleteToken")
LOADERS = ("loadAdminViewers", "loadAdminChats", "loadAdminAudit", "loadAdminTokens")


def _declarations() -> str:
    parts = []
    if "const adminSessionEnded = " in HTML:
        parts.append(_extract_const_arrow_function(HTML, "adminSessionEnded", asynchronous=False))
    for name in HANDLERS:
        parts.append(_extract_const_arrow_function(HTML, name, asynchronous=True))
    return "\n".join(parts)


def _loader(name: str) -> str:
    """One read loader, renamed so the stubs above stay in place for the forms."""
    source = _extract_const_arrow_function(HTML, name, asynchronous=True)
    prefix = ""
    if name == "loadAdminAudit":
        start = HTML.index("                const AUDIT_LIMIT = ")
        prefix = HTML[start : HTML.index("                const loadAdminAudit = ", start)]
    return prefix + source.replace(f"const {name} = ", f"const real_{name} = ", 1)


def _run(epilogue: str, extra: str = "") -> None:
    _run_node(
        PRELUDE
        + _declarations()
        + "\n;\n"
        + extra
        + "\n;(async () => {\n"
        + epilogue
        + "\n})().catch((e) => { process.stderr.write(String(e && e.stack || e)); process.exit(1); });\n"
    )


def test_a_401_from_a_form_save_says_the_session_ended_and_signs_out() -> None:
    for call, box in (
        ("saveViewer()", "adminError"),
        ("(adminEditingId.value = 7, saveViewer())", "adminError"),
        ("createToken()", "adminTokenError"),
    ):
        _run(
            f"""
            await {call};
            assert.notEqual({box}.value, 'Unauthorized', {json.dumps(call)} + ' showed the bare word Unauthorized');
            assert.equal({box}.value, {json.dumps(ENDED)}, {json.dumps(call)});
            assert.equal(isAuthenticated.value, false, {json.dumps(call)} + ' kept the ended session signed in');
            """
        )


def test_a_401_from_delete_and_revoke_signs_out() -> None:
    for call in (
        "deleteViewer({ id: 7, username: 'viewer123' })",
        "revokeToken({ id: 3, label: 'test-token' })",
        "deleteToken({ id: 3, label: 'test-token' })",
    ):
        _run(
            f"""
            await {call};
            assert.equal(isAuthenticated.value, false, {json.dumps(call)} + ' ignored a 401');
            assert.equal(RELOADS, 0, {json.dumps(call)} + ' reloaded the admin list after a 401');
            """
        )


def test_a_403_keeps_its_own_message_and_the_session() -> None:
    _run(
        """
        STATUS = 403; DETAIL = 'Admin access required';
        await saveViewer();
        assert.equal(adminError.value, 'Admin access required');
        await createToken();
        assert.equal(adminTokenError.value, 'Admin access required');
        assert.equal(isAuthenticated.value, true);
        """
    )


@pytest.mark.parametrize("name", LOADERS)
def test_a_401_from_each_admin_list_signs_out(name: str) -> None:
    box = "adminTokenError" if name == "loadAdminTokens" else "adminError"
    _run(
        f"""
        await real_{name}();
        assert.equal(isAuthenticated.value, false, '{name} kept an ended session signed in');
        assert.equal({box}.value, {json.dumps(ENDED)}, '{name}');
        """,
        extra=_loader(name),
    )


@pytest.mark.parametrize("name", LOADERS)
def test_a_list_that_loads_keeps_the_session(name: str) -> None:
    _run(
        f"""
        STATUS = 200;
        await real_{name}();
        assert.equal(isAuthenticated.value, true, '{name}');
        assert.equal(adminError.value, '');
        """,
        extra=_loader(name),
    )
