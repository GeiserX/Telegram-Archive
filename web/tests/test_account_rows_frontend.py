"""Which account and which sender a row belongs to, when one archive holds several accounts.

Account badges on message hits and chat rows, own messages and runs per
sending account, and the name of a row that has no sender.
"""

import json
import re

from page import INDEX_HTML
from test_frontend_audit_fixes import _extract_const_arrow_function, _run_node
from test_linked_message_frontend import _VUE_RUNTIME
from test_sidebar_status_frontend import _run_node_output


def _element_at(html: str, start: int, tag: str) -> str:
    depth, index = 0, start
    while True:
        opening = html.find("<" + tag, index)
        closing = html.find("</" + tag + ">", index)
        if opening != -1 and opening < closing:
            depth, index = depth + 1, opening + len(tag) + 1
            continue
        depth, index = depth - 1, closing + len(tag) + 3
        if depth == 0:
            return html[start:index]


def test_message_search_hits_carry_the_account_badge() -> None:
    """#996: with several accounts, a message hit names the account it came from.

    The badge markup is lifted from the shipped hit row and rendered with the
    real Vue compiler: two hits in same-titled chats of accounts 1 and 2 read
    "Account A" and "Account B"; a single-account archive shows no badge.
    """
    html = INDEX_HTML.read_text(encoding="utf-8")
    row = _element_at(html, html.index('<div v-for="(row, index) in messageSearch.results"'), "div")
    found = re.search(r'class="account-tag[" ]', row)
    assert found, "the message-hit row has no account badge"
    at = found.start()
    badge = _element_at(row, row.rindex("<span", 0, at), "span")
    assert "row.chat.account_id" in badge
    script = (
        _VUE_RUNTIME
        + """
const t = (key, params = {}) => key.replace(/\\{(\\w+)\\}/g, (_, name) => String(params[name]));
const ref = (value) => ({ value });
const computed = (get) => ({ get value() { return get() } });
const accountList = ref([]);
const accountLabels = ref({ 1: 'Account A', 2: 'Account B' });
"""
        + "\n".join(
            "const " + line
            for line in (
                "multiAccount = computed(() => accountList.value.length > 1)",
                "accountLabel = (id) => accountLabels.value[id] || t('account {id}', { id })",
                "ACCOUNT_TAG_ORDER = [5, 3, 2, 1, 4, 6, 0]",
            )
        )
        + "\n"
        + _extract_const_arrow_function(html, "accountTagStyle", asynchronous=False)
        + """
const hits = [{ chat: { ref: 'a', account_id: 1 } }, { chat: { ref: 'b', account_id: '2' } }, { chat: { ref: 'c' } }];
const render = () => hits.map((row) => {
    const root = mount(BADGE, () => ({ row, t, multiAccount: multiAccount.value, accountLabel, accountTagStyle }));
    return walk(root).filter((n) => n.tag === 'span').map((n) => [(n.text || n.children.map((c) => c.text).join('')).trim(), n.props.style && n.props.style['--tag']]);
});
const single = render();
accountList.value = [{ id: 1 }, { id: 2 }];
console.log(JSON.stringify({ single, multi: render() }));
"""
    ).replace("BADGE", json.dumps(badge))
    out = json.loads(_run_node_output(script))
    assert out["single"] == [[], [], []], "a single-account archive shows a badge on search hits"
    assert out["multi"] == [
        [["Account A", "var(--tg-tag-5)"]],
        [["Account B", "var(--tg-tag-3)"]],
        [],
    ]


