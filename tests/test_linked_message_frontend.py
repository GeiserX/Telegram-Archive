"""A shared message link (/?chat=<ref>&msg=<id>) and the jump it ends in.

The link opens after the first session check or a sign-in, beside the sidebar
load, never behind a lock on the whole app. Every jump (a link, a reply quote, a
search hit, the gallery) outlines its target the same way, and the outline lives
in reactive state, so it survives Vue drawing the message again.

These tests EXECUTE the template's own code under node. The template tests
compile the shipped markup with the vendored Vue and mount it on a small
in-memory renderer, so "the form stays mounted" is checked on real vnodes.
"""

import json
import re
import unittest
from pathlib import Path

from test_frontend_bootstrap import (
    INDEX_HTML,
    NODE,
    _producer_prelude,
    _run_setup_program,
    _setup_function,
    _setup_slice,
)

VUE = (
    Path(__file__).resolve().parents[1] / "telegram_archive" / "web" / "static" / "vendor" / "vue-3.5.41.global.prod.js"
)

# The vendored Vue on a renderer whose nodes are plain objects. Each node keeps
# its props, so a test reads the class Vue computed. REMOVED lists every node
# Vue took out of the tree.
_VUE_RUNTIME = f"""
const vm = require('node:vm')
const fs = require('node:fs')
vm.runInThisContext(fs.readFileSync({json.dumps(str(VUE))}, 'utf8'))
const REMOVED = []
const node = (tag, text = '') => ({{ tag, text, props: {{}}, children: [], parent: null }})
const detach = (child) => {{
    if (!child.parent) return
    const list = child.parent.children
    list.splice(list.indexOf(child), 1)
    child.parent = null
}}
const renderer = Vue.createRenderer({{
    createElement: (tag) => node(tag),
    createText: (text) => node('#text', text),
    createComment: (text) => node('#comment', text),
    setText: (n, text) => {{ n.text = text }},
    setElementText: (n, text) => {{ n.children = []; n.text = text }},
    insert: (child, parent, anchor) => {{
        detach(child)
        const at = anchor ? parent.children.indexOf(anchor) : -1
        if (at === -1) parent.children.push(child)
        else parent.children.splice(at, 0, child)
        child.parent = parent
    }},
    remove: (child) => {{ REMOVED.push(child); detach(child) }},
    parentNode: (n) => n.parent,
    nextSibling: (n) => {{
        if (!n.parent) return null
        const list = n.parent.children
        return list[list.indexOf(n) + 1] || null
    }},
    patchProp: (el, key, prev, next) => {{ el.props[key] = next }},
}})
// The browser build decodes entities through the DOM; the snippets hold none.
const compile = (template) => Vue.compile(template, {{ decodeEntities: (s) => s }})
const walk = (n, out = []) => {{ out.push(n); for (const c of n.children) walk(c, out); return out }}
const mount = (template, setup) => {{
    const root = node('#root')
    renderer.createApp({{ setup, render: compile(template) }}).mount(root)
    return root
}}
"""


# The open behind every notification, search hit and link. It takes the link's
# guard since the link stops when the reader leaves.
_ONT_DECLARATION = next(
    d
    for d in (
        "const openNotificationTarget = async (chatRef, messageId, { jump = null, guard = null, hold = false } = {}) =>",
        "const openNotificationTarget = async (chatRef, messageId, externalGuard = null, "
        "{ guardWindow = false, pickView = null, onViewShown = null } = {}) =>",
        "const openNotificationTarget = async (chatRef, messageId, externalGuard = null, "
        "{ guardWindow = false, pickView = null } = {}) =>",
        "const openNotificationTarget = async (chatRef, messageId, externalGuard = null, { guardWindow = false } = {}) =>",
        "const openNotificationTarget = async (chatRef, messageId, externalGuard = null) =>",
        "const openNotificationTarget = async (chatRef, messageId) =>",
    )
    if d in INDEX_HTML.read_text(encoding="utf-8")
)


def _first(html: str, *declarations: str) -> str:
    """The first declaration the template has: the newest signature first."""
    return next(d for d in declarations if d in html)


_SCROLL_DECLARATION = (
    "const scrollToMessage = (msgId, instant = false, hold = false) =>",
    "const scrollToMessage = (msgId, instant = false) =>",
)
_GO_TO_HIT_DECLARATION = (
    "const goToSearchResult = async (index, ticket = null) =>",
    "const goToSearchResult = async (index) =>",
)
_SEARCH_RESULT_DECLARATION = (
    "const openMessageSearchResult = async (row, externalGuard = null, ticket = null) =>",
    "const openMessageSearchResult = async (row, externalGuard = null) =>",
)
_WINDOW_DECLARATION = (
    "const loadMessagesAroundId = async (messageId, externalGuard = null, instant = false, hold = false) =>",
    "const loadMessagesAroundId = async (messageId, externalGuard = null, instant = false) =>",
)


def _optional(html: str, declaration: str, fallback: str) -> str:
    """The declaration when the template has it, else a stand-in.

    The stand-in lets the same test run on an older template and fail on its
    assertion, not on a missing name.
    """
    return _setup_slice(html, declaration) if declaration in html else fallback


# A tab's session storage. It survives a reload of the page.
_SESSION_STORAGE = """
const STORE = {}
const sessionStorage = {
    getItem: (key) => STORE[key] ?? null,
    setItem: (key, value) => { STORE[key] = String(value) },
    removeItem: (key) => { delete STORE[key] },
}
"""


def _link_state(html: str) -> str:
    """The page's link state: the held-link record, the page-load step that
    fills it, and the link in flight. ``reload(url)`` starts a new page on the
    history entry at ``url``, with the same session storage, and the page-load
    step runs again.
    """
    if "const takeLinkFromUrl = () =>" in html:
        parts = [
            _setup_slice(html, "const heldLinkKey = "),
            _setup_slice(html, "const holdLink = (link) =>"),
            _setup_function(html, "const takeLinkFromUrl = () =>"),
            _optional(html, "let pendingLink = null", ""),
        ]
    else:
        # An older template read the link from the address bar each time.
        parts = [
            "let heldLink = null",
            "const takeLinkFromUrl = () => {}",
            _setup_slice(html, "const dropLinkParams = (...names) =>"),
        ]
    reload = "const reload = (url) => { location = new URL(url); heldLink = null; takeLinkFromUrl() }"
    return "\n".join((_SESSION_STORAGE, *parts, reload))


def _opening_tag(html: str, marker: str) -> str:
    """The opening ``<div ...>`` tag that contains ``marker``."""
    at = html.index(marker)
    start = html.rindex("<div", 0, at)
    return html[start : html.index(">", at) + 1]


def _directive(tag: str) -> str:
    match = re.search(r'\b(v-if|v-else-if)="([^"]*)"', tag)
    if match:
        return f'{match.group(1)}="{match.group(2)}"'
    assert re.search(r"\bv-else\b", tag), tag
    return "v-else"


@unittest.skipUnless(NODE, "node is required to execute the template")
class TestTheSignInFormStaysMounted(unittest.TestCase):
    """A sign-in attempt keeps the form. Only the first session check shows the loading screen."""

    @classmethod
    def setUpClass(cls) -> None:
        cls.html = INDEX_HTML.read_text(encoding="utf-8")

    def _gate(self) -> str:
        # The three screens of #app, with their real conditions and nothing inside.
        app = self.html[self.html.index('<div id="app"') :]
        tags = {
            "loading": app[app.index("<div", 1) : app.index(">", app.index("<div", 1)) + 1],
            "login": _opening_tag(app, 'class="login-page'),
            "main": app[app.index("<div", app.index("<!-- Main App -->")) :].split(">", 1)[0] + ">",
        }
        return "<div>" + "".join(f'<div {_directive(tag)} id="{name}"></div>' for name, tag in tags.items()) + "</div>"

    def test_a_wrong_password_keeps_the_same_form_on_screen(self) -> None:
        program = (
            _VUE_RUNTIME
            + """
const { ref } = Vue
const isAuthenticated = ref(false)
const loadingAuth = ref(true)
const checkingSession = ref(true)
const openingLink = ref(false)
const loginMode = ref('password')
const loginForm = ref({ username: 'reader', password: 'wrong' })
const tokenInput = ref('')
const loginError = ref('')
const userRole = ref('')
const currentUsername = ref('')
const noDownload = ref(false)
const openInitialView = async () => {}
const initNotifications = async () => {}
let answer
const fetch = () => new Promise((resolve) => { answer = resolve })
"""
            + _setup_function(self.html, "const startSession = (data, role) =>")
            + "\n"
            + _setup_slice(self.html, "const performLogin = async () =>")
            + f"""
const root = mount({json.dumps(self._gate())}, () => ({{ isAuthenticated, loadingAuth, checkingSession, openingLink }}))
const shown = () => walk(root).filter((n) => n.props.id).map((n) => n.props.id)
const findLogin = () => walk(root).find((n) => n.props.id === 'login')
const seen = {{}}
;(async () => {{
    seen.checking = shown()
    // The first session check ends: no session.
    loadingAuth.value = false
    checkingSession.value = false
    await Vue.nextTick()
    seen.signedOut = shown()
    const form = findLogin()
    const attempt = performLogin()
    await Vue.nextTick()
    seen.during = shown()
    seen.sameFormDuring = findLogin() === form
    answer({{ ok: false, status: 401 }})
    await attempt
    await Vue.nextTick()
    seen.after = shown()
    seen.sameFormAfter = findLogin() === form
    seen.formRemoved = REMOVED.includes(form)
    seen.error = loginError.value
    console.log(JSON.stringify(seen))
}})()
"""
        )
        out = _run_setup_program(self.html, (), program, "")
        self.assertEqual(out["checking"], ["loading"])
        self.assertEqual(out["signedOut"], ["login"])
        self.assertEqual(out["during"], ["login"])
        self.assertEqual(out["after"], ["login"])
        self.assertTrue(out["sameFormDuring"])
        self.assertTrue(out["sameFormAfter"])
        self.assertFalse(out["formRemoved"])
        self.assertEqual(out["error"], "Invalid username or password")

    def test_a_successful_sign_in_opens_the_initial_view(self) -> None:
        out = _run_setup_program(
            self.html,
            ("const performLogin = async () =>",),
            _setup_function(self.html, "const startSession = (data, role) =>")
            + """
const ref = (value) => ({ value })
const isAuthenticated = ref(false)
const loadingAuth = ref(false)
const loginMode = ref('password')
const loginForm = ref({ username: 'reader', password: 'right' })
const tokenInput = ref('')
const loginError = ref('')
const userRole = ref('')
const currentUsername = ref('')
const noDownload = ref(false)
const CALLS = []
const openInitialView = async () => { CALLS.push(['view', isAuthenticated.value]) }
const initNotifications = async () => { CALLS.push(['notifications']) }
const fetch = async () => ({ ok: true, json: async () => ({ success: true, role: 'viewer' }) })
""",
            "performLogin().then(() => console.log(JSON.stringify(CALLS)))",
        )
        self.assertEqual(out, [["view", True], ["notifications"]])


# What openInitialView and the link entry close over. EVENTS records the order.
_INITIAL_VIEW_PRELUDE = r"""
const print = console.log
console.log = () => {}
let location = new URL('https://archive.example/?chat=target&msg=42&keep=1')
const history = { state: { tab: 1 }, replaceState(state, _, url) { this.state = state; location = new URL(url) } }
const EVENTS = []
const TOASTS = []
const showToast = (message) => { TOASTS.push(message) }
const t = (key, params) => key.replace(/\{(\w+)\}/g, (match, name) => params && params[name] != null ? String(params[name]) : match)
const selectedChat = { value: null }
const currentNav = { value: { type: 'chatList' } }
const later = (name) => new Promise((resolve) => setTimeout(() => { EVENTS.push(name); resolve() }, 5))
const loadAccounts = () => later('accounts')
const loadTranscriptionState = () => later('transcription')
const loadStats = () => later('stats')
let CHATS_LOAD = async () => {}
const loadChats = async () => { EVENTS.push('chats'); await CHATS_LOAD() }
let FOLDERS_LOAD = async () => {}
const loadFolders = async () => { EVENTS.push('folders'); await FOLDERS_LOAD() }
const loadArchivedCount = async () => { EVENTS.push('archived') }
const checkNewChanges = () => { EVENTS.push('changes') }
const setupInfiniteScroll = () => { EVENTS.push('scroll') }
let TARGET = async () => true
const openNotificationTarget = (ref, id) => { EVENTS.push(['target', ref, id]); return TARGET(ref, id) }
let PROBE = async () => ({ ok: true, json: async () => [] })
const fetch = (url) => { EVENTS.push(['probe', url]); return PROBE(url) }
// What an older template's link closed over.
let appGuardSuppressed = false
const syncAppGuard = () => {}
// The reader changes no view here: every jump stays current.
const startViewJump = () => ({ current: () => true, pick: (open) => open() })
"""

# An older template reads the link from these instead.
_LEGACY_LINK_STATE = """
const linkParams = location.searchParams
const openingLink = { value: Boolean(linkParams.get('chat')) }
"""


