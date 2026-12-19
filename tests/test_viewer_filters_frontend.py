"""Viewer display filters: hide messages with pending media, hide service messages.

Both switches are per-browser and default to off. With both off the viewer sends
no extra query parameter, inserts live frames as before and never shows the
notice. With a switch on, every timeline, search and count request carries the
same flag, live frames wait for the filtered poll, and a response header opens a
three-second notice once.

The helpers are EXECUTED under node, lifted verbatim from the template, so a
broken rule fails here and not only in a browser.
"""

import json
import re

from test_frontend_audit_fixes import (
    INDEX_HTML,
    _extract_const_arrow_function,
    _run_node,
    _without_comments,
)

HTML = INDEX_HTML.read_text(encoding="utf-8")
I18N_ROOT = INDEX_HTML.parent.parent / "static" / "i18n"
NEW_KEYS = (
    "Hide messages with pending media",
    "Hide service messages",
    "On",
    "Some messages are hidden by your viewer settings.",
)


def _lift(name: str, *, asynchronous: bool = False) -> str:
    return _extract_const_arrow_function(HTML, name, asynchronous=asynchronous)


def _flag_program() -> str:
    return "\n".join(
        (
            _lift("readViewerFilterFlag"),
            _lift("writeViewerFilterFlag"),
        )
    )


_STORAGE = r"""
const makeStorage = (initial) => {
    const data = { ...initial }
    return {
        data,
        getItem: (key) => Object.prototype.hasOwnProperty.call(data, key) ? data[key] : null,
        setItem: (key, value) => { data[key] = String(value) },
        removeItem: (key) => { delete data[key] },
    }
}
const assert = (cond, msg) => { if (!cond) throw new Error(msg) }
"""


def test_vue_destructure_provides_on_before_unmount() -> None:
    line = next(row for row in HTML.splitlines() if "const { createApp," in row)
    assert "onBeforeUnmount" in line, line
    assert "onBeforeUnmount(clearPendingMediaNoticeTimer)" in HTML


def test_switches_default_to_off_and_round_trip() -> None:
    script = (
        _STORAGE
        + "let localStorage = makeStorage({})\n"
        + _flag_program()
        + r"""
assert(readViewerFilterFlag('viewerHidePendingMedia') === false, 'fresh storage must read off')
localStorage = makeStorage({ viewerHidePendingMedia: '1', viewerHideServiceMessages: '0' })
assert(readViewerFilterFlag('viewerHidePendingMedia') === true, "'1' must read on")
assert(readViewerFilterFlag('viewerHideServiceMessages') === false, "'0' must read off")
localStorage = makeStorage({ viewerHidePendingMedia: 'yes' })
assert(readViewerFilterFlag('viewerHidePendingMedia') === false, 'only 1 turns a filter on')
writeViewerFilterFlag('viewerHidePendingMedia', true)
assert(localStorage.data.viewerHidePendingMedia === '1', 'on stores 1')
writeViewerFilterFlag('viewerHidePendingMedia', false)
assert(localStorage.data.viewerHidePendingMedia === '0', 'off stores 0')
localStorage = { getItem() { throw new Error('blocked') }, setItem() { throw new Error('blocked') } }
assert(readViewerFilterFlag('viewerHidePendingMedia') === false, 'blocked storage must read off')
writeViewerFilterFlag('viewerHidePendingMedia', true)
"""
    )
    _run_node(script)


def test_no_query_flags_while_both_switches_are_off() -> None:
    script = (
        _STORAGE
        + "const hidePendingMedia = { value: false }\n"
        + "const hideServiceMessages = { value: false }\n"
        + _lift("viewerFilterParams")
        + r"""
assert(viewerFilterParams() === '', 'off must add nothing')
hidePendingMedia.value = true
assert(viewerFilterParams() === '&hide_pending_media=1', viewerFilterParams())
hideServiceMessages.value = true
assert(viewerFilterParams() === '&hide_pending_media=1&hide_service=1', viewerFilterParams())
hidePendingMedia.value = false
assert(viewerFilterParams() === '&hide_service=1', viewerFilterParams())
"""
    )
    _run_node(script)


