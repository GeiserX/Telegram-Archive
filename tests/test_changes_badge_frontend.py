"""A failed sign-in check must be distinguishable from zero new changes."""

from test_frontend_audit_fixes import INDEX_HTML, _run_node


def test_changes_badge_reports_failure_and_recovers():
    html = INDEX_HTML.read_text(encoding="utf-8")
    start = html.index("const changesSeenKey =")
    end = html.index("const markChangesSeen =", start)
    _run_node(
        """
const assert = require('node:assert/strict')
const ref = value => ({ value })
const changesKinds = ref({ reaction: false })
const currentUsername = ref('Test User')
const localStorage = { getItem: () => null }
let fetch = async () => ({ ok: false, status: 500 })
"""
        + html[start:end]
        + """
;(async () => {
    await checkNewChanges()
    assert.equal(typeof changesBadgeError !== 'undefined' && changesBadgeError.value,
                 'Could not load the changes.', 'HTTP 500 must show a badge error')
    fetch = async () => ({ ok: true, json: async () => ({
        changes: [{ kind: 'edited', message_id: 123456789, date: '2026-01-01' }]
    }) })
    await checkNewChanges()
    assert.equal(changesBadgeError.value, '')
    assert.equal(changesUnseenCount.value, 1)
})().catch(error => { console.error(error); process.exitCode = 1 })
"""
    )
    assert 'v-if="changesBadgeError"' in html