def test_a_chat_row_held_by_three_accounts_keeps_one_readable_badge() -> None:
    """#999: on a 360px phone, three badges in 40% of the line cut to two letters.

    The row's chips span is rendered from the shipped markup with the real Vue
    compiler. A chat that several accounts hold shows its first account's badge
    whole and a "+N" count; the other names stay in the tooltip and for screen
    readers. The chat header and the info panel still list every account.
    """
    html = INDEX_HTML.read_text(encoding="utf-8")
    chips = _element_at(
        html, html.index('<span v-if="multiAccount && chatAccountLabels(chat).length" class="chat-row-chips"'), "span"
    )
    script = (
        _VUE_RUNTIME
        + """
const t = (key, params = {}) => key.replace(/\\{(\\w+)\\}/g, (_, name) => String(params[name]));
const accountLabels = { value: { 1: 'Work', 2: 'Family', 3: 'Phone' } };
const accountLabel = (id) => accountLabels.value[id] || t('account {id}', { id });
const accountTagStyle = (id) => ({ '--tag': 'var(--tg-tag-' + id + ')' });
"""
        + html[
            html.index("const chatAccountLabels = (chat) =>") : html.index(
                "\n                // ", html.index("const chatAccountLabels")
            )
        ]
        + """
const render = (accounts) => {
    const root = mount(CHIPS, () => ({ chat: { accounts }, t, multiAccount: true, chatAccountLabels, accountLabel, accountTagStyle }));
    const spans = walk(root).filter((n) => n.tag === 'span' && n !== root.children[0]);
    const text = (n) => (n.text || n.children.map((c) => c.text || '').join('')).trim();
    return {
        shown: spans.filter((n) => !String(n.props.class || '').includes('sr-only')).map(text),
        spoken: spans.filter((n) => String(n.props.class || '').includes('sr-only')).map(text),
        title: root.children[0].props.title || null,
    };
};
console.log(JSON.stringify([render([1, 2, 3]), render([1, 2]), render([2])]));
"""
    ).replace("CHIPS", json.dumps(chips))
    three, two, one = json.loads(_run_node_output(script))
    assert three["shown"] == ["Work", "+2"], "a chat held by three accounts cuts every badge to a stub"
    assert three["spoken"] == ["Family, Phone"]
    assert three["title"] == "Work, Family, Phone"
    assert two["shown"] == ["Work", "+1"]
    assert one == {"shown": ["Family"], "spoken": [], "title": "Family"}


# Two logged-in accounts. Obviously fake ids and labels.
OWNER_A = 420009001


OWNER_B = 420009002


PRELUDE = """
"use strict";
const assert = require('node:assert/strict');
const ref = value => ({ value });
const selectedChat = ref({ ref: 'c1', type: 'channel', id: -1004200001 });
"""


def _own_message_harness(*, multi_account: bool, chat: dict | None = None) -> str:
    """The real isOwnMessage, with the open chat set to ``chat`` when given."""
    html = INDEX_HTML.read_text(encoding="utf-8")
    lines = [PRELUDE, f"const multiAccount = {{ value: {str(multi_account).lower()} }};"]
    if chat is not None:
        lines.append(f"selectedChat.value = {json.dumps(chat)};")
    lines.append(_extract_const_arrow_function(html, "isOwnMessage", asynchronous=False) + ";")
    return "\n".join(lines)


class TestIsOwnMessageFollowsTheSendingAccount:
    def test_the_other_account_s_message_is_mine_even_with_is_outgoing_zero(self):
        """The bug: is_outgoing is written per copy, so the other account reads 0."""
        _run_node(
            _own_message_harness(multi_account=True)
            + """
            assert.equal(isOwnMessage({ is_outgoing: 0, sender_account_id: 2 }), true,
                'a message sent by another entitled account is the reader\\'s own');
            assert.equal(isOwnMessage({ is_outgoing: 1, sender_account_id: 1 }), true,
                'the displayed account\\'s own messages are unchanged');
            """
        )

    def test_a_stranger_is_still_a_stranger(self):
        _run_node(
            _own_message_harness(multi_account=True)
            + """
            assert.equal(isOwnMessage({ is_outgoing: 0, sender_account_id: null }), false,
                'an ordinary participant stays on the left');
            """
        )

    def test_a_masked_account_reads_as_a_stranger(self):
        """The server nulls the field for an account the reader may not see.

        A viewer granted one account must keep reading the other account's
        messages exactly as it did before: left, with a name.
        """
        _run_node(
            _own_message_harness(multi_account=True)
            + """
            assert.equal(isOwnMessage({ is_outgoing: 0, sender_account_id: undefined }), false);
            """
        )

    def test_a_single_account_install_is_driven_by_is_outgoing_alone(self):
        """Nothing changes where there is only one account to be told about."""
        _run_node(
            _own_message_harness(multi_account=False)
            + """
            assert.equal(isOwnMessage({ is_outgoing: 0, sender_account_id: 1 }), false,
                'one account: the flag decides, exactly as before 8.12.1');
            assert.equal(isOwnMessage({ is_outgoing: 1, sender_account_id: 1 }), true);
            """
        )

    def test_the_legacy_private_chat_fallback_still_works(self):
        """No is_outgoing at all (a pre-2.0 row) keeps its sender-id comparison."""
        _run_node(
            PRELUDE
            + """
            const multiAccount = { value: true };
            selectedChat.value = { ref: 'c2', type: 'private', id: 555 };
            """
            + _extract_const_arrow_function(INDEX_HTML.read_text(encoding="utf-8"), "isOwnMessage", asynchronous=False)
            + """;
            assert.equal(isOwnMessage({ sender_id: 555 }), false, 'the other party');
            assert.equal(isOwnMessage({ sender_id: 999 }), true, 'anyone else in a one-to-one chat is me');
            """
        )


