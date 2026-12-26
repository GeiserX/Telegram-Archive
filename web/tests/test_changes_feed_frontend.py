"""The viewer's Changes feed: opened for one chat, and its reaction rows."""

import json
import unittest

from page import INDEX_HTML
from test_frontend_bootstrap import _run_setup_program

HTML = INDEX_HTML.read_text(encoding="utf-8")


_FEED_PRELUDE = """
const ref = (value) => ({ value })
const nextTick = (fn) => Promise.resolve().then(fn)
const URLS = []
const CALLS = []
// What the feed held when each request went out: the cards under the chip.
const FEED_AT_FETCH = []
const fetch = async (url) => {
    FEED_AT_FETCH.push({ cards: changesFeed.value.length, next: changesNextBefore.value })
    URLS.push(url)
    return { ok: true, status: 200, json: async () => ({ changes: [], next_cursor: null, next_before: null }) }
}
globalThis.HTMLElement = class {}
const document = { activeElement: null, addEventListener: () => {}, removeEventListener: () => {} }
const showChangesFeed = ref(false)
const changesFeed = ref([])
const changesChat = ref(null)
const changesNextBefore = ref(null)
const changesLoading = ref(false)
const changesLoadingOlder = ref(false)
const changesError = ref('')
const changesEmptyPages = ref(0)
const changesFilterOpen = ref(false)
let changesRequestSeq = 0
let changesTrigger = null
let changesReturnFocus = null
let changesReturnState = null
const changesSinceIso = () => null
const changesFeedPeriod = ref('7')
const changesSince = ref('7')
const changesKinds = ref({ deleted: true, edited: true, transcript: true, reaction: false })
const shownChangeCount = () => 0
const isAuthenticated = ref(true)
const loadMoreChangesIfInView = () => {}
const markChangesSeen = () => CALLS.push('seen')
const handleChangesKeydown = () => {}
const mainMenuButton = ref(null)
const selectedChat = ref({ ref: 'fakeRefGroupA0000001', title: 'Fixture Group' })
const selectedPaneTopic = ref(null)
const messagesContainer = ref(null)
const showInfoPanel = ref(true)
const changesTitle = ref({ focus: () => CALLS.push('focusTitle') })
const chatMenuOpen = ref(true)
const closeInfoPanel = () => { showInfoPanel.value = false; CALLS.push('closeInfo') }
const getChatName = (chat) => chat.title
const infoPanelToggleBtn = ref(null)
const chatMenuButton = ref(null)
const setupMessagesScrollObserver = () => {}
// A focusable stand-in for a button, connected to the page or not.
const fakeButton = (name, isConnected = true) => Object.assign(new HTMLElement(), {
    isConnected,
    focus: () => CALLS.push(`focus:${name}`),
})
const settle = () => new Promise(r => setTimeout(r, 0))
"""


