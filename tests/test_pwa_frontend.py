"""Install manifest and service worker registration.

The manifest at /static/manifest.json names its id and scope as the root. The
default scope would already be / (start_url without its file name), so no
extra route is needed. The service worker is registered only when
notifications are on: docs/viewer/live-updates.md promises that
PUSH_NOTIFICATIONS=off registers no worker.
"""

import json
from pathlib import Path

WEB = Path(__file__).resolve().parents[1] / "telegram_archive" / "web"
TEMPLATE = WEB / "templates" / "index.html"
MANIFEST = WEB / "static" / "manifest.json"
SERVICE_WORKER = WEB / "static" / "sw.js"


def test_manifest_names_the_root_as_its_id_and_scope() -> None:
    manifest = json.loads(MANIFEST.read_text(encoding="utf-8"))
    assert manifest["id"] == "/"
    assert manifest["scope"] == "/"
    assert manifest["start_url"] == "/"
    assert manifest["display"] == "standalone"
    for icon in manifest["icons"]:
        path = WEB / "static" / icon["src"].removeprefix("/static/")
        assert path.is_file(), path


def test_template_links_the_static_manifest() -> None:
    html = TEMPLATE.read_text(encoding="utf-8")
    assert '<link rel="manifest" href="/static/manifest.json">' in html


def test_the_worker_registers_only_when_notifications_are_on() -> None:
    html = TEMPLATE.read_text(encoding="utf-8")
    assert "if ('serviceWorker' in navigator && (notificationsEnabled.value || pushEnabled.value)) {" in html
    assert html.count("navigator.serviceWorker.register(") == 1


def test_the_service_worker_has_no_fetch_handler() -> None:
    # The archive is private and the viewer has no offline mode: the worker
    # handles push and notification clicks only, and caches nothing.
    worker = SERVICE_WORKER.read_text(encoding="utf-8")
    assert "addEventListener('fetch'" not in worker
    assert "cache.put(" not in worker
