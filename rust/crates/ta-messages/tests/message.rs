//! Cases from test_telegram_backup, test_export_changed_since,
//! test_reactions_realtime, test_log_chat_titles and test_describe_exception.
use serde_json::{Value, json};
use std::collections::HashSet;
use ta_messages::*;

#[test]
fn timestamp_inputs_normalize_to_naive_utc() {
    for s in [
        "2026-02-01T10:00:00",
        "2026-02-01 10:00:00",
        " 2026-02-01T10:00:00Z ",
        "2026-02-01 10:00:00+00:00",
        "2026-02-01T12:00:00+02:00",
        "2026-02-01T05:00:00-05:00",
    ] {
        assert_eq!(
            parse_utc_timestamp(s).as_deref(),
            Some("2026-02-01T10:00:00"),
            "{s}"
        );
    }
    assert_eq!(
        parse_utc_timestamp("2026-02-01").unwrap(),
        "2026-02-01T00:00:00"
    );
    for s in [
        "",
        " ",
        "bad",
        "2026-13-01",
        "01/02/2026",
        "0001-01-01T00:00:00+01:00",
        "9999-12-31T23:59:59-01:00",
    ] {
        assert_eq!(parse_utc_timestamp(s), None, "{s}");
    }
}

#[test]
fn hidden_edits_date_positions_but_not_media_replacements() {
    let mut msg =
        json!({"date":"2026-02-01","edit_date":"2026-02-01T11:00:00.1+02:00","edit_hide":true});
    assert_eq!(message_seen_at(&msg).unwrap(), "2026-02-01T09:00:00.100000");
    assert_eq!(media_read_date(&msg).unwrap(), "2026-02-01T00:00:00");
    msg["edit_hide"] = 1.into();
    assert_eq!(message_edit_hide(&msg), 0);
    assert_eq!(media_read_date(&msg), message_seen_at(&msg));
    msg["edit_date"] = "bad".into();
    assert_eq!(message_seen_at(&msg).unwrap(), "2026-02-01T00:00:00");
}

#[test]
fn topics_require_forum_replies_except_for_creation() {
    let mut m = json!({"id":1,"reply_to":{"reply_to_top_id":2,"reply_to_msg_id":3}});
    assert_eq!(extract_topic_id(&m), None);
    m["reply_to"]["forum_topic"] = true.into();
    assert_eq!(extract_topic_id(&m), Some(2));
    m["reply_to"]["reply_to_top_id"] = Value::Null;
    assert_eq!(extract_topic_id(&m), Some(3));
    m["action"] = json!({"_":"MessageActionTopicCreate","title":{"text":"Demo"}});
    assert_eq!(extract_topic_id(&m), Some(1));
    assert_eq!(
        message_snapshot(&m)["raw_data"],
        json!({"entities":[],"service_type":"service","action_type":"topic_create","new_title":"Demo"})
    );
    assert_eq!(
        service_action_type(&json!({"_":"MessageActionSetMessagesTTL"})),
        "set_messages_t_t_l"
    );
}

#[test]
fn service_subject_is_the_affected_user() {
    let mut m = json!({"sender_id":1,"sender":{"first_name":"Operator"},"action":{"_":"MessageActionChatDeleteUser","user_id":2}});
    assert_eq!(
        message_snapshot(&m)["text"],
        "Someone was removed from the group"
    );
    m["affected_name"] = "Guest".into();
    assert_eq!(
        message_snapshot(&m)["text"],
        "Guest was removed from the group"
    );
    m["action"]["user_id"] = 1.into();
    assert_eq!(message_snapshot(&m)["text"], "Operator left the group");
    m["action"] = json!({"_":"MessageActionChatAddUser","users":[1]});
    assert_eq!(message_snapshot(&m)["text"], "Operator joined the group");
    m["action"] = json!({"_":"MessageActionChatEditTitle","title":{"text":"Team"}});
    assert_eq!(
        message_snapshot(&m)["text"],
        "Operator changed the group name to \"Team\""
    );
}