@unittest.skipUnless(NODE, "node is required to execute the helpers")
class TestTheLinkOpensBesideTheSidebar(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        cls.html = INDEX_HTML.read_text(encoding="utf-8")

    def _run(self, setup: str, drive: str) -> dict:
        declarations = [
            decl
            for decl in (
                "const linkedMessageMissing = async (chatRef, messageId) =>",
                "const openLinkedMessage = async () =>",
            )
            if decl in self.html
        ]
        legacy = "" if "const openLinkedMessage" in self.html else _LEGACY_LINK_STATE
        prelude = "\n".join(
            (
                _INITIAL_VIEW_PRELUDE,
                setup,
                _link_state(self.html),
                # The page loads.
                "takeLinkFromUrl()",
                legacy,
                _setup_function(self.html, "const openInitialView = async () =>"),
            )
        )
        epilogue = (
            "(async () => {\n"
            + drive
            + "\nprint(JSON.stringify({ events: EVENTS, toasts: TOASTS, url: location.search, held: heldLink }))\n"
            + "})().catch((e) => { console.error(e); process.exit(1) })"
        )
        return _run_setup_program(self.html, tuple(declarations), prelude, epilogue)

    def test_the_page_takes_the_link_out_of_the_url_as_it_loads(self) -> None:
        # No history entry holds the link after the page loaded, so a Back
        # guard, Back, Forward or a reload cannot bring it back. The rest of
        # the URL and the entry's state stay.
        out = self._run("", "EVENTS.push(['state', history.state])")
        self.assertEqual(out["url"], "?keep=1")
        self.assertEqual(out["held"], {"chat": "target", "msg": "42"})
        self.assertEqual(out["events"], [["state", {"tab": 1}]])

    def test_a_stalled_link_does_not_hold_the_sidebar(self) -> None:
        out = self._run(
            "TARGET = () => new Promise(() => {})  // the message window never answers",
            "openInitialView(); await new Promise((r) => setTimeout(r, 50))",
        )
        names = [e if isinstance(e, str) else e[0] for e in out["events"]]
        for name in ("chats", "folders", "changes", "scroll"):
            self.assertIn(name, names)

    def test_a_stalled_sidebar_does_not_hold_the_link(self) -> None:
        out = self._run(
            "CHATS_LOAD = () => new Promise(() => {})  // the chat list never answers",
            "openInitialView(); await new Promise((r) => setTimeout(r, 50))",
        )
        self.assertIn(["target", "target", 42], out["events"])
        self.assertEqual(out["url"], "?keep=1")

    def test_viewer_settings_load_before_the_link_and_the_sidebar(self) -> None:
        out = self._run("", "await openInitialView()")
        names = [e if isinstance(e, str) else e[0] for e in out["events"]]
        first_view = min(names.index("target"), names.index("chats"))
        for name in ("accounts", "transcription", "stats"):
            self.assertLess(names.index(name), first_view, names)

    def test_an_opened_link_drops_its_record_and_keeps_the_rest_of_the_url(self) -> None:
        out = self._run("", "await openInitialView()")
        self.assertIn(["target", "target", 42], out["events"])
        self.assertEqual(out["url"], "?keep=1")
        self.assertIsNone(out["held"])
        self.assertEqual(out["toasts"], [])

    def test_a_malformed_message_id_opens_the_chat_at_its_newest_page(self) -> None:
        for raw in ("abc", "0", "-3", "1e3"):
            with self.subTest(msg=raw):
                out = self._run(
                    f"location = new URL('https://archive.example/?chat=target&msg={raw}&keep=1')",
                    "await openInitialView()",
                )
                self.assertIn(["target", "target", None], out["events"])
                self.assertEqual(out["url"], "?keep=1")
                self.assertIsNone(out["held"])

    def test_a_malformed_id_is_dropped_even_when_the_chat_fails_to_open(self) -> None:
        out = self._run(
            "location = new URL('https://archive.example/?chat=target&msg=abc')\nTARGET = async () => false",
            "await openInitialView()",
        )
        self.assertEqual(out["held"], {"chat": "target", "msg": None})

    def test_a_message_the_archive_lacks_says_so_once_and_cleans_the_url(self) -> None:
        # Past the newest message the archive answers an empty page. A gap in the
        # ids answers the next message instead.
        cases = {"past the newest message": "[]", "inside a gap": "[{ id: 43 }]"}
        for name, rows in cases.items():
            with self.subTest(name):
                out = self._run(
                    "TARGET = async (ref) => { selectedChat.value = { ref }; return false }\n"
                    + f"PROBE = async () => ({{ ok: true, json: async () => {rows} }})",
                    "await openInitialView()",
                )
                self.assertEqual(out["toasts"], ["Linked message unavailable"])
                self.assertEqual(out["url"], "?keep=1")
                self.assertIsNone(out["held"])
                probes = [e for e in out["events"] if isinstance(e, list) and e[0] == "probe"]
                self.assertEqual(probes, [["probe", "/api/chats/target/messages?after_id=41&limit=1"]])

    def test_a_failure_on_the_way_keeps_the_link_for_a_refresh(self) -> None:
        cases = {
            "server error": "PROBE = async () => ({ ok: false, status: 502 })",
            "network error": "PROBE = async () => { throw new TypeError('offline') }",
            "message is there": "PROBE = async () => ({ ok: true, json: async () => [{ id: 42 }] })",
        }
        for name, probe in cases.items():
            with self.subTest(name):
                out = self._run(
                    "TARGET = async (ref) => { selectedChat.value = { ref }; return false }\n" + probe,
                    "await openInitialView()",
                )
                self.assertEqual(out["held"], {"chat": "target", "msg": "42"})
                self.assertEqual(out["toasts"], [])

    def test_a_chat_that_is_not_visible_keeps_the_link(self) -> None:
        out = self._run("TARGET = async () => false", "await openInitialView()")
        self.assertEqual(out["held"], {"chat": "target", "msg": "42"})
        self.assertFalse([e for e in out["events"] if isinstance(e, list) and e[0] == "probe"])

    def test_no_link_opens_nothing(self) -> None:
        out = self._run(
            "location = new URL('https://archive.example/?keep=1')",
            "await openInitialView()",
        )
        self.assertFalse([e for e in out["events"] if isinstance(e, list)])
        self.assertIn("chats", out["events"])
        self.assertIsNone(out["held"])


@unittest.skipUnless(NODE, "node is required to execute the helpers")
class TestOneOutlineForEveryJump(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        cls.html = INDEX_HTML.read_text(encoding="utf-8")

    def _jump_state(self, ref_impl: str) -> str:
        return (
            f"const ref = {ref_impl}\n"
            + _optional(self.html, "const JUMP_OUTLINE_MS = ", "")
            + "\n"
            + _optional(self.html, "const jumpTarget = ref(null)", "const jumpTarget = ref(null)")
            + "\n"
            + _optional(self.html, "const markJumpTarget = (msgId) =>", "const markJumpTarget = () => {}")
            + "\n"
            + _optional(self.html, "const isJumpTarget = (msgId) =>", "const isJumpTarget = () => false")
            + "\n"
        )

    def test_a_reply_jump_to_an_album_member_outlines_and_centers_that_picture(self) -> None:
        """Not only a cold link: a reply quote, a search hit and the gallery take the same path."""
        prelude = """
const selectedChat = { value: { id: 7, ref: 'r7' } }
const openingLink = { value: false }
const sortedMessages = { value: [{ id: 11 }, { id: 12 }] }
const openDeletedMessages = { value: {} }
const isDeletedFolded = () => false
const deletedKey = () => ''
const SCROLLED = []
const picture = { name: 'picture 12', scrollIntoView: (o) => SCROLLED.push(['picture', o.block]) }
const row = {
    name: 'row 11',
    dataset: { msgId: '11' },
    querySelector: (selector) => (selector === '[data-album-message-id="12"]' ? picture : null),
    scrollIntoView: (o) => SCROLLED.push(['row', o.block]),
    classList: { add: () => {}, remove: () => {} },
    offsetWidth: 0,
}
const findMessageElement = () => row
const nextTick = (fn) => Promise.resolve().then(fn)
const window = { matchMedia: () => ({ matches: true }) }
let viewEpoch = 0
""" + self._jump_state("(value) => ({ value })")
        out = _run_setup_program(
            self.html,
            ("const scrollToMessage = (msgId, instant = false, hold = false) =>",),
            prelude,
            """scrollToMessage(12).then((found) => {
    console.log(JSON.stringify({ found, scrolled: SCROLLED, marked: [isJumpTarget(11), isJumpTarget(12)] }))
    process.exit(0)
})""",
        )
        self.assertEqual(out, {"found": True, "scrolled": [["picture", "center"]], "marked": [False, True]})

    def test_the_outline_ends_and_belongs_to_one_chat(self) -> None:
        out = _run_setup_program(
            self.html,
            (),
            "const selectedChat = { value: { ref: 'r7' } }\n"
            + "const TIMERS = []\nconst setTimeout = (fn, ms) => { TIMERS.push([fn, ms]); return TIMERS.length }\n"
            + "const clearTimeout = () => {}\n"
            + self._jump_state("(value) => ({ value })"),
            """markJumpTarget(5)
const seen = { marked: isJumpTarget(5), other: isJumpTarget(6) }
selectedChat.value = { ref: 'r8' }
seen.otherChat = isJumpTarget(5)
selectedChat.value = { ref: 'r7' }
TIMERS.at(-1)[0]()
seen.afterTimer = isJumpTarget(5)
seen.ms = TIMERS.at(-1)[1]
console.log(JSON.stringify(seen))""",
        )
        self.assertEqual(out, {"marked": True, "other": False, "otherChat": False, "afterTimer": False, "ms": 5000})

    def test_the_outline_survives_an_album_picture_that_fails_to_load(self) -> None:
        """A failing picture swaps its button for the missing placeholder; the outline follows."""
        start = self.html.index('<template v-for="albumMsg in getAlbumForMessage(msg)"')
        end = self.html.index("</template>", start) + len("</template>")
        block = self.html[start:end]
        self.assertNotIn("<template", block[1:])
        program = (
            _VUE_RUNTIME
            + "const selectedChat = Vue.ref({ ref: 'r7' })\n"
            + self._jump_state("Vue.ref")
            + """
const album = [
    { id: 11, media: { type: 'photo', file_path: 'a.jpg' } },
    { id: 12, media: { type: 'photo', file_path: 'b.jpg' } },
]
const broken = Vue.reactive({})
const ctx = {
    msg: album[0],
    getAlbumForMessage: () => album,
    mediaUnavailable: (m) => Boolean(broken[m.id]),
    mediaMissingReason: () => 'missing',
    mediaMissingWords: () => 'Not downloaded',
    MISSING_GLYPHS: { missing: [] },
    getMediaUrl: (m) => `/media/${m.id}`,
    handleImageError: () => {},
    videoStillFailed: () => false,
    videoStillUrl: () => '',
    failVideoStill: () => {},
    openMedia: () => {},
    isJumpTarget,
    t: key => key,
}
"""
            + f"const root = mount({json.dumps('<div>' + block + '</div>')}, () => ctx)\n"
            + """
const item = (id) => walk(root).find((n) => String(n.props['data-album-message-id']) === String(id))
const describe = (id) => ({ tag: item(id).tag, cls: String(item(id).props.class || '') })
;(async () => {
    markJumpTarget(12)
    await Vue.nextTick()
    const before = describe(12)
    broken[12] = true
    await Vue.nextTick()
    const after = describe(12)
    console.log(JSON.stringify({ before, after, neighbour: describe(11) }))
    process.exit(0)
})()
"""
        )
        out = _run_setup_program(self.html, (), program, "")
        self.assertEqual(out["before"]["tag"], "button")
        self.assertIn("jump-target", out["before"]["cls"].split())
        self.assertEqual(out["after"]["tag"], "div")
        self.assertIn("album-missing", out["after"]["cls"].split())
        self.assertIn("jump-target", out["after"]["cls"].split())
        self.assertNotIn("jump-target", out["neighbour"]["cls"].split())

    def test_a_row_outlines_its_bubble_unless_its_album_holds_the_target(self) -> None:
        row = _opening_tag(self.html, 'class="message-row flex items-end"')
        service = _opening_tag(self.html, ':data-msg-id="msg.id" class="flex justify-center my-2"')
        self.assertIn("isJumpTarget(msg.id) && !isFirstInAlbum(msg, index) ? 'jump-target' : ''", row)
        self.assertIn("'jump-target': isJumpTarget(msg.id)", service)
        css = self.html[self.html.index(".jump-target > .message-bubble,") :]
        css = css[: css.index("}")]
        self.assertIn(".album-item.jump-target", css)
        self.assertIn("outline: 3px solid rgb(var(--tg-accent));", css)
        self.assertNotIn("message-flash", self.html)


@unittest.skipUnless(NODE, "node is required to execute the helpers")
class TestOnlyTheLinkSpeaksForTheLink(unittest.TestCase):
    """A gallery, date, Show in chat or audio jump never says "Linked message unavailable"."""

    @classmethod
    def setUpClass(cls) -> None:
        cls.html = INDEX_HTML.read_text(encoding="utf-8")

    def test_a_window_without_its_target_returns_false_quietly(self) -> None:
        prelude = (
            _producer_prelude(self.html).replace(
                "const showToast = () => {}", "const TOASTS = []\nconst showToast = (m) => { TOASTS.push(m) }"
            )
            + """
const t = (key, params) => key.replace(/\\{(\\w+)\\}/g, (match, name) => params && params[name] != null ? String(params[name]) : match)
const newestLoadedMessageId = () => 9
const setupMessagesScrollObserver = () => {}
const scrollToMessage = async () => false
const startMessageRefresh = () => {}
let messagesNewerObserver = null
const loadNewerSentinel = { value: null }
PANE_ROWS = [messageRow(4)]
"""
            + _setup_function(
                self.html,
                "const loadMessagesAroundId = async (messageId, externalGuard = null, instant = false, hold = false) =>",
            )
        )
        out = _run_setup_program(
            self.html,
            (
                "const messageIdKey = (msg) =>",
                "const upsertMessages = (incomingMessages, ",
                "const resetMessagePagination = () =>",
            ),
            prelude,
            "loadMessagesAroundId(5).then((found) => console.log(JSON.stringify({ found, toasts: TOASTS })))",
        )
        self.assertEqual(out, {"found": False, "toasts": []})

    def test_a_forum_jump_names_a_failure_and_stays_quiet_on_a_missing_message(self) -> None:
        prelude = r"""
const ref = (value) => ({ value })
const chats = ref([{ id: 2, ref: 'forumRef', is_forum: true }])
const resolveChatById = async (chatRef) => chats.value.find((c) => c.ref === chatRef) || null
const selectChat = async () => {}
const selectTopic = async () => {}
const loadMessagesAroundId = async () => true
const reloadViewAfterFailedJump = async () => {}
const startViewJump = () => ({ current: () => true, pick: (open) => open() })
const GENERAL_TOPIC_ID = 1
const topics = { value: [{ id: 1, title: 'General' }] }
const nextTick = async () => {}
const TOASTS = []
const showToast = (m) => { TOASTS.push(m) }
const t = (key, params) => key.replace(/\{(\w+)\}/g, (match, name) => params && params[name] != null ? String(params[name]) : match)
let ANSWER = null
const fetch = async () => ANSWER
"""
        out = _run_setup_program(
            self.html,
            (_ONT_DECLARATION,),
            prelude,
            """(async () => {
    const seen = {}
    ANSWER = { ok: false, status: 502, json: async () => ({ detail: 'busy' }) }
    seen.serverError = [await openNotificationTarget('forumRef', 9), TOASTS.splice(0)]
    ANSWER = { ok: true, json: async () => [{ id: 10 }] }
    seen.missing = [await openNotificationTarget('forumRef', 9), TOASTS.splice(0)]
    ANSWER = { ok: true, json: async () => [{ id: 9 }] }
    seen.found = [await openNotificationTarget('forumRef', 9), TOASTS.splice(0)]
    console.log(JSON.stringify(seen))
})()""",
        )
        self.assertEqual(out["serverError"], [False, ["Could not locate that topic"]])
        self.assertEqual(out["missing"], [False, []])
        self.assertEqual(out["found"], [True, []])


def _auth_check_on_mount(html: str) -> str:
    """The ``onMounted`` call that runs the first session check, as one statement."""
    call = html.index("onMounted(async () =>", html.index("// Auth check on mount"))
    return _setup_function(html[call:], "onMounted(async () =>") + ");"


# What the first session check closes over. SEEN records checkingSession at the
# moment the first view starts to load.
_AUTH_CHECK_PRELUDE = """
const print = console.log
console.log = () => {}
console.warn = () => {}
console.error = () => {}
const ref = (value) => ({ value })
let MOUNT = null
const onMounted = (fn) => { MOUNT = fn }
const navigator = {}
let notificationClickReady = false
let pendingNotificationClick = null
const openNotificationTarget = async () => {}
const authRequired = ref(false)
const oidcEnabled = ref(false)
const isAuthenticated = ref(false)
const userRole = ref('')
const currentUsername = ref('')
const noDownload = ref(false)
const loginError = ref('')
const authCheckFailed = ref(false)
const loadingAuth = ref(true)
const checkingSession = ref(true)
const window = { location: new URL('https://archive.example/?chat=target&msg=42'), addEventListener() {} }
const history = { replaceState() {} }
const signInWithLinkToken = async () => {}
const takeSessionEndedNotice = () => false
const onLinkTokenHashChange = async () => {}
const SEEN = []
let VIEW = async () => {}
const openInitialView = () => { SEEN.push(checkingSession.value); return VIEW() }
const initNotifications = async () => {}
const initWebSocket = () => {}
const flushPendingNotificationClick = async () => {}
const finishInitialization = () => {}
let AUTH = async () => ({ ok: true, json: async () => ({ authenticated: true }) })
const fetch = (url) => AUTH(url)
const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms))
"""


@unittest.skipUnless(NODE, "node is required to execute the session check")
class TestTheFirstSessionCheckEndsTheLoadingScreen(unittest.TestCase):
    """The loading screen belongs to the first /api/auth/check only, whatever it answers."""

    @classmethod
    def setUpClass(cls) -> None:
        cls.html = INDEX_HTML.read_text(encoding="utf-8")

    def _run(self, setup: str, drive: str) -> dict:
        program = _AUTH_CHECK_PRELUDE + setup + "\n" + _auth_check_on_mount(self.html) + "\n"
        epilogue = (
            "(async () => {\n"
            + drive
            + "\nprint(JSON.stringify({ checking: checkingSession.value, failed: authCheckFailed.value,"
            + " loading: loadingAuth.value, seen: SEEN }))\nprocess.exit(0)\n})()"
        )
        return _run_setup_program(self.html, (), program, epilogue)

    def test_a_failed_session_check_shows_the_sign_in_form(self) -> None:
        cases = {
            "server error": "AUTH = async () => ({ ok: false, status: 502 })",
            "network error": "AUTH = async () => { throw new TypeError('offline') }",
        }
        for name, setup in cases.items():
            with self.subTest(name):
                out = self._run(setup, "await MOUNT()")
                self.assertEqual(out, {"checking": False, "failed": True, "loading": False, "seen": []})

    def test_a_signed_in_boot_drops_the_loading_screen_before_the_first_view_loads(self) -> None:
        # The first view never finishes here: the app must be on screen anyway.
        out = self._run("VIEW = () => new Promise(() => {})", "MOUNT()\nawait sleep(20)")
        self.assertEqual(out["seen"], [False])
        self.assertFalse(out["checking"])

    def test_a_signed_out_answer_shows_the_form_without_loading_a_view(self) -> None:
        out = self._run(
            "AUTH = async () => ({ ok: true, json: async () => ({ authenticated: false, auth_required: true }) })",
            "await MOUNT()",
        )
        self.assertEqual(out, {"checking": False, "failed": False, "loading": False, "seen": []})


@unittest.skipUnless(NODE, "node is required to execute the helper")
class TestTheLinkRecordOutlivesThePage(unittest.TestCase):
    """A held link survives a reload and a single sign-on, which returns to the site root."""

    def test_the_record_carries_only_a_link_still_held(self) -> None:
        html = INDEX_HTML.read_text(encoding="utf-8")
        out = _run_setup_program(
            html,
            (),
            """
let location = new URL('https://archive.example/?chat=held&msg=7&keep=1#frag')
const history = { state: { tab: 1 }, replaceState(state, _, url) { this.state = state; location = new URL(url) } }
"""
            + _link_state(html)
            + """
const seen = {}
takeLinkFromUrl()
seen.loaded = [location.href, history.state, heldLink]
// The single sign-on returns to the site root.
reload('https://archive.example/')
seen.signedOn = heldLink
// A new link in the address bar replaces the held one.
reload('https://archive.example/?chat=new')
seen.newLink = [location.search, heldLink]
// The link opened: nothing is carried.
holdLink(null)
reload('https://archive.example/')
seen.opened = heldLink
// Without session storage the link still opens on this page.
sessionStorage.setItem = () => { throw new Error('quota') }
reload('https://archive.example/?chat=bare&msg=3')
seen.noStorage = [location.search, heldLink]
console.log(JSON.stringify(seen))
""",
            "",
        )
        self.assertEqual(
            out,
            {
                "loaded": ["https://archive.example/?keep=1#frag", {"tab": 1}, {"chat": "held", "msg": "7"}],
                "signedOn": {"chat": "held", "msg": "7"},
                "newLink": ["", {"chat": "new", "msg": None}],
                "opened": None,
                "noStorage": ["", {"chat": "bare", "msg": "3"}],
            },
        )

    def _session_program(self, drive: str) -> dict:
        html = INDEX_HTML.read_text(encoding="utf-8")
        prelude = (
            """
let location = new URL('https://archive.example/?chat=held&msg=7')
const history = { state: null, replaceState(state, _, url) { location = new URL(url) } }
"""
            + _link_state(html)
            + """
const ref = (value) => ({ value })
const isAuthenticated = ref(true)
const loginError = ref('')
let signingOut = false
const SESSION_ENDED_NOTICE_KEY = 'session_ended_notice'
const userRole = ref('master')
const currentUsername = ref('a')
const showAdminPanel = ref(false)
const localStorage = { removeItem: () => {} }
const unsubscribeFromPush = async () => {}
let LOGOUT_URL = null
const fetch = async () => ({ json: async () => ({ logout_url: LOGOUT_URL }) })
const RELOADS = []
const window = { location: {
    assign: (url) => RELOADS.push(['assign', url]),
    reload: () => RELOADS.push(['reload']),
} }
takeLinkFromUrl()
// What a view pick closes over.
let viewEpoch = 0
let jumpPicking = false
const jumpTarget = ref(null)
const stopHoldingJumpTarget = () => {}
"""
            + _optional(html, "const noteViewPick = () =>", "")
            + "\n"
            + _setup_slice(html, "const SESSION_END_RELOAD_KEY = ")
            + "\n"
            + _setup_slice(html, "const SESSION_END_RELOAD_GUARD_MS = ")
            + "\n"
            + _setup_function(html, "const reloadWhenSessionEnds = (now, before) =>")
            + "\n"
            + _setup_function(html, "const performLogout = async () =>")
        )
        epilogue = "(async () => {\n" + drive + "\n})().catch((e) => { console.error(e); process.exit(1) })"
        return _run_setup_program(html, (), prelude, epilogue)

    def test_signing_out_drops_the_record_and_an_expired_session_keeps_it(self) -> None:
        # Signing out ends this reader's use of the tab, so the next sign-in
        # opens no link from the last one, with or without a single sign-on.
        # A session that runs out on its own keeps the link: the reader signs
        # in again and the link opens.
        out = self._session_program(
            """
const seen = {}
// A password or token session: the logout reloads the page.
await performLogout()
reloadWhenSessionEnds(isAuthenticated.value, true)
reload('https://archive.example/')
seen.password = [heldLink, RELOADS.splice(0).map((r) => r[0])]
// A single sign-on: the provider returns the browser to the site root.
reload('https://archive.example/?chat=held&msg=7')
LOGOUT_URL = 'https://idp.example/logout'
await performLogout()
reload('https://archive.example/')
seen.sso = [heldLink, RELOADS.splice(0).map((r) => r[0])]
// The session expires while the link is held.
reload('https://archive.example/?chat=held&msg=7')
sessionStorage.removeItem(SESSION_END_RELOAD_KEY)
reloadWhenSessionEnds(false, true)
reload('https://archive.example/')
seen.expired = [heldLink, RELOADS.splice(0).map((r) => r[0])]
console.log(JSON.stringify(seen))
"""
        )
        self.assertEqual(
            out,
            {
                "password": [None, ["reload"]],
                "sso": [None, ["assign"]],
                "expired": [{"chat": "held", "msg": "7"}, ["reload"]],
            },
        )

    def test_a_stored_record_without_a_chat_is_dropped(self) -> None:
        # The address bar ignores an empty chat; a stored record that names no
        # chat is no link either, and it goes so no later load reads it again.
        html = INDEX_HTML.read_text(encoding="utf-8")
        records = ['{"chat":"","msg":"3"}', '{"msg":"3"}', '{"chat":5}', '"held"', "not json", "[]"]
        out = _run_setup_program(
            html,
            (),
            """
let location = new URL('https://archive.example/')
const history = { state: null, replaceState(state, _, url) { location = new URL(url) } }
"""
            + _link_state(html),
            "const seen = []\n"
            + f"for (const record of {json.dumps(records)}) {{\n"
            + """
    STORE[heldLinkKey] = record
    reload('https://archive.example/')
    seen.push([heldLink, heldLinkKey in STORE])
}
STORE[heldLinkKey] = JSON.stringify({ chat: 'held', msg: 7 })
reload('https://archive.example/')
seen.push([heldLink, heldLinkKey in STORE])
console.log(JSON.stringify(seen))
""",
        )
        dropped = [[None, False]] * len(records)
        self.assertEqual(out, [*dropped, [{"chat": "held", "msg": None}, True]])


# The real view picks (selectChat, openForumTopics, selectTopic), the real open,
# the real link entry and the real message window, scroll and hold, over a
# stubbed network and one pane. LOOKUP_MS, PROBE_MS and WINDOW_MS delay the chat
# lookup, the one-row probe and the message window. WINDOWS lists each window
# asked for: [chat, topic, message id].
_VIEW_PICK_PRELUDE = """
const print = console.log
console.log = () => {}
console.error = () => {}
let location = new URL('https://archive.example/?chat=target&msg=42&keep=1#frag')
const history = { state: null, replaceState(state, _, url) { location = new URL(url) } }
// What an older template's link closed over.
let appGuardSuppressed = false
const syncAppGuard = () => {}
const ref = (value) => ({ value })
const selectedChat = ref(null)
const selectedPaneTopic = ref(null)
const messages = ref([])
const messageSearchQuery = ref('')
const deletedOnly = ref(false)
const editedOnly = ref(false)
const chatStats = ref(null)
const pinnedMessages = ref([])
const currentPinnedIndex = ref(0)
const showPinnedOnly = ref(false)
const showMediaGallery = ref(false)
const loading = ref(false)
const navStack = ref([{ type: 'chatList', filter: 'all' }])
const currentNav = { get value() { return navStack.value[navStack.value.length - 1] } }
const topics = ref([])
let chatVersion = 0
let viewPickSeq = 0
let viewEpoch = 0
let galleryReturnState = null
const GENERAL_TOPIC_ID = 1
const TOASTS = []
const showToast = (m) => { TOASTS.push(m) }
const t = (key, params) => key.replace(/\\{(\\w+)\\}/g, (match, name) => params && params[name] != null ? String(params[name]) : match)
// What the pane's own load does once it lands: poll, observe, scroll.
const VIEW_CALLS = []
const stopMessageRefresh = () => {}
const startMessageRefresh = () => { VIEW_CALLS.push('refresh') }
const resetMessagePagination = () => {}
const setupMessagesScrollObserver = () => { VIEW_CALLS.push('observe') }
const scrollToBottom = () => { VIEW_CALLS.push('bottom') }
// Every wait of the code under test waits on AT_AWAIT first. ON_WAIT runs
// inside that wait, never in the code's synchronous run, as a reader's input
// would: a test can change the view at exactly that wait.
let ON_WAIT = () => {}
const AT_AWAIT = () => Promise.resolve().then(() => ON_WAIT())
const nextTick = (fn) => AT_AWAIT().then(fn)
// A newest page. Message ids repeat across chats, so every chat has a 42.
const loadMessages = async () => { VIEW_CALLS.push('load'); messages.value = [{ id: 43 }, { id: 42 }] }
const loadChatStats = async () => {}
const loadPinnedMessages = async () => {}
const getChatName = (chat) => chat.ref
const navigateTo = (entry) => { navStack.value.push(entry) }
const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms))
const CHATS = { target: { ref: 'target', id: 100 }, other: { ref: 'other', id: 300 }, forum: { ref: 'forum', id: 200, is_forum: true } }
// The sidebar's page of chats: empty, so a lookup asks the server.
const chats = ref([])
// LOOKUP_FAILS fails every lookup before a jump's window: the chat list, the
// date's message.
let LOOKUP_FAILS = false
const TOPICS = { forum: [{ id: 1, title: 'General' }, { id: 7, title: 'Topic 7' }] }
const loadTopics = async (chatRef) => { await AT_AWAIT(); topics.value = TOPICS[chatRef] || [] }
const loadChats = () => {}
let LOOKUP_MS = 0
const resolveChatById = async (chatRef) => { await AT_AWAIT(); await sleep(LOOKUP_MS); return CHATS[chatRef] || null }
let PROBE_MS = 0
let PROBE = () => ({ ok: true, json: async () => [{ id: 42, reply_to_top_id: 7 }] })
const WINDOWS = []
const WINDOW_URLS = []
const messageHighlight = ref(null)
let WINDOW_MS = 0
let WINDOW = () => ({ ok: true, json: async () => [{ id: 42 }, { id: 41 }, { id: 40 }] })
const fetch = async (url) => {
    await AT_AWAIT()
    if (url.startsWith('/api/chats?')) {
        return LOOKUP_FAILS ? { ok: false, status: 500 } : { ok: true, json: async () => ({ chats: Object.values(CHATS) }) }
    }
    if (url.includes('/messages/by-date')) {
        return LOOKUP_FAILS ? { ok: false, status: 404 } : { ok: true, json: async () => ({ id: 42, date: '2026-01-02T00:00:00Z' }) }
    }
    WINDOW_URLS.push(url)
    const before = /before_id=(\\d+)/.exec(url)
    if (before) {
        const topic = /topic_id=(\\d+)/.exec(url)
        WINDOWS.push([selectedChat.value?.ref, topic ? Number(topic[1]) : null, Number(before[1]) - 1])
        await sleep(WINDOW_MS)
        return WINDOW()
    }
    // The newer half of a window: the target is the newest message.
    if (url.includes('&limit=50')) return { ok: true, json: async () => [] }
    await sleep(PROBE_MS)
    return PROBE()
}
// What the message window closes over.
const activeTopicId = () => {
    const topicId = selectedPaneTopic.value?.id
    return !topicId || topicId === 'all' ? null : topicId
}
const resetPendingMediaNotice = () => {}
const explicitJumpRows = new WeakSet()
const viewerFilterParams = () => '&hide_pending_media=1&hide_service=1'
const messageWindowIsContiguous = ref(false)
let newestMessageId = null
const newestLoadedMessageId = () => null
const hasMoreNewer = ref(false)
const viewingPinnedWindow = ref(false)
let messagesScrollObserver = null
let messagesNewerObserver = null
const loadMoreSentinel = ref(null)
const loadNewerSentinel = ref(null)
// One pane with one row, for message 42 of whichever chat is open. relayout()
// is a late size change: every live observer of the hold sees it.
const SMOOTH = []
const pane = { scrollTop: 0, clientHeight: 400, children: [], getBoundingClientRect: () => ({ top: 0 }), contains: () => true }
const row42 = {
    offset: 1000, height: 100, dataset: { msgId: '42' }, querySelector: () => null,
    getBoundingClientRect() { return { top: this.offset - pane.scrollTop, height: this.height } },
    scrollIntoView: (options) => SMOOTH.push(options),
}
pane.children.push(row42)
const messagesContainer = ref(pane)
const findMessageElement = (msgId) => (messages.value.some((m) => Number(m.id) === Number(msgId)) ? row42 : null)
const sortedMessages = { get value() { return messages.value } }
const openDeletedMessages = ref({})
const isDeletedFolded = () => false
const deletedKey = () => ''
const OBSERVERS = new Set()
class ResizeObserver {
    constructor(cb) { this.cb = cb; OBSERVERS.add(this) }
    observe() {}
    disconnect() { OBSERVERS.delete(this) }
}
class MutationObserver {
    constructor(cb) { this.cb = cb; OBSERVERS.add(this) }
    observe() {}
    disconnect() { OBSERVERS.delete(this) }
}
const relayout = () => { for (const o of [...OBSERVERS]) o.cb([]) }
const window = { matchMedia: () => ({ matches: false }), addEventListener: () => {} }
const SEEN = {}
// The chat search. HITS is what the archive finds for any query.
let messageSearchDebounceTimer = null
let chatSearchHitsSeq = 0
let messageSearchNavSeq = 0
let messageSearchCountSeq = 0
const chatSearchHits = ref([])
let chatSearchHitsOffset = 0
const chatSearchTag = ref(null)
const chatSearchTagTab = ref('chat')
const chatSearchListOpen = ref(false)
const chatSearchTagTruncated = ref(false)
const chatSearchHitsHasMore = ref(false)
const chatSearchHitsLoading = ref(false)
const chatSearchHitsError = ref(false)
const messageSearchIndex = ref(0)
const messageSearchTotal = ref(0)
const messageSearchTotalCapped = ref(false)
const messageSearchCountError = ref(false)
const messageSearchTotalFromHits = ref(false)
const messageSearchTotalLoading = ref(false)
const chatSearchButton = ref(null)
const messageFilterOn = () => deletedOnly.value || editedOnly.value
const messageSearchActive = () => Boolean(messageSearchQuery.value.trim())
const chatSearchPanelOn = () => messageSearchActive() || messageFilterOn()
const messageSearchLastIndex = () => Math.max(0, messageSearchTotal.value - 1)
const messageBelongsToCurrentTopic = () => true
const chatSearchTagForQuery = () => null
let HITS = []
const loadMessageSearchTotal = async () => {
    await AT_AWAIT()
    messageSearchTotal.value = HITS.length
    messageSearchTotalLoading.value = false
}
const loadChatSearchHitsPage = async () => {
    await AT_AWAIT()
    chatSearchHits.value = HITS.slice()
    chatSearchHitsHasMore.value = false
    return HITS.length > 0
}
const searchFilteredMessages = async () => { throw new Error('no filter') }
const hasMore = ref(false)
const loadMoreMessages = async () => {}
const loadNewerMessages = async () => {}
const waitForMessagesIdle = async () => {}
const waitForNewerIdle = async () => {}
// The sidebar search: its second hit is not loaded yet.
const searchQuery = ref('')
const searchActiveIndex = ref(-1)
const filteredChats = ref([])
const MESSAGE_SEARCH_MAX_OFFSET = 5000
const messageSearch = ref({ results: [], loading: false, hasMore: false, error: '', total: 0, index: 0 })
let globalSearchNavSeq = 0
const runMessageSearch = async () => {
    await AT_AWAIT()
    const state = messageSearch.value
    if (LOOKUP_FAILS) state.error = 'failed'
    else state.results.push({ chat: CHATS.target, id: 42 })
    state.hasMore = false
}
// The date picker: the day has a message, 42.
const selectedDate = ref(null)
const calendarAvailableDates = ref(new Set(['2026-01-02']))
let dateJumpRequestSeq = 0
const viewerTimezone = ref('UTC')
const closeDatePicker = () => {}
const moment = { utc: (date) => ({ tz: () => ({ locale: () => ({ format: () => String(date).slice(0, 10) }) }) }) }
// The playbar.
const audioTrack = ref(null)
const audioError = ref('')
// The lightbox's "Show in chat": it focuses the row it lands on.
const lightboxMedia = ref(null)
const closeLightbox = () => { lightboxMedia.value = null }
let FOCUSES = 0
row42.hasAttribute = () => true
row42.focus = () => { FOCUSES++ }
// The pane's own controls: back to the newest messages, the list of hits.
const showScrollToBottom = ref(false)
const unseenMessageCount = ref(0)
const searchInput = ref(null)
const chatSearchResults = ref(null)
const chatSearchListRows = { get value() { return messageFilterOn() ? messages.value : chatSearchHits.value } }
const chatSearchScopeIsCrossChat = () => false
"""


@unittest.skipUnless(NODE, "node is required to execute the navigation chain")
class TestTheReaderLeavingAbandonsTheLink(unittest.TestCase):
    """A late answer for the link never pulls the reader back to the linked chat."""

    @classmethod
    def setUpClass(cls) -> None:
        cls.html = INDEX_HTML.read_text(encoding="utf-8")

    def _run(self, setup: str, drive: str) -> dict:
        html = self.html
        prelude = "\n".join(
            (
                _VIEW_PICK_PRELUDE,
                # The pane's own near-bottom rule, which the chat open snaps by.
                _setup_slice(html, "const STICK_TO_BOTTOM_PX = "),
                _setup_function(html, "const isNearMessageBottom = (container) =>"),
                setup,
                _link_state(html),
                # The page loads.
                "takeLinkFromUrl()",
                _setup_slice(html, "const JUMP_OUTLINE_MS = "),
                _setup_slice(html, "const jumpTarget = ref(null)"),
                _setup_slice(html, "const markJumpTarget = (msgId) =>"),
                _setup_slice(html, "const isJumpTarget = (msgId) =>"),
                _optional(html, "const clearJumpTarget = () =>", ""),
                _optional(html, "const findJumpTarget = (msgId) =>", ""),
                _optional(html, "const centerJumpTarget = (msgId) =>", ""),
                _optional(html, "const JUMP_HOLD_MS = ", "let stopHoldingJumpTarget = () => {}"),
                _optional(html, "const holdJumpTarget = (msgId) =>", "const holdJumpTarget = () => {}"),
                _setup_slice(html, _first(html, *_SCROLL_DECLARATION)),
                _optional(html, "const jumpDateById = new Map()", ""),
                _optional(html, "const loadMessagesAroundDate = (", ""),
                _setup_function(html, _first(html, *_WINDOW_DECLARATION)),
                _optional(html, "const asLinkPick = (open) =>", ""),
                _optional(html, "let jumpPicking = false", ""),
                _optional(html, "const noteViewPick = () =>", "const noteViewPick = () => {}"),
                _optional(html, "const viewTicket = () =>", ""),
                _optional(html, "const startViewJump = (", ""),
                # The panels closeChat closes with the chat.
                """
const showInfoPanel = ref(false)
const closeInfoPanel = () => { showInfoPanel.value = false }
const closePinnedView = () => { showPinnedOnly.value = false }
const chatSearchOpen = ref(false)
const selectedMessage = ref(null)
""",
                # The real chat search, and every other entry that jumps.
                _setup_function(html, "const closeChatSearch = async () =>"),
                _optional(html, "const dropChatSearch = () =>", ""),
                _setup_function(html, "const resetChatSearchState = () =>"),
                _setup_function(html, "const clearChatSearchView = async ("),
                _setup_function(html, "const searchMessages = async () =>"),
                _setup_function(html, "const onMessageSearchInput = () =>"),
                _optional(html, "const keepChatSearch = () =>", "const keepChatSearch = () => {}"),
                _optional(html, "const armChatSearch = () =>", ""),
                _setup_function(html, "const startChatSearch = async () =>"),
                _setup_function(html, _first(html, *_GO_TO_HIT_DECLARATION)),
                _setup_function(html, "const openTagResultInChat = async (row) =>"),
                _setup_function(html, "const resolveChatForLink = async (parsed) =>"),
                _setup_function(html, "const openTelegramLink = async (parsed) =>"),
                _setup_slice(html, "const forwardOriginChats = ref({})"),
                _setup_slice(html, "const _forwardOriginResolves = new Map()"),
                _setup_function(html, "const _fetchAllChatsOnce = () =>"),
                _setup_function(html, "const _resolveForwardOrigin = (chatId) =>"),
                _setup_function(html, "const getForwardOriginChat = (msg) =>"),
                _setup_function(html, "const openForwardOrigin = async (msg) =>"),
                _setup_function(html, "const openGlobalMessageAt = async (index) =>"),
                _setup_function(html, _first(html, *_SEARCH_RESULT_DECLARATION)),
                _setup_function(html, "const jumpToDate = async () =>"),
                _setup_function(html, "const focusAudioTrackMessage = async () =>"),
                # The jumps inside the open chat, and the pane's own loaders.
                _setup_function(html, "const jumpToMessage = async ("),
                _setup_function(html, "const showDeletedInChat = async (msg) =>"),
                _setup_function(html, "const jumpToReply = async ("),
                _setup_function(html, "const lightboxShowInChat = async () =>"),
                _setup_function(html, "const scrollToLatest = async () =>"),
                _setup_function(html, "const refreshTimelineAfterViewerFilter = async () =>"),
                _setup_function(html, "const openChatTagSearch = async (tag) =>"),
                _setup_function(html, "const toggleChatSearchList = async () =>"),
                _setup_function(html, "const selectChatSearchListResult = async (index) =>"),
                # Before closeChat the Back button only closed the pane.
                _optional(html, "const closeChat = () =>", "const closeChat = () => { selectedChat.value = null }"),
            )
        )
        declarations = (
            "const reloadViewAfterFailedJump = async (chat) =>",
            "const openForumTopics = async (chat) =>",
            "const selectTopic = async (chat, topic, options = {}) =>",
            "const selectChat = async (chat, options = {}) =>",
            "const navigateBackToChats = () =>",
            _ONT_DECLARATION,
            "const linkedMessageMissing = async (chatRef, messageId) =>",
            "const openLinkedMessage = async () =>",
        )
        epilogue = (
            "(async () => {\n"
            + drive
            + "\nprint(JSON.stringify({ chat: selectedChat.value?.ref ?? null,"
            + " topic: selectedPaneTopic.value?.id ?? null, windows: WINDOWS, toasts: TOASTS,"
            + " url: location.search + location.hash, outlined: isJumpTarget(42), held: OBSERVERS.size > 0,"
            + " rows: messages.value.length, nav: currentNav.value.type, link: heldLink, seen: SEEN }))\n"
            + "process.exit(0)\n})().catch((e) => { console.error(e); process.exit(1) })"
        )
        return _run_setup_program(html, declarations, prelude, epilogue)

    def test_search_windows_keep_filters_but_direct_links_reach_hidden_messages(self) -> None:
        for instant in (True, False):
            out = self._run(
                "",
                "selectedChat.value = CHATS.target\n"
                f"await loadMessagesAroundId(42, null, {json.dumps(instant)})\n"
                "SEEN.urls = WINDOW_URLS\nSEEN.contiguous = messageWindowIsContiguous.value",
            )
            self.assertEqual(len(out["seen"]["urls"]), 2)
            for url in out["seen"]["urls"]:
                self.assertEqual("hide_service=1" in url, instant)
                self.assertEqual("hide_pending_media=1" in url, instant)
            self.assertEqual(out["seen"]["contiguous"], not instant)

    def test_a_chat_the_reader_opens_while_the_lookup_runs_stays_open(self) -> None:
        out = self._run(
            "LOOKUP_MS = 30",
            "const link = openLinkedMessage()\nawait sleep(10)\nawait selectChat(CHATS.other)\nawait link\nawait sleep(40)",
        )
        self.assertEqual(out["chat"], "other")
        self.assertEqual(out["windows"], [])
        self.assertEqual(out["toasts"], [])
        # A refresh must not reopen the link the reader left. The rest stays.
        self.assertIsNone(out["link"])
        self.assertEqual(out["url"], "?keep=1#frag")

    def test_a_topic_the_reader_opens_while_the_forum_probe_runs_stays_open(self) -> None:
        out = self._run(
            "location = new URL('https://archive.example/?chat=forum&msg=42&keep=1#frag')\nPROBE_MS = 30",
            "const link = openLinkedMessage()\nawait sleep(10)\n"
            + "await selectTopic(CHATS.forum, TOPICS.forum[0])\nawait link\nawait sleep(40)",
        )
        self.assertEqual([out["chat"], out["topic"]], ["forum", 1])
        self.assertEqual(out["windows"], [])
        self.assertIsNone(out["link"])

    def test_the_links_own_picks_do_not_abandon_it(self) -> None:
        for name, url, window in (
            ("plain chat", "?chat=target&msg=42&keep=1#frag", ["target", None, 42]),
            ("forum topic", "?chat=forum&msg=42&keep=1#frag", ["forum", 7, 42]),
        ):
            with self.subTest(name):
                out = self._run(f"location = new URL('https://archive.example/{url}')", "await openLinkedMessage()")
                self.assertEqual(out["windows"], [window])
                self.assertTrue(out["outlined"])
                self.assertEqual(out["url"], "?keep=1#frag")
                self.assertIsNone(out["link"])
                self.assertEqual(out["toasts"], [])

    def test_a_link_kept_for_a_retry_is_dropped_when_the_reader_moves_on(self) -> None:
        out = self._run(
            "location = new URL('https://archive.example/?chat=gone&msg=42&keep=1#frag')",
            "await openLinkedMessage()\nSEEN.kept = heldLink\nawait selectChat(CHATS.other)",
        )
        self.assertEqual(out["toasts"], ["Could not open that chat"])
        self.assertEqual(out["seen"], {"kept": {"chat": "gone", "msg": "42"}})
        self.assertIsNone(out["link"])
        self.assertEqual(out["url"], "?keep=1#frag")

    def test_a_reader_who_scrolls_up_while_the_chat_loads_keeps_their_place(self) -> None:
        # The rows show before the stats and the pins load. A reader who scrolls
        # up in that time is not pulled back to the newest message.
        out = self._run(
            "",
            "pane.scrollTop = 0\nawait selectChat(CHATS.other)\nSEEN.still = VIEW_CALLS.includes('bottom')\n"
            + "VIEW_CALLS.length = 0\nON_WAIT = () => { pane.scrollTop = -1000 }\n"
            + "await selectChat(CHATS.target)\nON_WAIT = () => {}\n"
            + "SEEN.up = [VIEW_CALLS.includes('load'), VIEW_CALLS.includes('bottom'), pane.scrollTop]",
        )
        self.assertEqual(out["seen"], {"still": True, "up": [True, False, -1000]})

    def test_a_chat_switch_ends_the_outline_and_the_centering(self) -> None:
        # A notification click opens a chat with no wheel, touch or key input.
        # The other chat has a message 42 too: a live hold would center it.
        out = self._run(
            "",
            "await openLinkedMessage()\nSEEN.before = [isJumpTarget(42), OBSERVERS.size > 0, pane.scrollTop]\n"
            + "await selectChat(CHATS.other)\npane.scrollTop = 0\nrow42.offset = 1600\nrelayout()\n"
            + "SEEN.after = [isJumpTarget(42), pane.scrollTop]",
        )
        self.assertEqual(out["seen"], {"before": [True, True, 850], "after": [False, 0]})
        self.assertEqual(out["chat"], "other")
        self.assertFalse(out["held"])

    def test_a_forum_list_the_reader_opens_while_the_window_loads_does_not_empty_the_pane(self) -> None:
        # Opening a forum shows its topic list and keeps the pane on the linked chat.
        # The window still fills that pane.
        out = self._run(
            "WINDOW_MS = 30",
            "const link = openLinkedMessage()\nawait sleep(10)\nawait selectChat(CHATS.forum)\n"
            + "await link\nawait sleep(40)\nSEEN.loading = loading.value",
        )
        self.assertEqual([out["chat"], out["nav"]], ["target", "topics"])
        self.assertEqual(out["rows"], 3)
        self.assertEqual(out["seen"], {"loading": False})
        self.assertEqual(out["url"], "?keep=1#frag")
        self.assertEqual(out["toasts"], [])

    def test_a_chat_search_with_no_hits_ends_the_jump_into_the_window(self) -> None:
        # The reader searches the linked chat while its window loads, and the
        # search finds nothing. The search moves no message window, so the pane
        # keeps the linked window, but the jump into it is over: no outline, no
        # scroll and no hold on a target the reader left. Started (Enter, a tag,
        # a filter) or still being typed, the search is the reader's newest view.
        for name, search in (
            ("started", "messageSearchQuery.value = 'lantern'\nawait startChatSearch()"),
            ("typed", "messageSearchQuery.value = 'lantern'\nonMessageSearchInput()"),
        ):
            with self.subTest(name):
                out = self._run(
                    "WINDOW_MS = 30",
                    "const link = openLinkedMessage()\nawait sleep(10)\n"
                    + search
                    + "\nawait link\nawait sleep(350)\n"
                    + "SEEN.smooth = SMOOTH.length\nSEEN.scrollTop = pane.scrollTop\n"
                    + "SEEN.query = messageSearchQuery.value",
                )
                self.assertEqual(out["chat"], "target")
                self.assertEqual(out["rows"], 3, "the pane lost the linked window")
                self.assertFalse(out["outlined"], "the abandoned target was outlined")
                self.assertFalse(out["held"], "the abandoned target was held centered")
                self.assertEqual(out["seen"], {"smooth": 0, "scrollTop": 0, "query": "lantern"})
                self.assertIsNone(out["link"])
                self.assertEqual(out["toasts"], [])

    # Every async entry that can change what the reader sees. Each one starts
    # from the chat list (or, for the in-chat ones, from its chat) and returns
    # the promise of its jump.
    _GUARD_JUMPS = """
const fromChat = (chat, rows = []) => { selectedChat.value = chat; messages.value = rows }
const JUMPS = {
    'link to a chat': () => { reload('https://archive.example/?chat=target&msg=42'); return openLinkedMessage() },
    'link to a forum topic': () => { reload('https://archive.example/?chat=forum&msg=42'); return openLinkedMessage() },
    'notification to a chat': () => openNotificationTarget('target', 42),
    'notification to a forum topic': () => openNotificationTarget('forum', 42),
    't.me link': () => { chats.value = []; return openTelegramLink({ markedId: 100, username: null, messageId: 42 }) },
    'forward origin': () => {
        chats.value = []
        forwardOriginChats.value = {}
        _forwardOriginResolves.clear()
        _forwardOriginListPromise = null
        return openForwardOrigin({ raw_data: { forward_origin: { chat_id: 100, message_id: 42 } } })
    },
    'sidebar search step': () => {
        searchQuery.value = 'lantern'
        messageSearch.value = { results: [{ chat: CHATS.other, id: 7 }], loading: false, hasMore: true, error: '', total: 2, index: 0 }
        return openGlobalMessageAt(1)
    },
    'tag result': () => {
        fromChat(CHATS.other, [{ id: 7 }])
        messageSearchQuery.value = '#lantern'
        chatSearchTag.value = '#lantern'
        return openTagResultInChat({ chat_ref: 'target', id: 42 })
    },
    'date jump': () => { fromChat(CHATS.target); selectedDate.value = '2026-01-02'; return jumpToDate() },
    'playbar to a chat': () => {
        chats.value = Object.values(CHATS)
        audioTrack.value = { chatId: 100, id: 42, topicId: null }
        return focusAudioTrackMessage()
    },
    'playbar to a forum topic': () => {
        chats.value = Object.values(CHATS)
        audioTrack.value = { chatId: 200, id: 42, topicId: 7 }
        return focusAudioTrackMessage()
    },
    'chat search': () => {
        fromChat(CHATS.target, [{ id: 43 }])
        HITS = [{ id: 42 }]
        messageSearchQuery.value = 'lantern'
        return startChatSearch()
    },
    // The jumps inside the open chat: a reply, the gallery, a deleted row's
    // "Show in chat", the lightbox's "Show in chat".
    'reply jump': () => { fromChat(CHATS.target, [{ id: 43 }]); return jumpToReply(42) },
    'gallery jump': () => {
        fromChat(CHATS.target, [{ id: 43 }])
        showMediaGallery.value = true
        return jumpToMessage({ message_id: 42 })
    },
    'deleted row in chat': () => {
        fromChat(CHATS.target, [{ id: 43 }])
        deletedOnly.value = true
        return showDeletedInChat({ id: 42 })
    },
    'lightbox in chat': () => {
        fromChat(CHATS.target, [{ id: 43 }])
        lightboxMedia.value = { id: 42 }
        return lightboxShowInChat()
    },
}
"""

    _IN_CHAT = ("reply jump", "gallery jump", "deleted row in chat", "lightbox in chat")

    def _guard(self, mode: str, change: str) -> dict:
        """Run every jump, changing the view at each of its waits in turn.

        The reader changes the view at one wait (the k-th) and the jump runs
        on. From then on it may still fill the pane with its window, and
        nothing else: no chat or topic pick, no query change, no highlight, no
        outline, no scroll, no hold, no toast. Each k is tried until the jump
        finishes before its k-th wait; that last run changes nothing and is the
        control, which must reach the jump's side effects.
        """
        drive = (
            self._GUARD_JUMPS
            + f"const CHANGE = {json.dumps(change)}\n"
            + """
const view = () => JSON.stringify([selectedChat.value?.ref ?? null, selectedPaneTopic.value?.id ?? null,
    navStack.value.map((entry) => entry.type)])
SEEN.waits = {}
SEEN.acted = {}
SEEN.control = {}
for (const [name, start] of Object.entries(JUMPS)) {
    SEEN.acted[name] = []
    for (let k = 0; ; k++) {
        selectedChat.value = null
        selectedPaneTopic.value = null
        navStack.value = [{ type: 'chatList', filter: 'all' }]
        messages.value = []
        messageSearchQuery.value = ''
        searchQuery.value = ''
        resetChatSearchState()
        HITS = []
        messageHighlight.value = null
        noteViewPick()
        SMOOTH.length = 0
        TOASTS.length = 0
        pane.scrollTop = 0
        let waits = 0
        let after = null
        ON_WAIT = () => {
            if (waits++ !== k) return
            // A typed chat search, or a view change that keeps the query and
            // the pane (a forum's topic list, the topics' Back).
            noteViewPick()
            if (CHANGE === 'typed search') messageSearchQuery.value = 'typed'
            after = { view: view(), query: messageSearchQuery.value, highlight: JSON.stringify(messageHighlight.value),
                smooth: SMOOTH.length, scrollTop: pane.scrollTop, toasts: TOASTS.length, focuses: FOCUSES }
        }
        await start()
        await sleep(20)
        ON_WAIT = () => {}
        if (after === null) {
            SEEN.waits[name] = waits
            SEEN.control[name] = { outlined: isJumpTarget(42), held: OBSERVERS.size > 0,
                chat: selectedChat.value?.ref ?? null, toasts: [...TOASTS] }
            break
        }
        const acts = []
        if (view() !== after.view) acts.push('picked ' + view())
        if (messageSearchQuery.value !== after.query) acts.push('changed the query')
        if (JSON.stringify(messageHighlight.value) !== after.highlight) acts.push('highlighted')
        if (isJumpTarget(42)) acts.push('outlined')
        if (SMOOTH.length !== after.smooth || pane.scrollTop !== after.scrollTop) acts.push('scrolled')
        if (OBSERVERS.size) acts.push('held')
        if (TOASTS.length !== after.toasts) acts.push('toasted ' + TOASTS.slice(after.toasts).join())
        if (FOCUSES !== after.focuses) acts.push('focused')
        if (acts.length) SEEN.acted[name].push([k, acts])
    }
}
"""
        )
        setup = {
            "ok": "",
            "window fails": "WINDOW = () => ({ ok: false, status: 500 })",
            "lookup fails": "LOOKUP_FAILS = true",
        }[mode]
        return self._run(setup, drive)["seen"]

    def test_no_jump_acts_after_a_view_change_at_any_wait(self) -> None:
        # The rule: every async function that can change what the reader sees
        # holds a ticket from before its first wait, and checks it before every
        # visible side effect, error toasts included.
        window = "Could not load messages around that message"
        for mode in ("ok", "window fails", "lookup fails"):
            for change in ("typed search", "kept query"):
                with self.subTest(mode=mode, change=change):
                    seen = self._guard(mode, change)
                    for name, acted in seen["acted"].items():
                        self.assertEqual(acted, [], f"{name}: acted after the view changed")
                        # The guard reached every wait: a jump with no waits proves nothing.
                        # A jump inside the open chat looks nothing up: its window has 3.
                        floor = 1 if mode == "lookup fails" else 3 if name in self._IN_CHAT else 4
                        self.assertGreaterEqual(seen["waits"][name], floor, name)
                    control = seen["control"]
                    if mode == "ok":
                        # Left alone, every jump opens its chat and outlines its target.
                        for name, done in control.items():
                            chat = "forum" if "forum" in name else "target"
                            self.assertEqual([done["chat"], done["outlined"], done["toasts"]], [chat, True, []], name)
                            self.assertEqual(done["held"], "link" in name and "t.me" not in name, name)
                    elif mode == "window fails":
                        # Left alone, a failed window says so: the guard saw a toast it could stop.
                        for name, done in control.items():
                            self.assertEqual(done["toasts"], [window], name)
                    else:
                        for name, toast in (
                            ("t.me link", "That link points at a chat this archive does not hold"),
                            ("date jump", "No messages found for this date"),
                        ):
                            self.assertEqual(control[name]["toasts"], [toast], name)

    # The pane's loaders and the chat search's own steps. Each starts from its
    # chat; left alone it scrolls the pane to its newest message or runs the
    # search it was asked for.
    _GUARD_LOADERS = """
const fromChat = (chat, rows = [{ id: 43 }]) => { selectedChat.value = chat; messages.value = rows }
const LOADERS = {
    'chat pick': () => selectChat(CHATS.target),
    'topic pick': () => selectTopic(CHATS.forum, { id: 7, title: 'Topic 7' }),
    'cleared search': () => { fromChat(CHATS.target); return clearChatSearchView() },
    'back to the newest': () => { fromChat(CHATS.target); viewingPinnedWindow.value = true; return scrollToLatest() },
    'viewer switch': () => {
        fromChat(CHATS.target)
        HITS = [{ id: 42 }]
        messageSearchQuery.value = 'lantern'
        return refreshTimelineAfterViewerFilter()
    },
    'tag in the chat': () => { fromChat(CHATS.target); HITS = [{ id: 42 }]; return openChatTagSearch('#lantern') },
    'hit list row': () => {
        fromChat(CHATS.target)
        HITS = [{ id: 42 }]
        messageSearchQuery.value = 'lantern'
        chatSearchHits.value = HITS.slice()
        messageSearchTotal.value = 1
        chatSearchListOpen.value = true
        return selectChatSearchListResult(0)
    },
    'show as chat': () => {
        fromChat(CHATS.target)
        HITS = [{ id: 42 }]
        messageSearchQuery.value = '#lantern'
        chatSearchTag.value = '#lantern'
        chatSearchHits.value = HITS.slice()
        messageSearchTotal.value = 1
        chatSearchListOpen.value = true
        return toggleChatSearchList()
    },
}
"""

    def _loader_guard(self, mode: str) -> dict:
        """Change the view at each wait of each loader in turn, as _guard does.

        After the change a loader may still fill its pane, and nothing else:
        no scroll to the newest message, no search started or stepped, no
        outline, no toast. The run that finishes before its k-th wait is the
        control.
        """
        drive = (
            self._GUARD_LOADERS
            + """
SEEN.waits = {}
SEEN.acted = {}
SEEN.control = {}
const searched = () => [chatSearchHitsSeq, messageSearchNavSeq].join()
for (const [name, start] of Object.entries(LOADERS)) {
    SEEN.acted[name] = []
    for (let k = 0; ; k++) {
        selectedChat.value = null
        selectedPaneTopic.value = null
        navStack.value = [{ type: 'chatList', filter: 'all' }]
        messages.value = []
        messageSearchQuery.value = ''
        resetChatSearchState()
        chatSearchTag.value = null
        chatSearchListOpen.value = false
        viewingPinnedWindow.value = false
        HITS = []
        noteViewPick()
        VIEW_CALLS.length = 0
        TOASTS.length = 0
        let waits = 0
        let after = null
        ON_WAIT = () => {
            if (waits++ !== k) return
            noteViewPick()
            after = { bottom: VIEW_CALLS.filter((c) => c === 'bottom').length, searched: searched(), toasts: TOASTS.length }
        }
        await start()
        await sleep(20)
        ON_WAIT = () => {}
        if (after === null) {
            SEEN.waits[name] = waits
            SEEN.control[name] = { bottom: VIEW_CALLS.includes('bottom'), hits: chatSearchHits.value.length,
                outlined: isJumpTarget(42) }
            break
        }
        const acts = []
        if (VIEW_CALLS.filter((c) => c === 'bottom').length !== after.bottom) acts.push('scrolled to the bottom')
        if (searched() !== after.searched) acts.push('searched')
        if (isJumpTarget(42)) acts.push('outlined')
        if (TOASTS.length !== after.toasts) acts.push('toasted ' + TOASTS.slice(after.toasts).join())
        if (acts.length) SEEN.acted[name].push([k, acts])
    }
}
"""
        )
        setup = {"ok": "", "window fails": "WINDOW = () => ({ ok: false, status: 500 })"}[mode]
        return self._run(setup, drive)["seen"]

    def test_no_pane_loader_acts_after_a_view_change_at_any_wait(self) -> None:
        # The same rule for what loads the pane and steps the chat search: a
        # chat or topic pick, a cleared search, back to the newest messages, a
        # viewer switch, a tag in the chat, a row of the hit list, Show as Chat.
        # A jump, a search or a date pick made while one of them waits keeps
        # the place it chose.
        for mode in ("ok", "window fails"):
            with self.subTest(mode=mode):
                seen = self._loader_guard(mode)
                for name, acted in seen["acted"].items():
                    self.assertEqual(acted, [], f"{name}: acted after the view changed")
                    self.assertGreaterEqual(seen["waits"][name], 1, name)
                control = seen["control"]
                if mode == "ok":
                    # Left alone, each one does what the guard watches for.
                    for name in ("chat pick", "topic pick", "cleared search", "back to the newest", "viewer switch"):
                        self.assertTrue(control[name]["bottom"], name)
                    for name in ("viewer switch", "tag in the chat"):
                        self.assertEqual(control[name]["hits"], 1, name)
                    for name in ("hit list row", "show as chat"):
                        self.assertTrue(control[name]["outlined"], name)

    def test_an_in_chat_jump_ends_a_link_and_a_typed_search(self) -> None:
        # A jump inside the open chat is a view change like any other jump: a
        # link still opening is dropped, so a refresh does not reopen it, and a
        # search still waiting out its 300 ms pause goes with its query.
        jumps = {
            "reply": "jumpToReply(41)",
            "gallery": "jumpToMessage({ message_id: 41 })",
            "deleted row": "showDeletedInChat({ id: 41 })",
            "lightbox": "(lightboxMedia.value = { id: 41 }, lightboxShowInChat())",
        }
        for name, jump in jumps.items():
            with self.subTest(jump=name, before="link"):
                out = self._run(
                    "WINDOW_MS = 30",
                    "const link = openLinkedMessage()\nawait sleep(10)\n"
                    + f"await {jump}\nawait link\nawait sleep(40)",
                )
                self.assertIsNone(out["link"], "the link the reader left is still held")
                self.assertEqual(out["chat"], "target")
            with self.subTest(jump=name, before="typed search"):
                out = self._run(
                    "",
                    "selectedChat.value = CHATS.target\nmessages.value = [{ id: 43 }]\nchatSearchOpen.value = true\n"
                    + "HITS = [{ id: 42 }]\nmessageSearchQuery.value = 'lantern'\nonMessageSearchInput()\n"
                    + f"await {jump}\nawait sleep(350)\n"
                    + "SEEN.search = [messageSearchQuery.value, chatSearchHits.value.length]",
                )
                self.assertEqual(out["seen"], {"search": ["", 0]})

    def test_closing_a_chat_with_a_search_runs_no_search_on_the_closed_pane(self) -> None:
        # The phone's Back button on a chat with a search (a query, a deleted or
        # an edited filter): the search ends with the chat and runs nothing on
        # the closed pane, not now and not after the 300 ms debounce: no load,
        # no observer, no refresh poll, no scroll to the bottom.
        for name, search in (
            ("query", "messageSearchQuery.value = 'lantern'"),
            ("query being typed", "messageSearchQuery.value = 'lantern'\nonMessageSearchInput()"),
            ("deleted filter", "deletedOnly.value = true"),
            ("edited filter", "editedOnly.value = true"),
        ):
            with self.subTest(name):
                out = self._run(
                    "",
                    "selectedChat.value = CHATS.target\nchatSearchOpen.value = true\n"
                    + search
                    + "\ncloseChat()\nawait sleep(350)\n"
                    + "SEEN.calls = VIEW_CALLS\nSEEN.search = [messageSearchQuery.value, deletedOnly.value, editedOnly.value]",
                )
                self.assertIsNone(out["chat"])
                self.assertEqual(out["rows"], 0)
                self.assertEqual(out["seen"], {"calls": [], "search": ["", False, False]})

    def test_a_search_waits_for_its_own_chat(self) -> None:
        # A query typed in one chat never runs once its chat is gone, and a
        # cleared search never rebuilds a pane with no chat.
        out = self._run(
            "",
            "selectedChat.value = CHATS.target\nmessageSearchQuery.value = ''\nonMessageSearchInput()\n"
            + "selectedChat.value = null\nawait sleep(350)\nawait clearChatSearchView()\nSEEN.calls = VIEW_CALLS",
        )
        self.assertEqual(out["seen"], {"calls": []})
        self.assertEqual(out["rows"], 0)

    def test_a_date_jump_abandons_a_link_still_opening(self) -> None:
        # The reader picks a day while the link's window loads: the date jump is
        # the newest view, so a refresh must not reopen the link.
        out = self._run(
            "WINDOW_MS = 30",
            "const link = openLinkedMessage()\nawait sleep(10)\n"
            + "selectedDate.value = '2026-01-02'\nawait jumpToDate()\nawait link\nawait sleep(40)",
        )
        self.assertIsNone(out["link"])
        self.assertEqual(out["chat"], "target")

    def test_a_jump_to_a_chat_left_on_its_way_reports_no_success(self) -> None:
        # A jump with no message to land on still checks its ticket after the
        # chat pick: the reader moved on, so it did not open the chat.
        out = self._run(
            "",
            # The first wait is the chat lookup; the second is inside the pick.
            "let waits = 0\nON_WAIT = () => { if (waits++ === 1) noteViewPick() }\n"
            + "SEEN.opened = await openNotificationTarget('target', null)",
        )
        self.assertEqual(out["seen"], {"opened": False})

    def test_a_jump_ends_a_chat_search_still_waiting_for_its_debounce(self) -> None:
        # One search finished, the reader types the next one, and within the
        # 300 ms debounce asks the playbar for its message, already on screen.
        # The jump abandons the typed search: no query stays over the previous
        # query's hits.
        out = self._run(
            "",
            "selectedChat.value = CHATS.target\nmessages.value = [{ id: 43 }, { id: 42 }]\n"
            + "chats.value = Object.values(CHATS)\nchatSearchOpen.value = true\n"
            + "messageSearchQuery.value = 'first'\nHITS = [{ id: 7 }]\nchatSearchHits.value = HITS.slice()\n"
            + "messageSearchTotal.value = 1\nmessageSearchQuery.value = 'second'\nonMessageSearchInput()\n"
            + "audioTrack.value = { chatId: 100, id: 42, topicId: null }\nawait focusAudioTrackMessage()\n"
            + "await sleep(350)\n"
            + "SEEN.search = [messageSearchQuery.value, chatSearchHits.value.length, messageSearchTotal.value]",
        )
        self.assertEqual(out["seen"], {"search": ["", 0, 0]})
        self.assertTrue(out["outlined"])

    def test_a_jump_that_ends_a_filtered_search_returns_the_pane_to_its_timeline(self) -> None:
        # The deleted (or edited) list is open, the reader types a query, and
        # within the 300 ms debounce jumps to a row that list shows: the
        # playbar's message, or a day. The jump ends the filter, and the
        # filter's rows go with it: the pane never shows them without the
        # filter named. The jump still lands on its message.
        jumps = {
            "playbar": "chats.value = Object.values(CHATS)\n"
            + "audioTrack.value = { chatId: 100, id: 42, topicId: null }\nawait focusAudioTrackMessage()",
            "date jump": "selectedDate.value = '2026-01-02'\nawait jumpToDate()",
        }
        for name, jump in jumps.items():
            for flag in ("deletedOnly", "editedOnly"):
                with self.subTest(jump=name, filter=flag):
                    out = self._run(
                        "",
                        "selectedChat.value = CHATS.target\nchatSearchOpen.value = true\n"
                        + f"{flag}.value = true\nmessages.value = [{{ id: 42, filtered: true }}]\n"
                        + "messageSearchQuery.value = 'lantern'\nonMessageSearchInput()\n"
                        + jump
                        + "\nawait sleep(350)\n"
                        + "SEEN.search = [deletedOnly.value, editedOnly.value, messageSearchQuery.value]\n"
                        + "SEEN.filteredRows = messages.value.filter((m) => m.filtered).length\n"
                        + "SEEN.bottom = VIEW_CALLS.includes('bottom')",
                    )
                    self.assertEqual(out["seen"]["search"], [False, False, ""])
                    self.assertEqual(out["seen"]["filteredRows"], 0, "the filter's rows stayed without the filter")
                    # The jump places the view: the rebuilt timeline does not scroll it away.
                    self.assertFalse(out["seen"]["bottom"], "the rebuild scrolled away from the jump")
                    self.assertEqual(out["chat"], "target")
                    self.assertTrue(out["outlined"], "the jump did not land on its message")

    def test_a_view_change_that_keeps_the_pane_keeps_the_search_typed_in_it(self) -> None:
        # The reader types a chat search, and within the 300 ms debounce leaves
        # a forum's topic list in the sidebar, or opens one. The pane stays, so
        # the search being typed in it runs: the query never stays in the field
        # over the previous query's hits.
        for name, change in (
            ("topics' Back", "navigateBackToChats()"),
            ("a forum's topic list", "void selectChat(CHATS.forum)"),
        ):
            with self.subTest(name):
                out = self._run(
                    "",
                    "selectedChat.value = CHATS.target\nmessages.value = [{ id: 43 }, { id: 42 }]\n"
                    + "navStack.value.push({ type: 'topics', chatRef: 'forum' })\nchatSearchOpen.value = true\n"
                    + "HITS = [{ id: 42 }]\nmessageSearchQuery.value = 'lantern'\nonMessageSearchInput()\n"
                    + change
                    + "\nawait sleep(350)\n"
                    + "SEEN.search = [messageSearchQuery.value, chatSearchHits.value.length, messageSearchTotal.value]",
                )
                self.assertEqual(out["chat"], "target")
                self.assertEqual(out["seen"], {"search": ["lantern", 1, 1]})

    def test_leaving_for_the_chat_list_abandons_the_link(self) -> None:
        # The phone's Back button while the window loads. A refresh must not
        # reopen the chat, and a failed window must not reopen it either.
        for name, window in (
            ("window answers", ""),
            ("window fails", "WINDOW = () => ({ ok: false, status: 500 })"),
        ):
            with self.subTest(name):
                out = self._run(
                    "WINDOW_MS = 30\n" + window,
                    "const link = openLinkedMessage()\nawait sleep(10)\ncloseChat()\nawait link\nawait sleep(40)",
                )
                self.assertIsNone(out["chat"])
                self.assertIsNone(out["link"])
                self.assertFalse(out["held"])
                # The window of the closed chat neither fills the pane nor toasts.
                self.assertEqual(out["rows"], 0)
                self.assertEqual(out["toasts"], [])

    def test_leaving_a_link_from_its_guard_entry_drops_it(self) -> None:
        # The reader picks another chat while the browser is on the Back guard
        # entry, which the link's chat armed as it showed.
        out = self._run(
            "WINDOW_MS = 30",
            "const link = openLinkedMessage()\nawait sleep(10)\n"
            + "location = new URL('https://archive.example/?keep=1#frag')  // the guard entry\n"
            + "await selectChat(CHATS.other)\nawait link",
        )
        self.assertIsNone(out["link"])
        self.assertEqual(out["chat"], "other")

    def test_leaving_a_link_kept_for_a_retry_from_its_guard_entry_drops_it(self) -> None:
        # The link failed on the way and stays for a retry: its window (or the
        # forum's topic lookup) and the missing-message probe both fail.
        # Leaving from the guard entry (the header Back, or the topic list's
        # Back) must drop it, or a refresh reopens it.
        for name, url, setup, leave in (
            (
                "header Back on a chat",
                "?chat=target&msg=42&keep=1#frag",
                "WINDOW = () => ({ ok: false, status: 500 })\nPROBE = () => ({ ok: false, status: 502 })",
                "closeChat()",
            ),
            (
                "topic list Back on a forum",
                "?chat=forum&msg=42&keep=1#frag",
                "PROBE = () => ({ ok: false, status: 502 })",
                "navigateBackToChats()",
            ),
        ):
            with self.subTest(name):
                out = self._run(
                    f"location = new URL('https://archive.example/{url}')\n{setup}",
                    "await openLinkedMessage()\nSEEN.kept = heldLink\n"
                    + "location = new URL('https://archive.example/?keep=1#frag')  // the guard entry\n"
                    + f"{leave}",
                )
                chat = url.split("=")[1].split("&")[0]
                self.assertEqual(out["seen"], {"kept": {"chat": chat, "msg": "42"}})
                self.assertIsNone(out["link"])
                self.assertEqual(out["url"], "?keep=1#frag")

    def test_leaving_a_linked_forum_topic_list_abandons_the_link(self) -> None:
        # The topic-list header's Back while the forum lookup still runs: the
        # lookup must not open the topic when it answers, and a refresh must not
        # reopen the link.
        out = self._run(
            "location = new URL('https://archive.example/?chat=forum&msg=42&keep=1#frag')\nPROBE_MS = 30",
            "const link = openLinkedMessage()\nawait sleep(10)\nnavigateBackToChats()\nawait link\nawait sleep(40)",
        )
        self.assertEqual([out["nav"], out["topic"]], ["chatList", None])
        self.assertEqual(out["windows"], [])
        self.assertEqual(out["toasts"], [])
        self.assertIsNone(out["link"])

    def test_the_back_button_leaves_through_close_chat(self) -> None:
        # The chat header's Back button (phones), compiled and clicked: in a topic
        # it closes the topic through closeTopic, so the topic list shows,
        # anywhere else it leaves the chat through closeChat.
        start = self.html.index(''':aria-label="t('Back')" @click="closeChatFromHeader()"''')
        tag = self.html[self.html.rindex("<button", 0, start) : self.html.index(">", start) + 1]
        program = (
            _VUE_RUNTIME
            + """
const CALLS = []
const clicks = {}
const currentNav = { value: null }
const showMediaGallery = { value: false }
const navigateBack = () => CALLS.push('navigateBack')
const closeTopic = () => CALLS.push('closeTopic')
const closeChat = () => CALLS.push('closeChat')
"""
            + _setup_slice(self.html, "const closeChatFromHeader = () =>")
            + f"""
for (const [name, nav] of [['in a topic', {{ type: 'chat', topicId: 7 }}], ['in a chat', {{ type: 'chat' }}]]) {{
    CALLS.length = 0
    currentNav.value = nav
    const root = mount({json.dumps("<div>" + tag + "</button></div>")}, () => ({{ closeChatFromHeader, t: key => key }}))
    walk(root).find((n) => n.tag === 'button').props.onClick()
    clicks[name] = [...CALLS]
}}
console.log(JSON.stringify(clicks))
"""
        )
        out = _run_setup_program(self.html, (), program, "")
        self.assertEqual(out, {"in a topic": ["closeTopic"], "in a chat": ["closeChat"]})

    def test_a_failed_window_reloads_the_chat_and_keeps_the_link(self) -> None:
        # The reload is the link's own pick: the pane gets the newest page, and
        # the link stays held so a refresh retries the message.
        out = self._run("WINDOW = () => ({ ok: false, status: 500 })", "await openLinkedMessage()")
        self.assertEqual(out["chat"], "target")
        self.assertEqual(out["rows"], 2)
        self.assertEqual(out["link"], {"chat": "target", "msg": "42"})
        self.assertEqual(out["toasts"], ["Could not load messages around that message"])

    def test_a_missing_message_answer_after_the_reader_left_stays_quiet(self) -> None:
        out = self._run(
            "WINDOW = () => ({ ok: false, status: 500 })\nPROBE_MS = 30\nPROBE = () => ({ ok: true, json: async () => [] })",
            "const link = openLinkedMessage()\nawait sleep(10)\nawait selectChat(CHATS.other)\nawait link\nawait sleep(40)",
        )
        self.assertEqual(out["chat"], "other")
        self.assertEqual(out["toasts"], ["Could not load messages around that message"])
        self.assertIsNone(out["link"])

    def test_a_forum_probe_failure_after_the_reader_left_stays_quiet(self) -> None:
        out = self._run(
            "location = new URL('https://archive.example/?chat=forum&msg=42&keep=1#frag')\nPROBE_MS = 30\n"
            + "PROBE = () => { throw new TypeError('offline') }",
            "const link = openLinkedMessage()\nawait sleep(10)\n"
            + "await selectTopic(CHATS.forum, TOPICS.forum[0])\nawait link\nawait sleep(40)",
        )
        self.assertEqual([out["chat"], out["topic"]], ["forum", 1])
        self.assertEqual(out["toasts"], [])
        self.assertIsNone(out["link"])

    def test_a_forum_probe_server_error_after_the_reader_left_stays_quiet(self) -> None:
        out = self._run(
            "location = new URL('https://archive.example/?chat=forum&msg=42&keep=1#frag')\nPROBE_MS = 30\n"
            + "PROBE = () => ({ ok: false, status: 502 })",
            "const link = openLinkedMessage()\nawait sleep(10)\n"
            + "await selectTopic(CHATS.forum, TOPICS.forum[0])\nawait link\nawait sleep(40)",
        )
        self.assertEqual([out["chat"], out["topic"]], ["forum", 1])
        self.assertEqual(out["toasts"], [])
        self.assertIsNone(out["link"])

    def test_a_forum_probe_answer_read_after_the_reader_left_opens_no_topic(self) -> None:
        # The reader leaves while the probe's body is still on its way.
        out = self._run(
            "location = new URL('https://archive.example/?chat=forum&msg=42&keep=1#frag')\n"
            + "PROBE = () => ({ ok: true, json: async () => { await sleep(30); return [{ id: 42, reply_to_top_id: 7 }] } })",
            "const link = openLinkedMessage()\nawait sleep(10)\nawait selectChat(CHATS.other)\nawait link\nawait sleep(40)",
        )
        self.assertEqual([out["chat"], out["topic"]], ["other", None])
        self.assertEqual(out["windows"], [])
        self.assertIsNone(out["link"])

    def test_a_chat_link_the_reader_leaves_is_dropped(self) -> None:
        out = self._run(
            "location = new URL('https://archive.example/?chat=target&keep=1#frag')\nLOOKUP_MS = 30",
            "const link = openLinkedMessage()\nawait sleep(10)\nawait selectChat(CHATS.other)\nawait link\nawait sleep(40)",
        )
        self.assertEqual(out["chat"], "other")
        self.assertIsNone(out["link"])
        self.assertEqual(out["url"], "?keep=1#frag")

    def test_picking_the_linked_chat_again_ends_the_outline(self) -> None:
        out = self._run("", "await openLinkedMessage()\nSEEN.before = isJumpTarget(42)\nawait selectChat(CHATS.target)")
        self.assertEqual([out["seen"]["before"], out["outlined"]], [True, False])

    def test_a_later_jump_to_the_same_message_is_an_ordinary_jump(self) -> None:
        # Once the link is done, a reply quote to the same message scrolls
        # smoothly like every other jump, with no hold.
        out = self._run(
            "",
            "await openLinkedMessage()\nconst held = OBSERVERS.size > 0\nstopHoldingJumpTarget()  // the reader scrolls\n"
            + "await scrollToMessage(42)\nSEEN.smooth = SMOOTH\nSEEN.held = [held, OBSERVERS.size > 0]",
        )
        self.assertEqual(out["seen"], {"smooth": [{"behavior": "smooth", "block": "center"}], "held": [True, False]})

    def test_a_forum_link_to_a_message_the_archive_lacks_says_so_once(self) -> None:
        out = self._run(
            "location = new URL('https://archive.example/?chat=forum&msg=99999&keep=1#frag')\n"
            + "PROBE = () => ({ ok: true, json: async () => [] })",
            "await openLinkedMessage()",
        )
        self.assertEqual(out["toasts"], ["Linked message unavailable"])
        self.assertIsNone(out["link"])
        self.assertEqual(out["windows"], [])

    def test_a_forum_link_stays_held_after_a_server_error(self) -> None:
        out = self._run(
            "location = new URL('https://archive.example/?chat=forum&msg=42&keep=1#frag')\n"
            + "PROBE = () => ({ ok: false, status: 502 })",
            "await openLinkedMessage()",
        )
        self.assertEqual(out["toasts"], ["Could not locate that topic"])
        self.assertEqual(out["link"], {"chat": "forum", "msg": "42"})

    def test_a_reload_never_reopens_a_link_the_reader_left(self) -> None:
        # The linked chat shows and arms the Back guard on top of the entry the
        # page loaded on. The reader then picks another chat, either after the
        # link opened or while its window still loads, and reloads. Startup
        # steps off the guard onto the entry under it. The link must not open
        # again from there, nor from the guard entry itself.
        for name, leave_while_loading in (("after it opened", False), ("while it loaded", True)):
            for landing in ("the entry under the guard", "the guard entry"):
                with self.subTest(name, landing=landing):
                    leave = "await selectChat(CHATS.other)\n"
                    out = self._run(
                        "WINDOW_MS = 30",
                        "const link = openLinkedMessage()\nawait sleep(10)\n"
                        + "const underGuard = location.href\n"
                        + "const guardEntry = 'https://archive.example/?keep=1#frag'\n"
                        + "location = new URL(guardEntry)\n"
                        + (leave if leave_while_loading else "")
                        + "await link\n"
                        + ("" if leave_while_loading else leave)
                        + "SEEN.before = [selectedChat.value.ref, WINDOWS.length]\n"
                        + "selectedChat.value = null  // a new page\n"
                        + f"reload({'underGuard' if landing.startswith('the entry') else 'guardEntry'})\n"
                        + "await openLinkedMessage()\nawait sleep(40)",
                    )
                    self.assertEqual(out["seen"]["before"], ["other", 1])
                    self.assertIsNone(out["chat"], "the reload reopened the link")
                    self.assertEqual(len(out["windows"]), 1)
                    self.assertIsNone(out["link"])

    def test_a_reload_retries_a_link_kept_for_a_retry(self) -> None:
        # The window and the missing-message probe both fail, so the link stays
        # held. A reload retries it, whichever entry the reload lands on first:
        # the guard entry, or the entry under it once startup stepped off the
        # guard.
        for landing in ("the entry under the guard", "the guard entry"):
            with self.subTest(landing=landing):
                out = self._run(
                    "WINDOW = () => ({ ok: false, status: 500 })\nPROBE = () => ({ ok: false, status: 502 })",
                    "const underGuard = location.href\n"
                    + "const guardEntry = 'https://archive.example/?keep=1#frag'\n"
                    + "await openLinkedMessage()\nSEEN.kept = heldLink\n"
                    + "selectedChat.value = null  // a new page\n"
                    + "WINDOW = () => ({ ok: true, json: async () => [{ id: 42 }, { id: 41 }, { id: 40 }] })\n"
                    + f"reload({'underGuard' if landing.startswith('the entry') else 'guardEntry'})\n"
                    + "await openLinkedMessage()",
                )
                self.assertEqual(out["chat"], "target", "the reload lost the link kept for a retry")
                self.assertEqual(out["windows"], [["target", None, 42], ["target", None, 42]])
                self.assertEqual(out["seen"], {"kept": {"chat": "target", "msg": "42"}})
                self.assertTrue(out["outlined"])
                self.assertIsNone(out["link"])


# A pane over rows with fixed content offsets: a row's top on screen is its
# offset minus the pane's scrollTop. RESIZE is the live observer callback, null
# once disconnected. MUTATE serves an older template that also watched the rows.
_CENTER_PRELUDE = """
const print = console.log
const ref = (value) => ({ value })
const selectedChat = ref({ ref: 'r7' })
let viewEpoch = 0
const sortedMessages = { value: [{ id: 42 }] }
const openDeletedMessages = { value: {} }
const isDeletedFolded = () => false
const deletedKey = () => ''
const nextTick = (fn) => Promise.resolve().then(fn)
const SMOOTH = []
const makeNode = (offset, height) => ({
    offset, height, dataset: { msgId: '42' }, querySelector: () => null,
    getBoundingClientRect() { return { top: this.offset - pane.scrollTop, height: this.height } },
    scrollIntoView: (options) => SMOOTH.push(options),
})
let node = makeNode(1000, 100)
const below = makeNode(1200, 80)
const rows = [below, node]
const pane = {
    scrollTop: 0, clientHeight: 400, children: rows,
    getBoundingClientRect: () => ({ top: 0 }),
    contains: () => true,
}
const messagesContainer = { value: pane }
const findMessageElement = () => node
const OBSERVED = new Set()
let RESIZE = null
let MUTATE = null
// A size change reaches the hold only for an element it observes.
const resize = (el) => { if (RESIZE && OBSERVED.has(el)) RESIZE([]) }
class ResizeObserver {
    constructor(cb) { RESIZE = cb }
    observe(el) { OBSERVED.add(el) }
    disconnect() { RESIZE = null }
}
class MutationObserver {
    constructor(cb) { MUTATE = cb }
    observe() {}
    disconnect() { MUTATE = null }
}
let REDUCED = false
const LISTENERS = []
const window = {
    matchMedia: () => ({ matches: REDUCED }),
    addEventListener: (name, fn, options) => { LISTENERS.push({ name, fn, options }) },
}
const input = (name) => {
    for (const l of LISTENERS) if (l.name === name && !l.options.signal.aborted) l.fn()
}
// An input that a handler on the way stopped (Escape in the date picker): it
// reaches window only in the capture phase.
const stoppedInput = (name) => {
    for (const l of LISTENERS) if (l.name === name && l.options.capture && !l.options.signal.aborted) l.fn()
}
const TIMERS = []
const setTimeout = (fn, ms) => { TIMERS.push({ fn, ms }); return TIMERS.length }
const clearTimeout = () => {}
"""


@unittest.skipUnless(NODE, "node is required to execute the helpers")
class TestALinkHoldsItsTargetCentered(unittest.TestCase):
    """A link lands on its target at once and keeps it centered while the page settles."""

    @classmethod
    def setUpClass(cls) -> None:
        cls.html = INDEX_HTML.read_text(encoding="utf-8")

    def _run(self, drive: str) -> dict:
        html = self.html
        prelude = "\n".join(
            (
                _CENTER_PRELUDE,
                _setup_slice(html, "const JUMP_OUTLINE_MS = "),
                _setup_slice(html, "const jumpTarget = ref(null)"),
                _setup_slice(html, "const markJumpTarget = (msgId) =>"),
                _setup_slice(html, "const isJumpTarget = (msgId) =>"),
                _optional(html, "const findJumpTarget = (msgId) =>", ""),
                _optional(html, "const centerJumpTarget = (msgId) =>", ""),
                _optional(html, "const JUMP_HOLD_MS = ", ""),
                _optional(html, "const holdJumpTarget = (msgId) =>", "const holdJumpTarget = () => {}"),
            )
        )
        epilogue = (
            "(async () => {\nconst seen = {}\n"
            + drive
            + "\nprint(JSON.stringify(seen))\nprocess.exit(0)\n})().catch((e) => { console.error(e); process.exit(1) })"
        )
        return _run_setup_program(
            html, ("const scrollToMessage = (msgId, instant = false, hold = false) =>",), prelude, epilogue
        )

    def test_late_layout_keeps_the_target_centered_until_the_reader_scrolls(self) -> None:
        for reduced in (False, True):
            with self.subTest(reduced_motion=reduced):
                out = self._run(
                    f"""REDUCED = {str(reduced).lower()}
seen.found = await scrollToMessage(42, false, true)
seen.smooth = SMOOTH.length
seen.landed = pane.scrollTop
// A picture in a row below the target gets its size and pushes the target.
node.offset = 1300
below.offset = 1500
resize(below)
seen.afterRowResize = pane.scrollTop
// Vue draws the target anew: a new node, found by its id. Then the pane gets
// shorter (a bar opens above it).
node = makeNode(1500, 100)
rows[1] = node
pane.clientHeight = 300
resize(pane)
seen.afterPaneResize = pane.scrollTop
// The reader scrolls: the hold ends at once.
input('wheel')
seen.live = RESIZE !== null
seen.outlined = isJumpTarget(42)""",
                )
                self.assertEqual(
                    out,
                    {
                        "found": True,
                        "smooth": 0,
                        "landed": 850,
                        "afterRowResize": 1150,
                        "afterPaneResize": 1400,
                        "live": False,
                        "outlined": True,
                    },
                )

    def test_a_link_to_an_album_member_centers_its_picture(self) -> None:
        out = self._run(
            """const picture = { getBoundingClientRect: () => ({ top: 1100 - pane.scrollTop, height: 50 }) }
node.querySelector = (selector) => (selector === '[data-album-message-id="42"]' ? picture : null)
await scrollToMessage(42, false, true)
seen.pictureTop = picture.getBoundingClientRect().top""",
        )
        # The middle of a 400 px pane, for a 50 px picture.
        self.assertEqual(out, {"pictureTop": 175})

    def test_a_target_taller_than_the_pane_lands_with_its_top_at_the_top(self) -> None:
        out = self._run(
            """node = makeNode(1000, 1000)
rows[1] = node
await scrollToMessage(42, false, true)
seen.top = node.getBoundingClientRect().top""",
        )
        self.assertEqual(out, {"top": 0})

    def test_every_kind_of_reader_input_and_the_time_limit_end_the_hold(self) -> None:
        for end in ("touchstart", "pointerdown", "keydown", "timer"):
            with self.subTest(end):
                stop = "TIMERS.find((t) => t.ms === 8000).fn()" if end == "timer" else f"input('{end}')"
                out = self._run(
                    "await scrollToMessage(42, false, true)\n"
                    + f"seen.before = RESIZE !== null\n{stop}\n"
                    + "seen.after = RESIZE !== null",
                )
                self.assertEqual(out, {"before": True, "after": False})

    def test_a_key_stopped_on_its_way_still_ends_the_hold(self) -> None:
        out = self._run(
            "await scrollToMessage(42, false, true)\n"
            + "seen.before = RESIZE !== null\nstoppedInput('keydown')\nseen.after = RESIZE !== null",
        )
        self.assertEqual(out, {"before": True, "after": False})

    def test_other_jumps_keep_their_smooth_scroll(self) -> None:
        out = self._run(
            "seen.found = await scrollToMessage(42)\nseen.smooth = SMOOTH\n"
            + "seen.scrollTop = pane.scrollTop\nseen.held = RESIZE !== null",
        )
        self.assertEqual(
            out, {"found": True, "smooth": [{"behavior": "smooth", "block": "center"}], "scrollTop": 0, "held": False}
        )