def test_notice_opens_once_for_three_seconds_and_resets() -> None:
    names = (
        "clearPendingMediaNoticeTimer",
        "hidePendingMediaNotice",
        "resetPendingMediaNotice",
        "showPendingMediaNoticeOnce",
        "syncPendingMediaNotice",
    )
    script = (
        _STORAGE
        + r"""
const hidePendingMedia = { value: false }
const pendingMediaHidden = { value: false }
const pendingMediaNoticeVisible = { value: false }
const PENDING_MEDIA_NOTICE_MS = 3000
let pendingMediaNoticeTimer = null
const timers = []
const setTimeout = (fn, ms) => { timers.push({ fn, ms, live: true }); return timers.length }
const clearTimeout = (id) => { if (timers[id - 1]) timers[id - 1].live = false }
const response = (value) => ({ headers: { get: (name) => name === 'x-viewer-pending-media-hidden' ? value : null } })
"""
        + "\n".join(_lift(name) for name in names)
        + r"""
syncPendingMediaNotice(response('1'))
assert(!pendingMediaNoticeVisible.value && timers.length === 0, 'switch off: header is ignored')
hidePendingMedia.value = true
syncPendingMediaNotice(response('1'))
assert(pendingMediaNoticeVisible.value && pendingMediaHidden.value, 'header opens the notice')
assert(timers.length === 1 && timers[0].ms === 3000, 'one three-second timer')
syncPendingMediaNotice(response('1'))
assert(timers.length === 1, 'a repeat poll must not start a second timer')
timers[0].fn()
assert(!pendingMediaNoticeVisible.value && pendingMediaHidden.value, 'timer closes the notice, flag stays')
syncPendingMediaNotice(response('1'))
assert(!pendingMediaNoticeVisible.value && timers.length === 1, 'still hidden: no reopen')
syncPendingMediaNotice(response(null))
assert(!pendingMediaHidden.value, 'no header resets the flag')
syncPendingMediaNotice(response('1'))
assert(pendingMediaNoticeVisible.value && timers.length === 2, 'a new hidden range opens it again')
resetPendingMediaNotice()
assert(!pendingMediaNoticeVisible.value && !timers[1].live, 'reset clears the notice and its timer')
"""
    )
    _run_node(script)


def test_show_all_clears_both_switches_in_one_reload() -> None:
    script = (
        _STORAGE
        + r"""
let localStorage = makeStorage({})
const hidePendingMedia = { value: true }
const hideServiceMessages = { value: true }
const HIDE_PENDING_MEDIA_KEY = 'viewerHidePendingMedia'
const HIDE_SERVICE_MESSAGES_KEY = 'viewerHideServiceMessages'
let reloads = 0
const refreshTimelineAfterViewerFilter = async () => { reloads++ }
"""
        + _lift("writeViewerFilterFlag")
        + "\n"
        + _lift("applyViewerFilters", asynchronous=True)
        + r"""
;(async () => {
    await applyViewerFilters({ pending: false, service: false })
    assert(reloads === 1, `one reload, got ${reloads}`)
    assert(!hidePendingMedia.value && !hideServiceMessages.value, 'both off')
    assert(localStorage.data.viewerHidePendingMedia === '0', 'pending stored off')
    assert(localStorage.data.viewerHideServiceMessages === '0', 'service stored off')
    await applyViewerFilters({ pending: false, service: false })
    assert(reloads === 1, 'no change, no reload')
    await applyViewerFilters({ pending: true, service: false })
    assert(reloads === 2 && hidePendingMedia.value, 'one switch on reloads once')
})().catch((e) => { console.error(e); process.exit(1) })
"""
    )
    _run_node(script)