class TestViewerOpensTheFeedForOneChat(unittest.TestCase):
    def _run(self, epilogue: str) -> dict:
        return _run_setup_program(
            HTML,
            (
                "const fetchChanges = async (before) =>",
                "let changesFeedChatRef = null",
                "const setChangesChat = (chat) =>",
                "const openChangesFeed = (fromMenu = false, chat = null, returnFocus = null) =>",
                "const closeChangesFeed = (restoreFocus = true) =>",
                "const openChangesFeedForChat = (from) =>",
                "const widenChangesFeed = () =>",
            ),
            _FEED_PRELUDE,
            epilogue,
        )

    def test_the_menu_opens_it_narrowed_and_the_chip_widens_it(self) -> None:
        out = self._run(
            """(async () => {
    openChangesFeedForChat('menu')
    await new Promise(r => setTimeout(r, 0))
    const opened = { url: URLS[0], chat: changesChat.value, menu: chatMenuOpen.value, calls: CALLS.splice(0) }
    widenChangesFeed()
    await new Promise(r => setTimeout(r, 0))
    const widened = { url: URLS[1], chat: changesChat.value, calls: CALLS.splice(0) }
    console.log(JSON.stringify({ opened, widened }))
})();"""
        )
        self.assertIn("chat_ref=fakeRefGroupA0000001", out["opened"]["url"])
        self.assertEqual(out["opened"]["chat"], {"ref": "fakeRefGroupA0000001", "title": "Fixture Group"})
        self.assertFalse(out["opened"]["menu"])
        # One chat's newest entry says nothing about the others: nothing is marked seen.
        self.assertNotIn("seen", out["opened"]["calls"])
        self.assertNotIn("chat_ref", out["widened"]["url"])
        self.assertIsNone(out["widened"]["chat"])
        self.assertIn("seen", out["widened"]["calls"])
        self.assertIn("focusTitle", out["widened"]["calls"])

    def test_the_info_panel_closes_and_the_sidebar_button_shows_every_chat(self) -> None:
        out = self._run(
            """(async () => {
    openChangesFeedForChat('info')
    await new Promise(r => setTimeout(r, 0))
    const info = { url: URLS[0], panel: showInfoPanel.value, calls: CALLS.splice(0) }
    openChangesFeed({ type: 'click' })
    await new Promise(r => setTimeout(r, 0))
    console.log(JSON.stringify({ info, sidebar: { url: URLS[1], chat: changesChat.value } }))
})();"""
        )
        self.assertIn("chat_ref=fakeRefGroupA0000001", out["info"]["url"])
        self.assertFalse(out["info"]["panel"])
        self.assertIn("closeInfo", out["info"]["calls"])
        # The sidebar button passes its click event, which is no chat.
        self.assertNotIn("chat_ref", out["sidebar"]["url"])
        self.assertIsNone(out["sidebar"]["chat"])

    def test_another_chat_s_cards_never_sit_under_the_chip_while_it_loads(self) -> None:
        """The kind filter never looks at the chat, so stale cards would show until the answer."""
        out = self._run(
            """(async () => {
    const card = { kind: 'deleted', chat: { ref: 'fakeRefOtherChat0001' }, message_id: 1 }
    // The feed of every chat is loaded; the chat menu narrows it.
    changesFeed.value = [card]
    changesNextBefore.value = '2026-01-01T00:00:00'
    openChangesFeedForChat('menu')
    await settle()
    // Closed and opened again for the same chat, its cards stay while it reloads.
    changesFeed.value = [card]
    closeChangesFeed(false)
    openChangesFeedForChat('menu')
    await settle()
    // The chip's cross widens it back to every chat.
    widenChangesFeed()
    await settle()
    // Narrowed again, closed, then the sidebar button opens every chat.
    openChangesFeedForChat('info')
    await settle()
    changesFeed.value = [card]
    closeChangesFeed(false)
    openChangesFeed({ type: 'click' })
    await settle()
    console.log(JSON.stringify(FEED_AT_FETCH))
})();"""
        )
        self.assertEqual(
            [(at["cards"], at["next"]) for at in out],
            [(0, None), (1, None), (0, None), (0, None), (0, None)],
        )

    def _close_focus(self, opened_from: str, *, connected_trigger: bool = False) -> list[str]:
        out = self._run(
            f"""(async () => {{
    mainMenuButton.value = fakeButton('main menu')
    chatMenuButton.value = fakeButton('chat menu')
    infoPanelToggleBtn.value = fakeButton('info button')
    document.activeElement = fakeButton('trigger', {str(connected_trigger).lower()})
    openChangesFeedForChat('{opened_from}')
    await settle()
    CALLS.splice(0)
    closeChangesFeed()
    await settle()
    console.log(JSON.stringify(CALLS.filter(c => c.startsWith('focus:'))))
}})();"""
        )
        return out

    def test_closing_the_chat_s_feed_puts_focus_back_on_the_button_that_opened_it(self) -> None:
        # The menu's item and the info panel are gone once the feed opens, so
        # focus goes to the button that shows them again, not the main menu.
        self.assertEqual(self._close_focus("menu"), ["focus:chat menu"])
        self.assertEqual(self._close_focus("info"), ["focus:info button"])
        # An element that opened it and is still on the page takes it first.
        self.assertEqual(self._close_focus("menu", connected_trigger=True), ["focus:trigger"])