#[test]
fn capture_and_display_precedence() {
    let sender = json!({"first_name":"  Test ", "last_name":" User ", "title":"Channel", "username":"alias", "deleted":true});
    assert!(account_deleted(&sender));
    assert!(!account_deleted(&json!({"deleted":1})));
    assert_eq!(sender_display_name(&sender).unwrap(), "Test User");
    assert_eq!(
        sender_display_name(&json!({"first_name":" ", "title":" Channel ", "username":"alias"}))
            .unwrap(),
        "Channel"
    );
    assert_eq!(
        resolve_sender_display_name(Some("Then "), Some("Now"), None, Some("alias")).unwrap(),
        "Then"
    );
    assert_eq!(
        resolve_sender_display_name(Some(" "), Some("Test"), Some("User"), Some("alias")).unwrap(),
        "Test User"
    );
    assert_eq!(
        resolve_sender_display_name(None, None, None, Some(" alias ")).unwrap(),
        "alias"
    );
    assert_eq!(resolve_sender_display_name(None, None, None, None), None);
}

#[test]
fn snapshot_includes_marked_origins_and_a_short_quote() {
    let mut msg = json!({"id":3,"peer_id":{"_":"PeerChannel","channel_id":1},"from_id":{"_":"PeerUser","user_id":7},
        "raw_text":"wire","text":"**wire**","out":true,"pinned":false,"grouped_id":6,
        "reply_to":{"reply_to_msg_id":2,"quote_text":"🚀".repeat(101)},
        "fwd_from":{"from_id":{"_":"PeerChannel","channel_id":2},"channel_post":3,
        "saved_from_peer":{"_":"PeerChat","chat_id":4},"saved_from_msg_id":5,"from_name":"Demo"}});
    let row = message_snapshot(&msg);
    assert_eq!(row["chat_id"], -1_000_000_000_001i64);
    assert_eq!(row["sender_id"], 7);
    assert_eq!(row["reply_to_text"], "🚀".repeat(100));
    assert_eq!(row["text"], "wire");
    assert_eq!(
        row["raw_data"],
        json!({"grouped_id":"6","forward_from_name":"Demo","entities":[],
        "forward_origin":{"chat_id":-1_000_000_000_002i64,"message_id":3}})
    );
    msg["fwd_from"]["channel_post"] = 0.into();
    assert_eq!(
        extract_forward_origin(&msg),
        Some(json!({"chat_id":-4,"message_id":5}))
    );
    msg["fwd_from"]["saved_from_msg_id"] = Value::Null;
    assert_eq!(extract_forward_origin(&msg), None);
}

#[test]
fn ambiguous_ids_are_never_rewritten() {
    let configured = HashSet::from([1, 2, 3, 4, 5]);
    let existing = HashSet::from([-1, -2, -1_000_000_000_002, 3, -1_000_000_000_005]);
    assert_eq!(
        normalize_configured_chat_ids(&configured, &existing),
        (HashSet::from([-1, 2, 3, 4, -1_000_000_000_005]), 2, 2)
    );
    assert_eq!(bare_peer_id(i64::MIN), i64::MAX - 999_999_999_999);
}