def test_switch_change_asks_an_open_chat_search_again() -> None:
    script = (
        _STORAGE
        + r"""
const calls = []
const selectedChat = { value: { ref: 'r7' } }
let chatVersion = 0, chatSearchHitsSeq = 0, messageSearchCountSeq = 0, messageSearchNavSeq = 0
const showPinnedOnly = { value: false }
const loading = { value: true }
const messages = { value: [1] }
const messageSearchIndex = { value: 5 }
let filterOn = false
let searchOn = false
const messageFilterOn = () => filterOn
const messageSearchActive = () => searchOn
const resetPendingMediaNotice = () => calls.push('reset')
const stopMessageRefresh = () => calls.push('stop')
const resetMessagePagination = () => calls.push('page')
const loadMessages = async () => {
    if (filterOn) assert(messageSearchIndex.value === 0, "reset the selected result before loading")
    assert(chatSearchHitsSeq === chatVersion && messageSearchCountSeq === chatVersion &&
        messageSearchNavSeq === chatVersion, 'invalidate every search request before loading')
    calls.push('load')
}
const nextTick = async () => {}
const scrollToBottom = () => calls.push('bottom')
const setupMessagesScrollObserver = () => calls.push('observe')
const startMessageRefresh = () => calls.push('poll')
const loadMessageSearchTotal = async () => { calls.push('count') }
const startChatSearch = async () => { calls.push('search') }
"""
        + _lift("refreshTimelineAfterViewerFilter", asynchronous=True)
        + r"""
;(async () => {
    await refreshTimelineAfterViewerFilter()
    assert(!calls.includes('count') && !calls.includes('search'), 'no search open: timeline only')
    assert(calls.includes('load') && calls.includes('poll'), 'timeline reloads and polls')
    assert(messages.value.length === 0 && loading.value === false, 'window reset')
    calls.length = 0
    filterOn = true
    await refreshTimelineAfterViewerFilter()
    assert(calls.includes('count') && !calls.includes('search'), 'deleted/edited list recounts')
    calls.length = 0
    filterOn = false
    searchOn = true
    await refreshTimelineAfterViewerFilter()
    assert(calls.includes('search') && !calls.includes('count'), 'text search asks again')
    calls.length = 0
    selectedChat.value = null
    await refreshTimelineAfterViewerFilter()
    assert(calls.join() === 'reset', 'no chat: only the notice resets')
})().catch((e) => { console.error(e); process.exit(1) })
"""
    )
    _run_node(script)


def test_every_timeline_request_carries_the_switches() -> None:
    code = _without_comments(HTML)
    for fn in ("checkForNewMessages", "loadMessages", "loadNewerMessages"):
        body = _without_comments(_lift(fn, asynchronous=True))
        fetches = re.findall(r"/api/chats/\$\{encodeURIComponent\([^)]*\)\}/messages\?[^`]*`", body)
        assert fetches, fn
        for url in fetches:
            assert "${viewerFilterParams()}" in url, (fn, url)
        assert "syncPendingMediaNotice(res)" in body, fn
    for fn in ("loadChatSearchHitsPage", "loadMessageSearchTotal"):
        body = _without_comments(_lift(fn, asynchronous=True))
        assert "params.set('hide_pending_media', '1')" in body, fn
        assert "params.set('hide_service', '1')" in body, fn
    assert "x-viewer-pending-media-hidden" in code


def test_notice_sync_runs_after_the_stale_response_checks() -> None:
    for fn in ("checkForNewMessages", "loadMessages", "loadNewerMessages"):
        body = _without_comments(_lift(fn, asynchronous=True))
        parse = body.index("await res.json()")
        sync = body.index("syncPendingMediaNotice(res)")
        assert sync > parse, f"{fn}: a stale response could set the notice on the next view"


def test_live_frames_wait_for_the_filtered_poll() -> None:
    body = _without_comments(_lift("handleWebSocketMessage"))
    case = body[body.index("case 'new_message':") :]
    guard = "if (hidePendingMedia.value || (hideServiceMessages.value && serviceActionType(data.message)))"
    assert guard in case
    assert case.index(guard) < case.index("viewingPinnedWindow.value || messageFilterOn() || messageSearchActive()")