# A private conversation between the two archived accounts is two rows, one
# per account, each the other account's user id. A's row and B's row.
ROW_OF_A = {"ref": "rowA", "type": "private", "id": OWNER_B, "account_id": 1}


ROW_OF_B = {"ref": "rowB", "type": "private", "id": OWNER_A, "account_id": 2}


class TestAPrivateChatFollowsTheRowsAccount:
    """In a private chat the side follows the account the row belongs to.

    That is what every Telegram app does: it draws an account's copy from that
    copy's own ``out`` flag, so two accounts' copies of one conversation are
    mirror images. Before this, every bubble in both rows went right, because
    both speakers are archived accounts.
    """

    def test_from_a_s_row_a_is_right_and_b_is_left(self):
        _run_node(
            _own_message_harness(multi_account=True, chat=ROW_OF_A)
            + """
            assert.equal(isOwnMessage({ is_outgoing: 1, sender_account_id: 1 }), true, 'A wrote it, in the row of A');
            assert.equal(isOwnMessage({ is_outgoing: 0, sender_account_id: 2 }), false,
                'B is the other person in the row of A, archived or not');
            """
        )

    def test_from_b_s_row_the_picture_is_mirrored(self):
        _run_node(
            _own_message_harness(multi_account=True, chat=ROW_OF_B)
            + """
            assert.equal(isOwnMessage({ is_outgoing: 0, sender_account_id: 1 }), false, 'A is the other person here');
            assert.equal(isOwnMessage({ is_outgoing: 1, sender_account_id: 2 }), true, 'B wrote it, in the row of B');
            """
        )

    def test_the_row_s_own_message_stays_right_before_backfill_reaches_it(self):
        """A row the is_outgoing backfill has not reached yet still reads 0."""
        _run_node(
            _own_message_harness(multi_account=True, chat=ROW_OF_A)
            + """
            assert.equal(isOwnMessage({ is_outgoing: 0, sender_account_id: 1 }), true);
            """
        )

    def test_a_forward_in_saved_messages_stays_right(self):
        """Saved Messages is the account's chat with itself.

        A forward there has out=false, so a rule that read is_outgoing alone in
        a private chat would move it left. Every sender there is the row's own
        account, so it stays where it was.
        """
        saved = {"ref": "rowSaved", "type": "private", "id": OWNER_A, "account_id": 1}
        _run_node(
            _own_message_harness(multi_account=True, chat=saved)
            + """
            assert.equal(isOwnMessage({ is_outgoing: 0, sender_account_id: 1 }), true);
            assert.equal(isOwnMessage({ is_outgoing: 1, sender_account_id: 1 }), true);
            """
        )

    def test_a_legacy_private_row_falls_back_to_the_sender_id(self):
        """No is_outgoing at all: the other account is the chat's peer, so left."""
        _run_node(
            _own_message_harness(multi_account=True, chat=ROW_OF_A)
            + f"""
            assert.equal(isOwnMessage({{ sender_account_id: 2, sender_id: {OWNER_B} }}), false);
            assert.equal(isOwnMessage({{ sender_account_id: 1, sender_id: {OWNER_A} }}), true);
            """
        )

    def test_a_shared_group_is_unchanged(self):
        """The fold rule still holds outside private chats."""
        group = {"ref": "rowG", "type": "supergroup", "id": -1004200002, "account_id": 1, "accounts": [1, 2]}
        _run_node(
            _own_message_harness(multi_account=True, chat=group)
            + """
            assert.equal(isOwnMessage({ is_outgoing: 0, sender_account_id: 2 }), true);
            assert.equal(isOwnMessage({ is_outgoing: 0, sender_account_id: null }), false);
            """
        )