#[test]
fn aggregate_reactions_and_invalid_snapshot_sentinel() {
    let mut mr = json!({"results":[{"reaction":{"emoticon":"👍"},"count":3},
        {"reaction":{"document_id":5},"count":1},{"reaction":{"_":"ReactionPaid"},"count":"7"},
        {"reaction":{"_":"ReactionEmpty"},"count":8},{"reaction":{"emoticon":"x"},"count":0}],
        "recent_reactions":[{"reaction":{"emoticon":"ignored"}}]});
    let observed = extract_reactions(&mr).unwrap();
    assert_eq!(
        json!(observed),
        json!([{"emoji":"👍","count":3},{"emoji":"custom_5","count":1},{"emoji":"paid","count":7}])
    );
    assert_eq!(
        custom_emoji_ids_from_reactions(&json!(observed)),
        HashSet::from([5])
    );
    mr["results"][0]["count"] = "bad".into();
    assert_eq!(extract_reactions(&mr), None);
    assert_eq!(extract_reactions(&json!({"results":{}})), None);
    assert_eq!(extract_reactions(&Value::Null), Some(vec![]));
    assert_eq!(extract_reactions(&json!({"results":[]})), Some(vec![]));
}

#[test]
fn emoji_files_are_keyed_by_positive_signed_ids() {
    for s in [
        "custom_0",
        "custom_-1",
        "custom_+2",
        "custom_9223372036854775808",
        "custom_1.txt",
        "paid",
    ] {
        assert_eq!(custom_emoji_reaction_id(s), None);
    }
    assert_eq!(
        custom_emoji_reaction_id("custom_9223372036854775807"),
        Some(i64::MAX)
    );
    let entities = json!([{"type":"custom_emoji","document_id":9},{"type":"custom_emoji","document_id":true},{"type":"bold","document_id":4}]);
    assert_eq!(
        custom_emoji_ids_from_entities(&json!(entities.to_string())),
        HashSet::from([9])
    );
    assert!(custom_emoji_ids_from_entities(&json!("bad")).is_empty());
    assert_eq!(custom_emoji_file_name(9, "IMAGE/WEBP").unwrap(), "9.webp");
    assert_eq!(
        custom_emoji_file_name(9, "application/x-tgsticker").unwrap(),
        "9.tgs"
    );
    assert_eq!(custom_emoji_file_name(9, "video/webm").unwrap(), "9.webm");
    assert_eq!(custom_emoji_file_name(9, "image/png"), None);
}

#[test]
fn logging_is_strictly_opt_in_and_private_chats_are_never_named() {
    let user = json!({"_":"User","first_name":"Test","title":"hidden"});
    for flag in [json!(1), json!("true"), Value::Null, json!(false)] {
        let config = json!({"log_chat_titles":flag});
        assert_eq!(chat_title_for_log(&user, &config), "");
        assert_eq!(chat_id_for_log(&json!(7), &config), "");
    }
    let on = json!({"log_chat_titles":true});
    assert_eq!(chat_title_for_log(&user, &on), ": private chat");
    assert_eq!(
        chat_title_for_log(&json!({"title":"private chat"}), &on),
        ": \"private chat\""
    );
    assert_eq!(
        chat_title_for_log(&json!({"title":"\u{200b} \n"}), &on),
        ": untitled chat"
    );
    assert_eq!(chat_id_for_log(&json!(true), &on), "");
    assert_eq!(chat_id_for_log(&json!(-3), &on), " (id -3)");
}

#[test]
fn log_titles_are_nfc_single_line_bounded_and_quoted() {
    let on = json!({"log_chat_titles":true});
    let title = " Cafe\u{301}\n\u{1b}\u{202e}\u{2066}\u{feff}\u{2028}\u{2029}\"Demo\" \u{e000}";
    assert_eq!(
        chat_title_for_log(&json!({"title":title}), &on),
        ": \"Café 'Demo' \u{e000}\""
    );
    assert_eq!(
        chat_title_for_log(&json!({"title":"🚀".repeat(65)}), &on),
        format!(": \"{}…\"", "🚀".repeat(63))
    );
    assert_eq!(
        describe_exception("OSError", ExceptionDetail::OsError),
        "OSError"
    );
    assert_eq!(
        describe_exception("TimeoutExpired", ExceptionDetail::Command),
        "TimeoutExpired"
    );
    assert_eq!(
        describe_exception("ValueError", ExceptionDetail::Public("wait")),
        "ValueError: wait"
    );
}