def test_filter_code_calls_only_names_the_template_declares() -> None:
    for name in (
        "readViewerFilterFlag",
        "writeViewerFilterFlag",
        "viewerFilterParams",
        "syncPendingMediaNotice",
        "resetPendingMediaNotice",
        "refreshTimelineAfterViewerFilter",
        "applyViewerFilters",
        "serviceActionType",
        "setupMessagesScrollObserver",
        "scrollToBottom",
        "resetMessagePagination",
        "startMessageRefresh",
        "stopMessageRefresh",
        "loadMessageSearchTotal",
        "startChatSearch",
    ):
        assert re.search(rf"\bconst {name} = ", HTML), name
    for absent in ("cancelInitialWindowPrefetch", "scheduleInitialWindowPrefetch", "readDefaultOnFlag"):
        assert absent not in HTML, absent


def test_template_uses_exported_names() -> None:
    for name in (
        "hidePendingMedia",
        "pendingMediaNoticeVisible",
        "toggleHidePendingMedia",
        "hideServiceMessages",
        "toggleHideServiceMessages",
        "showAllViewerMessages",
    ):
        assert re.search(rf"^\s+{name},$", HTML, re.M), name
    assert 'aria-labelledby="menu-hide-pending-media-label"' in HTML
    assert 'aria-labelledby="menu-hide-service-messages-label"' in HTML


def test_new_strings_are_translated_in_every_dictionary() -> None:
    languages = json.loads((I18N_ROOT / "languages.json").read_text(encoding="utf-8"))
    for code in ["en", *(row["code"] for row in languages)]:
        data = json.loads((I18N_ROOT / f"{code}.json").read_text(encoding="utf-8"))
        for key in NEW_KEYS + ("Off", "Show all messages"):
            assert isinstance(data.get(key), str) and data[key].strip(), (code, key)


