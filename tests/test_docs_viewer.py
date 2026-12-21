"""Checks for viewer docs (#953, #959, #985, #997, and E2 docs part #952 #988 #992 #999)."""

from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
ACCESS = ROOT / "docs" / "viewer" / "access.md"
EXPOSING = ROOT / "docs" / "viewer" / "exposing.md"
LIVE_UPDATES = ROOT / "docs" / "viewer" / "live-updates.md"
USING = ROOT / "docs" / "viewer" / "using-the-viewer.md"
API = ROOT / "docs" / "reference" / "api.md"
UPGRADING = ROOT / "docs" / "operations" / "upgrading.md"


def test_oidc_signature_check_documented():
    access = ACCESS.read_text(encoding="utf-8")
    assert "does not check its signature" not in access
    assert "jwks_uri" in access
    assert "id_token_signing_alg_values_supported" in access
    assert "32" in access
    upgrading = UPGRADING.read_text(encoding="utf-8")
    assert "jwks_uri" in upgrading
    assert "id_token_signing_alg_values_supported" in upgrading


def test_docs_and_redoc_are_working_and_assets_listed():
    exposing = EXPOSING.read_text(encoding="utf-8")
    api = API.read_text(encoding="utf-8")
    assert "render blank" not in exposing
    assert "render blank" not in api
    assert "/docs/assets/*" in exposing


def test_push_403_keeps_subscription():
    text = LIVE_UPDATES.read_text(encoding="utf-8")
    assert "404, 410 or 403" not in text
    assert "404 or 410" in text
    assert "403" in text


def test_inactive_viewer_sign_in_message_documented():
    text = ACCESS.read_text(encoding="utf-8")
    active_rows = [line for line in text.splitlines() if line.startswith("| Active |")]
    assert active_rows, "Missing | Active | row in access.md"
    assert "Invalid username or password" in active_rows[0]


def test_using_the_viewer_e2_addendum_documented():
    text = USING.read_text(encoding="utf-8")
    assert "Copy chat link" in text
    assert "`?chat=<ref>`" in text
    assert "`+N`" in text
    assert "Install app" in text
    assert "A round video tile jumps to its message." not in text
    assert "A round video tile opens in the lightbox like other videos" in text