class TestViewerTemplate(unittest.TestCase):
    def test_the_chat_menu_entry_sits_under_edited_messages(self) -> None:
        start = HTML.index('<div v-if="chatMenuOpen" role="group" :aria-label="t(\'More actions\')"')
        menu = HTML[start : HTML.index("toggleExpandAllTranscripts", start)]
        self.assertIn("{{ t('What changed in this chat') }}", menu)
        self.assertLess(menu.index("openEditedOnly"), menu.index("openChangesFeedForChat('menu')"))
        self.assertLess(menu.index("openChangesFeedForChat('menu')"), menu.index("exportChat()"))

    def test_the_chat_menu_button_is_where_focus_returns(self) -> None:
        start = HTML.index('<button ref="chatMenuButton" type="button" @click="chatMenuOpen = !chatMenuOpen"')
        self.assertLess(start, HTML.index("openChangesFeedForChat('menu')"))

    def test_the_info_panel_row_opens_the_feed_and_the_counts_keep_their_modes(self) -> None:
        # A deliberate choice, written down in the viewer docs: the counts open
        # the chat's own Deleted only and Edited only modes, which show each
        # message in the chat around it; the feed has its own row.
        start = HTML.index('<h4 id="info-archive-title"')
        section = HTML[start : HTML.index("</section>", start)]
        self.assertIn("@click=\"openChangesFeedForChat('info')\"", section)
        self.assertIn('@click="openDeletedOnlyFromInfo"', section)
        self.assertIn('@click="openEditedOnlyFromInfo"', section)

    def test_the_feed_shows_the_chat_as_a_chip_that_widens_it(self) -> None:
        start = HTML.index('<div v-if="changesChat" class="deleted-filter-bar"')
        bar = HTML[start : HTML.index("</div>", start)]
        self.assertIn('@click="widenChangesFeed"', bar)
        self.assertIn('aria-pressed="true"', bar)
        self.assertIn("{{ changesChat.title }}", bar)
        self.assertIn("t('Nothing changed in this chat {period}', { period: t(period.words) })", HTML)


_PRELUDE = r"""
const ref = (value) => ({ value })
const computed = (fn) => ({ get value() { return fn() } })
const nextTick = (fn) => Promise.resolve().then(fn)
const STORE = {}
const localStorage = {
    getItem: (key) => (key in STORE ? STORE[key] : null),
    setItem: (key, value) => { STORE[key] = String(value) },
}
const URLS = []
const fetch = async (url) => {
    URLS.push(url)
    return { ok: true, status: 200, json: async () => ({ changes: [], next_cursor: null, next_before: null }) }
}
globalThis.HTMLElement = class {}
const document = { activeElement: null, addEventListener: () => {}, removeEventListener: () => {} }
const showChangesFeed = ref(false)
const changesFeed = ref([])
const changesChat = ref(null)
const changesNextBefore = ref(null)
const changesLoading = ref(false)
const changesLoadingOlder = ref(false)
const changesError = ref('')
const changesEmptyPages = ref(0)
const changesFilterOpen = ref(false)
let changesRequestSeq = 0
let changesTrigger = null
let changesReturnFocus = null
let changesReturnState = null
const shownChangeCount = () => 0
const isAuthenticated = ref(true)
const loadMoreChangesIfInView = () => {}
const markChangesSeen = () => {}
const handleChangesKeydown = () => {}
const mainMenuButton = ref(null)
const selectedChat = ref({ ref: 'fakeRefGroupA0000001', title: 'Fixture Group' })
const selectedPaneTopic = ref(null)
const messagesContainer = ref(null)
const showInfoPanel = ref(false)
const changesTitle = ref({ focus: () => {} })
const chatMenuOpen = ref(false)
const closeInfoPanel = () => {}
const getChatName = (chat) => chat.title
const infoPanelToggleBtn = ref(null)
const chatMenuButton = ref(null)
const noDownload = ref(false)
const formatCount = (n) => String(n)
const formatReactionEmoji = (emoji) => emoji
const t = (key, params) => key.replace(/\{(\w+)\}/g, (match, name) => params && params[name] != null ? String(params[name]) : match)
const settle = () => new Promise(r => setTimeout(r, 0))
const sinceOf = (url) => new URLSearchParams(url.split('?')[1]).get('since')
const params = (url) => Object.fromEntries(new URLSearchParams(url.split('?')[1]))
"""


_DECLARATIONS = (
    "const CHANGE_PERIODS = [",
    "const readStored = (key, fallback) =>",
    "const storedPeriod = readStored(",
    "const changesFeedPeriod = ref(",
    "const changesSince = ref(",
    "const CHANGE_KIND_DEFAULTS = ",
    "const changesKinds = ref(",
    "const changesSinceIso = () =>",
    "const fetchChanges = async (before) =>",
    "let changesFeedChatRef = null",
    "const setChangesChat = (chat) =>",
    "const openChangesFeed = (fromMenu = false, chat = null, returnFocus = null) =>",
    "const openChangesFeedForChat = (from) =>",
    "const widenChangesFeed = () =>",
    "const toggleChangeKind = (kind) =>",
    "const setChangesPeriod = (value) =>",
    "const changeKindOptions = computed(",
    "const changesFilterActive = computed(",
    "const changeReactionText = (card) =>",
)


def _program(epilogue: str, stored: dict | None = None) -> object:
    prelude = _PRELUDE + f"Object.assign(STORE, {json.dumps(stored or {})})\n"
    return _run_setup_program(HTML, _DECLARATIONS, prelude, epilogue)