def test_filtered_poll_recovers_bursts_and_rechecks_only_edited_rows() -> None:
    script = (
        _STORAGE
        + r"""
const selectedChat = { value: { ref: 'r7' } }
const messages = { value: [] }, pinnedMessages = { value: [] }, messagesContainer = {}
const hidePendingMedia = { value: true }, hideServiceMessages = { value: true }
const notificationPermission = { value: 'denied' }, viewingPinnedWindow = { value: false }
const unseenMessageCount = { value: 0 }, mediaRevision = { value: 0 }
const messageFilterOn = () => false, messageSearchActive = () => false
const viewerFilterParams = () => '&hide_pending_media=1&hide_service=1'
const messageBelongsToCurrentTopic = () => true, activeTopicId = () => 4
const messageIdKey = m => String(m.id), syncPendingMediaNotice = () => {}
const newestLoadedMessageId = () => messages.value.length ? Math.max(...messages.value.map(m => m.id)) : null
const sortedLoadedMessages = () => [...messages.value].sort((a,b) => b.id - a.id)
const oldestMessageFrom = rows => rows.at(-1) ?? null, compareMessagesDesc = (a,b) => b.id - a.id
const nextTick = async () => {}, isNearMessageBottom = () => false
const upsertMessages = rows => {
    for (const row of rows) if (!messages.value.some(m => m.id === row.id)) messages.value.push(row)
}
const clearMessageVersionsCache = () => {}, isVersionsPanelOpenFor = () => false, isEditPeekFor = () => false
let chatVersion = 1, isRefreshing = false, deferredArrival = null, fail = false, calls = 0
const range = n => Array.from({length:n}, (_,i) => ({id:i+1,text:'plain '+(i+1)}))
const explicitJumpRows = new WeakSet()
let eligible = [], onSnapshot = null
const fetch = async url => {
    const params = new URL(url, 'https://example.invalid').searchParams
    assert(params.get('topic_id') === '4' && url.includes(viewerFilterParams()), 'retain topic and filters')
    const after = params.get('after_id')
    if (after != null) calls++
    const rows = after == null ? eligible.slice(-50) :
        eligible.filter(m => m.id > Number(after)).slice(0,Number(params.get('limit')))
    if (after == null && onSnapshot) onSnapshot()
    return {ok: !(fail && after !== null), json: async () => rows.reverse()}
}
"""
        + _lift("filteredArrivalGap", asynchronous=True)
        + "\n"
        + _lift("recheckEditedMedia", asynchronous=True)
        + "\n"
        + _lift("handleWebSocketMessage")
        + "\n"
        + _lift("checkForNewMessages", asynchronous=True)
        + r"""
;(async () => {
    for (const [loaded, last] of [[50,101], [0,167]]) {
        chatVersion++
        messages.value = range(loaded)
        unseenMessageCount.value = 0
        eligible = range(last).filter(m => loaded || m.id !== 77)
        for (const message of range(last).slice(loaded)) {
            handleWebSocketMessage({type:'new_message', chat_ref:'r7', message})
        }
        fail = true
        await checkForNewMessages()
        assert(messages.value.length === loaded && deferredArrival, 'failed page must leave the gap retryable')
        fail = false
        await checkForNewMessages()
        await checkForNewMessages()
        assert(messages.value.length === eligible.length && messages.value.some(m => m.id === 51), 'burst recovered')
        assert(eligible.every(row => messages.value.some(m => m.id === row.id && m.text === row.text)),
            'all eligible text-only arrivals, including ID 51, are rendered')
        if (!loaded) assert(!messages.value.some(m => m.id === 77), 'hidden row stays hidden')
        assert(unseenMessageCount.value === eligible.length-loaded, 'each visible arrival counted once')
    }
    assert(calls >= 6, 'forward pagination exercised')
    // A poll has read an empty page when a burst arrives behind one pending row.
    chatVersion++
    messages.value = []
    eligible = []
    unseenMessageCount.value = 0
    const arrive = message => handleWebSocketMessage({type:'new_message', chat_ref:'r7', message})
    arrive({id:1})
    onSnapshot = () => {
        onSnapshot = null
        eligible = range(102).slice(1)
        eligible.forEach(arrive)
    }
    await checkForNewMessages()
    assert(!messages.value.length && deferredArrival?.id === 1, 'preserve arrivals during the empty snapshot')
    await checkForNewMessages()
    await checkForNewMessages()
    assert(!deferredArrival && unseenMessageCount.value === 101, 'clear only the covered marker and count once')
    assert(messages.value.length === 101 && eligible.every(row => messages.value.some(m => m.id === row.id)),
        'recover the burst without displaying pending ID 1')
    const edit = {type:'edit', chat_ref:'r7', message_id:6, media:{downloaded:0}}
    eligible = []
    messages.value = [{id:6}]
    handleWebSocketMessage(edit)
    await new Promise(resolve => setImmediate(resolve))
    assert(messages.value.length === 0, 'sole edited row removed on an empty filtered result')
    messages.value = [{id:1},{id:6}]
    handleWebSocketMessage(edit)
    chatVersion++
    await new Promise(resolve => setImmediate(resolve))
    assert(messages.value.length === 2, 'stale result ignored')
    handleWebSocketMessage(edit)
    await new Promise(resolve => setImmediate(resolve))
    assert(messages.value.length === 1 && messages.value[0].id === 1, 'unrelated history retained')
})().catch(e => { console.error(e); process.exit(1) })
"""
    )
    _run_node(script)


