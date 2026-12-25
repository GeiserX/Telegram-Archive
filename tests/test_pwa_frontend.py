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


def _main_menu(html: str) -> str:
    start = html.index("<template v-if=\"mainMenuPage === 'main'\">")
    return html[start : html.index("<template v-else-if=\"mainMenuPage === 'tools'\">", start)]


INSTALL_PRELUDE = """
"use strict";
const assert = require('node:assert/strict');
const ref = (value) => ({ value });
const computed = (get) => ({ get value() { return get() } });
let STANDALONE = false;
let PHONE = true;
const LISTENERS = {};
const window = {
    navigator: {},
    matchMedia: (query) => ({ matches: query.includes('standalone') ? STANDALONE : PHONE }),
    addEventListener(type, fn) { (LISTENERS[type] = LISTENERS[type] || []).push(fn); },
};
"""


def _install_program(epilogue: str, setup: str = "") -> str:

    html = TEMPLATE.read_text(encoding="utf-8")
    start = html.index("// Install to the home screen (#992).")
    end = html.index("\n\n", html.index("window.addEventListener('appinstalled'", start))
    return (
        INSTALL_PRELUDE
        + setup
        + html[start:end]
        + "\n;(async () => {\n"
        + epilogue
        + "\n})().catch((e) => { process.stderr.write(String(e && e.stack || e)); process.exit(1); });\n"
    )


def test_phone_main_menu_offers_install_app() -> None:
    """#992: a phone user never learned the viewer installs to the home screen."""
    from test_frontend_audit_fixes import _run_node

    html = TEMPLATE.read_text(encoding="utf-8")
    menu = _main_menu(html)
    assert 'v-if="installAppRow"' in menu and '@click="installApp()"' in menu, (
        "the phone main menu has no Install app row"
    )
    assert "{{ t('Install app') }}" in menu
    # Chrome and Edge on Android: the row opens the browser's own prompt.
    _run_node(
        _install_program(
            """
            assert.equal(installAppRow.value, true);
            let prompted = 0;
            const event = { preventDefault() { this.prevented = true }, prompt: async () => { prompted += 1 }, userChoice: Promise.resolve({ outcome: 'accepted' }) };
            for (const fn of LISTENERS.beforeinstallprompt) fn(event);
            assert.equal(event.prevented, true);
            await installApp();
            assert.equal(prompted, 1, 'the row did not open the browser install prompt');
            assert.equal(installHintOpen.value, false);
            for (const fn of LISTENERS.appinstalled) fn({});
            assert.equal(installAppRow.value, false, 'the row stayed after the install');
            """
        )
    )
    # Safari on iOS fires no prompt: the row shows the Share hint.
    _run_node(
        _install_program(
            """
            await installApp();
            assert.equal(installHintOpen.value, true, 'without a prompt the row shows no hint');
            """
        )
    )
    # Already installed, or not a phone: no row.
    _run_node(_install_program("assert.equal(installAppRow.value, false);", "STANDALONE = true;"))
    _run_node(_install_program("assert.equal(installAppRow.value, false);", "PHONE = false;"))