class TestTheReactionKind(unittest.TestCase):
    def test_it_is_unticked_until_the_reader_asks(self) -> None:
        out = _program(
            "console.log(JSON.stringify({ kinds: changesKinds.value, active: changesFilterActive.value,"
            " labels: changeKindOptions.value.map(k => k.label) }))"
        )
        self.assertEqual(out["kinds"], {"deleted": True, "edited": True, "transcript": True, "reaction": False})
        self.assertFalse(out["active"])
        self.assertEqual(out["labels"], ["Deleted", "Edited", "Transcripts", "Reactions taken back"])

    def test_a_saved_choice_is_kept_and_an_older_save_leaves_it_off(self) -> None:
        on = _program(
            "console.log(JSON.stringify([changesKinds.value, changesFilterActive.value]))",
            {"changesKinds": json.dumps({"deleted": True, "edited": False, "transcript": True, "reaction": True})},
        )
        self.assertEqual(on[0], {"deleted": True, "edited": False, "transcript": True, "reaction": True})
        self.assertTrue(on[1])
        older = _program(
            "console.log(JSON.stringify(changesKinds.value))",
            {"changesKinds": json.dumps({"deleted": True, "edited": True, "transcript": False})},
        )
        self.assertEqual(older, {"deleted": True, "edited": True, "transcript": False, "reaction": False})

    def test_ticking_it_asks_the_server_for_them_and_remembers(self) -> None:
        out = _program(
            """(async () => {
    openChangesFeed({ type: 'click' })
    await settle()
    toggleChangeKind('reaction')
    await settle()
    toggleChangeKind('deleted')
    await settle()
    console.log(JSON.stringify({ urls: URLS.map(params), saved: JSON.parse(STORE.changesKinds) }))
})();"""
        )
        self.assertNotIn("reactions", out["urls"][0])
        self.assertEqual(out["urls"][1].get("reactions"), "true")
        # Another kind is filtered on the page: no new request.
        self.assertEqual(len(out["urls"]), 2)
        self.assertTrue(out["saved"]["reaction"])

    def test_the_chip_says_how_many_went_and_of_how_many(self) -> None:
        out = _program(
            "console.log(JSON.stringify([changeReactionText({ count: 2, countBefore: 7 }),"
            " changeReactionText({ count: 1, countBefore: 1 })]))"
        )
        self.assertEqual(out, ["2 of 7", "1"])


class TestOneChatsPeriod(unittest.TestCase):
    def test_a_chats_feed_opens_on_all_time_whatever_the_feed_remembers(self) -> None:
        out = _program(
            """(async () => {
    openChangesFeedForChat('menu')
    await settle()
    console.log(JSON.stringify({ since: changesSince.value, url: params(URLS[0]) }))
})();""",
            {"changesPeriod": "1"},
        )
        self.assertEqual(out["since"], "")
        self.assertNotIn("since", out["url"])
        self.assertEqual(out["url"]["chat_ref"], "fakeRefGroupA0000001")

    def test_a_period_picked_in_a_chats_feed_is_not_remembered(self) -> None:
        out = _program(
            """(async () => {
    openChangesFeedForChat('menu')
    await settle()
    setChangesPeriod('30')
    await settle()
    const inChat = { since: changesSince.value, stored: STORE.changesPeriod ?? null, hasSince: sinceOf(URLS[1]) !== null }
    widenChangesFeed()
    await settle()
    const widened = { since: changesSince.value, stored: STORE.changesPeriod ?? null }
    // Opened again for the chat: All time again, not the 30 days picked before.
    openChangesFeedForChat('menu')
    await settle()
    console.log(JSON.stringify({ inChat, widened, reopened: changesSince.value }))
})();""",
            {"changesPeriod": "1"},
        )
        self.assertEqual(out["inChat"], {"since": "30", "stored": "1", "hasSince": True})
        self.assertEqual(out["widened"], {"since": "1", "stored": "1"})
        self.assertEqual(out["reopened"], "")

    def test_the_feed_of_every_chat_still_remembers_its_period(self) -> None:
        out = _program(
            """(async () => {
    openChangesFeed({ type: 'click' })
    await settle()
    const opened = changesSince.value
    setChangesPeriod('30')
    await settle()
    openChangesFeedForChat('menu')
    await settle()
    widenChangesFeed()
    await settle()
    console.log(JSON.stringify({ opened, stored: STORE.changesPeriod, back: changesSince.value }))
})();""",
            {"changesPeriod": "1"},
        )
        self.assertEqual(out, {"opened": "1", "stored": "30", "back": "30"})
