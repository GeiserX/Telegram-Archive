"""Viewer parity contract: responsive layout, shared actions, media controls.

These are the cross-device invariants the acceptance pass added. They are
string/structure checks because the template is one file and the interactive
behavior is covered by Chromium in development; the node suite covers the Back
guard separately.
"""

from pathlib import Path

INDEX_HTML = Path(__file__).resolve().parents[1] / "telegram_archive" / "web" / "templates" / "index.html"


def _html() -> str:
    return INDEX_HTML.read_text(encoding="utf-8")


def test_tablet_is_a_two_pane_layout_not_a_desktop_third_column() -> None:
    html = _html()
    assert 'class="info-panel-scrim"' in html
    assert "@media (min-width: 768px) and (max-width: 1023px)" in html
    assert "width: clamp(280px, 36vw, 340px);" in html
    assert "width: min(380px, 46vw);" in html
    assert html.count('class="pane-resize-handle hidden lg:block"') == 2


def test_desktop_context_menu_and_phone_long_press_share_one_action_list() -> None:
    html = _html()
    assert "const messageMenuActions = computed(" in html
    assert '@contextmenu.prevent="openMessageMenu(msg, $event)"' in html
    assert '@pointerdown="startMessageLongPress(msg, $event)"' in html
    assert "[() => messageMenu.value, () => closeMessageMenu()]" in html
    assert 'role="menu" aria-label="Message actions"' in html
    assert 'v-for="action in messageMenuActions"' in html


def test_selection_toolbar_is_one_shared_action_list() -> None:
    html = _html()
    assert "const selectionActions = computed(" in html
    assert '@click.capture="handleMessageRowClickCapture(msg, $event)"' in html
    assert 'class="selection-bar"' in html
    assert "[() => selectionMode.value, () => exitMessageSelection()]" in html
    assert 'v-for="action in selectionActions"' in html


def test_media_viewer_has_zoom_and_video_speed_on_both_inputs() -> None:
    html = _html()
    assert "const lightboxZoom = ref(1)" in html
    assert '@pointerdown="onLightboxPointerDown"' in html
    assert '@wheel.prevent="onLightboxWheel"' in html
    assert "const lightboxVideoRate = ref(1)" in html
    assert 'class="lightbox-speed-control"' in html
    assert "lightboxZoomIn" in html and "lightboxZoomOut" in html


def test_desktop_shortcuts_use_the_same_viewer_state() -> None:
    html = _html()
    for marker in (
        "const handleViewerShortcut",
        "focusChatListSearch",
        "focusChatSearchOrList",
        "switchChatByShortcut",
        "event.ctrlKey || event.metaKey",
    ):
        assert marker in html, marker


def test_archive_history_surfaces_stay_in_the_message_renderer() -> None:
    html = _html()
    # The parity pass must not hide the archive-only surfaces the viewer exists
    # for: deletions, edit versions, reaction history, transcripts and media.
    for marker in (
        "isDeletedFolded(msg)",
        "version_count",
        "messageVersions",
        "reaction",
        "transcript",
        "getMediaUrl(msg)",
    ):
        assert marker in html, marker
