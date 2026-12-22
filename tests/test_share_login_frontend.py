"""Share-token sign-in explains a 403: the server refuses share links where their session could not sign in."""

import json

from test_frontend_audit_fixes import INDEX_HTML, _matching_closing_brace
from test_frontend_bootstrap import _run_setup_program

UNAVAILABLE = "Share login is unavailable in this setup"

_LOGIN_PRELUDE = """
const ref = (value) => ({ value })
const isAuthenticated = ref(false)
const loadingAuth = ref(false)
const loginMode = ref(MODE)
const loginForm = ref({ username: 'reader', password: 'right' })
const tokenInput = ref('share')
const loginError = ref('')
const userRole = ref('')
const currentUsername = ref('')
const noDownload = ref(false)
const openInitialView = async () => {}
const initNotifications = async () => {}
const fetch = async () => ({ ok: false, status: 403 })
console.error = () => {}
"""


def _login_error(mode: str) -> str:
    html = INDEX_HTML.read_text(encoding="utf-8")
    return _run_setup_program(
        html,
        ("const performLogin = async () =>",),
        f"const MODE = {json.dumps(mode)}\n" + _LOGIN_PRELUDE,
        "performLogin().then(() => console.log(JSON.stringify(loginError.value)))",
    )


def test_token_form_explains_a_refused_share_login() -> None:
    assert _login_error("token") == UNAVAILABLE


def test_password_form_keeps_its_generic_error_on_403() -> None:
    assert _login_error("password") == "Unexpected error, please try again"


def test_token_link_explains_a_refused_share_login() -> None:
    html = INDEX_HTML.read_text(encoding="utf-8")
    start = html.index("if (urlToken) {")
    block = html[start : _matching_closing_brace(html, html.index("{", start)) + 1]
    prelude = """
const ref = (value) => ({ value })
const isAuthenticated = ref(false)
const loginError = ref('')
const userRole = ref('')
const currentUsername = ref('')
const noDownload = ref(false)
const urlToken = 'share'
const window = { location: new URL('https://archive.example/#token=share'), history: { replaceState() {} } }
const fetch = async () => ({ ok: false, status: STATUS })
"""
    for status, expected in ((403, UNAVAILABLE), (401, "")):
        out = _run_setup_program(
            html,
            (),
            f"const STATUS = {status}\n" + prelude,
            ";(async () => {\n" + block + "\nconsole.log(JSON.stringify(loginError.value))\n})()",
        )
        assert out == expected, status


def test_password_form_shows_503_detail_when_auth_unconfigured() -> None:
    html = INDEX_HTML.read_text(encoding="utf-8")
    prelude = (
        _LOGIN_PRELUDE.replace(
            "const fetch = async () => ({ ok: false, status: 403 })",
            "const fetch = async () => ({ ok: false, status: 503, json: async () => ({ detail: 'Viewer authentication is not configured' }) })",
        )
        + "\nconst t = (key) => 'TR:' + key\n"
    )
    out = _run_setup_program(
        html,
        ("const performLogin = async () =>",),
        'const MODE = "password"\n' + prelude,
        "performLogin().then(() => console.log(JSON.stringify(loginError.value)))",
    )
    assert out == "TR:Viewer authentication is not configured"