class TestRunsStayHomogeneous:
    def test_a_run_never_mixes_own_and_other(self):
        """Run boundaries key on the sender, so own-ness cannot change mid-run.

        This is what keeps the bubble tail, the avatar gutter and the name row
        consistent now that own-ness has a second source: two accounts are two
        sender ids, so they are always two runs.
        """
        html = INDEX_HTML.read_text(encoding="utf-8")
        script = "\n".join(
            [
                PRELUDE,
                "const getSenderName = msg => msg.sender_name || 'x';",
                _extract_const_arrow_function(html, "getSenderRunKey", asynchronous=False) + ";",
                """
                const fromA = { sender_id: 420009001, sender_account_id: 1, is_outgoing: 1 };
                const fromB = { sender_id: 420009002, sender_account_id: 2, is_outgoing: 0 };
                assert.notEqual(getSenderRunKey(fromA), getSenderRunKey(fromB),
                    'two accounts must never share a run');
                """,
            ]
        )
        _run_node(script)


GROUP_ID = -1001234567890  # the marked id the archive stores, -100...


VIEWER_PRELUDE = """
"use strict";
const assert = require('node:assert/strict');
const t = key => key;
const selectedChat = { value: null };
const getCurrentSenderName = (msg) => msg.first_name || msg.username || null;
"""


def _viewer_script(body: str) -> str:
    html = INDEX_HTML.read_text(encoding="utf-8")
    parts = [VIEWER_PRELUDE]
    parts.extend(_extract_const_arrow_function(html, name, asynchronous=False) for name in ("getSenderName",))
    parts.append(body)
    return "\n".join(parts)


def test_the_viewer_names_the_group_for_a_row_with_no_sender():
    _run_node(
        _viewer_script(
            f"""
const group = {{ id: {GROUP_ID}, type: 'supergroup', title: 'Test Group' }};
selectedChat.value = group;
// A row archived before the fix: no sender at all.
assert.equal(getSenderName({{ chat_id: {GROUP_ID}, sender_id: null, sender_name: null }}), 'Test Group');
// The admin's signature still comes first, as for a channel post.
assert.equal(getSenderName({{ chat_id: {GROUP_ID}, sender_id: null, raw_data: {{ post_author: 'Admin Title' }} }}), 'Admin Title');
// A row stored with the group as sender but no name.
assert.equal(getSenderName({{ chat_id: {GROUP_ID}, sender_id: {GROUP_ID}, sender_name: null }}), 'Test Group');
// A member posting as another channel keeps that channel's id.
assert.equal(getSenderName({{ chat_id: {GROUP_ID}, sender_id: -100999 }}), 'User -100999');
// A group with no title never reads "Deleted Account".
selectedChat.value = {{ id: {GROUP_ID}, type: 'supergroup', title: null }};
assert.equal(getSenderName({{ chat_id: {GROUP_ID}, sender_id: null }}), 'Unknown');
selectedChat.value = group;
// A row from another chat is not given this chat's name.
assert.equal(getSenderName({{ chat_id: -100999, sender_id: null }}), 'Unknown');
// A private chat with no sender says it does not know.
selectedChat.value = {{ id: 555, type: 'private', first_name: 'Sample' }};
assert.equal(getSenderName({{ chat_id: 555, sender_id: null }}), 'Unknown');
// Only a recorded deletion says Deleted Account.
assert.equal(getSenderName({{ sender_id: null, sender_account_deleted_at: '2026-01-02T03:04:05' }}), 'Deleted Account');
assert.equal(getSenderName({{ sender_id: 777 }}), 'User 777');
"""
        )
    )