def test_explicit_jump_rows_survive_edits_and_filtered_polls() -> None:
    script = (
        _STORAGE
        + r"""
const selectedChat = {value:{ref:'r7'}}, messages = {value:[]}, pinnedMessages = {value:[]}
const hidePendingMedia = {value:true}, viewingPinnedWindow = {value:false}, loading = {}, hasMoreNewer = {}
const explicitJumpRows = new WeakSet(), messageWindowIsContiguous = {}, messageHighlight = {}
const mediaRevision = {value:0}, unseenMessageCount = {value:0}, messagesContainer = {}
const messagesScrollObserver = null, messagesNewerObserver = null
const nextTick = async () => {}, setupMessagesScrollObserver = () => {}, startMessageRefresh = () => {}
const resetMessagePagination = () => {}, scrollToMessage = async () => true
const activeTopicId = () => null, viewerFilterParams = () => '&hide_pending_media=1'
const clearMessageVersionsCache = () => {}, isVersionsPanelOpenFor = () => false, isEditPeekFor = () => false
const messageFilterOn = () => false, messageSearchActive = () => false, isNearMessageBottom = () => false
const newestLoadedMessageId = () => messages.value[0]?.id, messageIdKey = row => String(row.id)
const sortedLoadedMessages = () => messages.value, oldestMessageFrom = rows => rows.at(-1)
const applied = []
const compareMessagesDesc = (a,b) => b.id-a.id, syncPendingMediaNotice = () => {}
const upsertMessages = rows => applied.push(...rows.map(m => m.id))
let viewEpoch = 0, chatVersion = 0, newestMessageId, isRefreshing = false, deferredArrival = null, detached, checks = 0
let verify = 'exists', probes = 0
const fetch = async url => {
    const params = new URL(url, 'https://example.invalid').searchParams
    const response = rows => ({ok:true, json:async () => rows})
    if (params.get('limit') === '1') {
        checks++
        return response([])
    }
    if (params.has('offset')) {
        if (params.has('hide_pending_media')) {
            if (['network','malformed','stale'].includes(verify))
                return response(Array.from({length:50}, (_,i) => ({id:59-i})))
            return response([{id:7},{id:5}])
        }
        probes++
        if (verify === 'network') throw new TypeError('offline')
        if (verify === 'stale') { chatVersion++; throw new TypeError('offline') }
        if (verify === 'malformed') return {ok:true, json:async () => JSON.parse('{')}
        if (verify === 'failed') return {ok:false}
        if (verify === 'switched') chatVersion++
        if (verify === 'outside') return response(Array.from({length:50}, (_,i) => ({id:100-i})))
        return response(verify === 'exists' ? [{id:7},{id:6},{id:5}] : [{id:7},{id:5}])
    }
    if (params.has('before_id')) return response([{id:6},{id:5}])
    if (params.get('after_id') === '7') return response([{id:9},{id:8}])
    return response(Array.from({length:detached ? 50 : 1}, (_,i) => ({id:7+i})).reverse())
}
"""
        + "\n".join(
            (
                _lift("loadMessagesAroundId", asynchronous=True),
                _lift("recheckEditedMedia", asynchronous=True),
                _lift("handleWebSocketMessage"),
                _lift("filteredArrivalGap", asynchronous=True),
                _lift("checkForNewMessages", asynchronous=True),
            )
        )
        + r"""
;(async () => {
    const edit = () => handleWebSocketMessage({type:'edit',chat_ref:'r7',message_id:6,new_text:'new caption'})
    for (detached of [true,false]) {
        assert(await loadMessagesAroundId(6), 'direct jump found its target')
        assert(viewingPinnedWindow.value === detached, 'exercise both detached and live windows')
        edit()
        await new Promise(resolve => setImmediate(resolve))
        await checkForNewMessages()
        assert(messages.value.find(m => m.id === 6)?.text === 'new caption', 'keep the updated jump target')
        assert(checks === 0, 'explicit target never requests a filtered recheck')
    }
    assert(probes === 1, 'one unfiltered check in the live window only')
    for (verify of ['failed', 'outside', 'switched']) {
        await checkForNewMessages()
        assert(messages.value.some(m => m.id === 6), 'no deletion on ambiguous or stale evidence')
    }
    for (verify of ['network', 'malformed', 'stale']) {
        applied.length = 0
        const previous = probes
        await checkForNewMessages()
        assert(probes === previous + 1, 'exercise the unfiltered existence probe')
        assert(messages.value.some(m => m.id === 6), 'a failed probe cannot prove deletion')
        const expected = verify === 'stale' ? [] : Array.from({length:52}, (_,i) => i+8)
        assert(applied.sort((a,b) => a-b).join() === expected.join(), verify + ': apply only current page and gap')
    }
    verify = 'gone'
    await checkForNewMessages()
    assert(!messages.value.some(m => m.id === 6), 'drop a jump target hard-deleted while disconnected')
    assert(messages.value.some(m => m.id === 7) && messages.value.some(m => m.id === 5), 'keep neighbors')
    assert(await loadMessagesAroundId(6, null, true), 'search jump reloads the same ID')
    edit()
    await new Promise(resolve => setImmediate(resolve))
    assert(checks === 1 && !messages.value.some(m => m.id === 6), 'search rows still obey display filters')
})().catch(e => { console.error(e); process.exit(1) })
"""
    )
    _run_node(script)
