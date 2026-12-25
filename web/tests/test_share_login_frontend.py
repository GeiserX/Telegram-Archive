"""Share-token sign-in explains every refusal.

A 403: the server refuses share links where their session could not sign in.
A 401 on a ``#token=`` link: the link expired or was revoked (#970). A 429: the
per-IP rate limit. The token leaves the address in every case.
"""

import json

from test_frontend_audit_fixes import INDEX_HTML, _extract_const_arrow_function
from test_frontend_bootstrap import _run_setup_program

UNAVAILABLE = "Share login is unavailable in this setup"
EXPIRED_LINK = "This link has expired or was revoked."
RATE_LIMITED = "Too many attempts. Try again later."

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
    sign_in = _extract_const_arrow_function(html, "signInWithLinkToken", asynchronous=True)
    prelude = """
const ref = (value) => ({ value })
const isAuthenticated = ref(false)
const authRequired = ref(true)
const loginError = ref('')
let waitingLinkToken = null
let exchangingLink = false
const CLEANED = []
const window = { location: new URL('https://archive.example/#token=share'), history: { replaceState(_s, _t, url) { CLEANED.push(String(url)) } } }
const fetch = async () => ({ ok: false, status: STATUS, json: async () => ({ detail: 'Invalid or expired token' }) })
"""
    for status, expected in ((403, UNAVAILABLE), (401, EXPIRED_LINK), (429, RATE_LIMITED)):
        out = _run_setup_program(
            html,
            (),
            f"const STATUS = {status}\n" + prelude,
            ";(async () => {\n"
            + sign_in
            + "\nconst signedIn = await signInWithLinkToken()"
            + "\nconsole.log(JSON.stringify({ signedIn, error: loginError.value, cleaned: CLEANED }))\n})()",
        )
        assert out == {"signedIn": False, "error": expected, "cleaned": ["https://archive.example/"]}, status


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


def test_password_form_translates_known_503_details_and_keeps_unknown_verbatim() -> None:
    html = INDEX_HTML.read_text(encoding="utf-8")
    cases = [
        ("Password sign-in is not configured", "TR:Password sign-in is not configured"),
        ("Database temporarily unavailable", "TR:Database temporarily unavailable"),
        (
            "Database temporarily unavailable, please try again later",
            "TR:Database temporarily unavailable, please try again later",
        ),
        ("Custom upstream maintenance", "Custom upstream maintenance"),
        ("toString", "toString"),
        ("constructor", "constructor"),
    ]
    for detail, expected in cases:
        prelude = (
            _LOGIN_PRELUDE.replace(
                "const fetch = async () => ({ ok: false, status: 403 })",
                f"const fetch = async () => ({{ ok: false, status: 503, json: async () => ({{ detail: {json.dumps(detail)} }}) }})",
            )
            + "\nconst t = (key) => 'TR:' + key\n"
        )
        out = _run_setup_program(
            html,
            ("const performLogin = async () =>",),
            'const MODE = "password"\n' + prelude,
            "performLogin().then(() => console.log(JSON.stringify(loginError.value)))",
        )
        assert out == expected, f"detail={detail!r}: got {out!r}, want {expected!r}"
