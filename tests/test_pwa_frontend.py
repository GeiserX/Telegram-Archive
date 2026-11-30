"""PWA shell, manifest and Service Worker contract.

The viewer is installable when the manifest is served from the root with a
scope that contains ``start_url``, and the service worker provides an offline
app shell without ever caching the archive's private API or media.
"""

import json
from pathlib import Path

WEB = Path(__file__).resolve().parents[1] / "telegram_archive" / "web"
TEMPLATE = WEB / "templates" / "index.html"
MANIFEST = WEB / "static" / "manifest.json"
SERVICE_WORKER = WEB / "static" / "sw.js"
WEB_MAIN = WEB / "main.py"


def test_manifest_has_root_scope_and_installability_fields() -> None:
    manifest = json.loads(MANIFEST.read_text(encoding="utf-8"))
    assert manifest["id"] == "/"
    assert manifest["scope"] == "/"
    assert manifest["start_url"] == "/"
    assert manifest["display"] == "standalone"
    assert manifest["prefer_related_applications"] is False
    assert manifest["lang"] == "en"
    for icon in manifest["icons"]:
        path = WEB / "static" / icon["src"].removeprefix("/static/")
        assert path.is_file(), path
    for icon in manifest["icons"]:
        if icon["src"].endswith(("192.png", "512.png")):
            assert "maskable" in icon["purpose"]


def test_template_links_the_root_manifest_and_registers_the_worker_always() -> None:
    html = TEMPLATE.read_text(encoding="utf-8")
    assert '<link rel="manifest" href="/manifest.json">' in html
    assert "beforeinstallprompt" in html
    assert "promptInstall" in html
    assert "installHintOpen" in html
    assert "isOnline" in html
    # The old gate kept the worker out of exactly the installs that needed it.
    assert "'serviceWorker' in navigator && (notificationsEnabled.value || pushEnabled.value)" not in html
    assert "if ('serviceWorker' in navigator) {" in html
    assert "navigator.serviceWorker.register('/sw.js', { scope: '/' })" in html


def test_manifest_route_uses_the_manifest_mime_and_worker_revalidates() -> None:
    source = WEB_MAIN.read_text(encoding="utf-8")
    assert '@app.get("/manifest.json")' in source
    assert 'media_type="application/manifest+json"' in source
    assert '"Cache-Control": "no-cache"' in source
    assert '"Service-Worker-Allowed": "/"' in source


def test_service_worker_caches_the_shell_but_never_private_paths() -> None:
    worker = SERVICE_WORKER.read_text(encoding="utf-8")
    assert "const SHELL_CACHE" in worker
    assert "const SHELL_ASSETS" in worker
    assert "'/manifest.json'" in worker
    assert worker.count("caches.open(SHELL_CACHE)") >= 2
    assert "url.pathname === '/sw.js'" in worker
    for private_path in ("/api/", "/media/", "/auth/", "/ws/"):
        assert f"url.pathname.startsWith('{private_path}')" in worker
    # The shell list must not advertise assets the build does not ship.
    static_root = WEB / "static"
    for line in worker.splitlines():
        path = line.strip().strip("',")
        if path.startswith("/static/") and path.endswith((".js", ".css", ".png", ".svg")):
            assert (static_root / path.removeprefix("/static/")).is_file(), path
