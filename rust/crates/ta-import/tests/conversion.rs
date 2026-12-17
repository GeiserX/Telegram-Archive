use serde_json::{Value, json};
use ta_import::*;

#[test]
fn marked_ids_and_sender_prefixes_are_checked() {
    for kind in ["personal_chat", "bot_chat", "saved_messages", "other"] {
        assert_eq!(derive_chat_id(5, kind), Some(5));
    }
    assert_eq!(derive_chat_id(5, "private_group"), Some(-5));
    for kind in [
        "private_supergroup",
        "public_supergroup",
        "private_channel",
        "public_channel",
    ] {
        assert_eq!(derive_chat_id(5, kind), Some(-1_000_000_000_005));
    }
    for (value, id) in [
        ("user5", Some(5)),
        ("group5", Some(-5)),
        ("channel5", Some(-1_000_000_000_005)),
        ("", None),
        ("user", None),
        ("bot5", None),
        ("group5x", None),
    ] {
        assert_eq!(parse_from_id(value), id);
    }
    assert_eq!(derive_chat_id(i64::MAX, "public_channel"), None);
    assert_eq!(derive_chat_id(i64::MIN, "private_group"), None);
}

#[test]
fn timestamps_prefer_unix_then_fall_back_to_utc_or_wall_clock() {
    for (raw, expected) in [
        (
            json!({"date_unixtime":"0","date":"2024-03-04"}),
            "1970-01-01T00:00:00",
        ),
        (
            json!({"date_unixtime":"bad","date":"2024-03-04T01:00:00+02:00"}),
            "2024-03-03T23:00:00",
        ),
        (
            json!({"date_unixtime":i64::MAX,"date":"2024-03-04T01:00:00-03:30"}),
            "2024-03-04T04:30:00",
        ),
        (
            json!({"date":"2024-03-04 01:00:00.12345678"}),
            "2024-03-04T01:00:00.123456",
        ),
    ] {
        assert_eq!(parse_date(&raw).unwrap().to_string(), expected);
    }
    assert_eq!(
        parse_date(&json!({"date_unixtime":i64::MIN,"date":"bad"})),
        None
    );
    assert_eq!(
        parse_edited_date(&json!({"edited_unixtime":"?","edited":"2024-01-01T15:00:00Z"}))
            .unwrap()
            .to_string(),
        "2024-01-01T15:00:00"
    );
}

#[test]
fn entities_and_service_snapshots() {
    assert_eq!(
        flatten_text(&json!(["a",{"text":"b","type":"bold"},null,{},"c"])),
        "abc"
    );
    assert_eq!(flatten_text(&Value::Null), "");
    assert_eq!(flatten_text(&json!(true)), "True");
    assert_eq!(flatten_text(&json!(2.5)), "2.5");
    let msg = convert_message(
        &json!({"id":1,"date_unixtime":0,"type":"service",
        "from":"Other","from_id":"user2","actor":"  Actor ","actor_id":"user3",
        "action":"create_group","title":"Test","members":["One",2],"poll":{}}),
        Some(3),
    )
    .unwrap();
    assert_eq!(msg.text, "Actor created the group \"Test\" One, 2");
    assert_eq!(msg.sender_id, Some(3));
    assert_eq!(msg.sender_name.as_deref(), Some("Actor"));
    assert_eq!(msg.is_outgoing, Some(true));
    assert!(msg.raw_data.is_empty());
    assert_eq!(
        build_service_text(&json!({"from":"A","action":"pin_message"})),
        "A pinned a message"
    );
    assert_eq!(
        build_service_text(&json!({"action":"test_event"})),
        "test event"
    );
    assert_eq!(
        build_service_text(&json!({"action":"custom_action","text":"x"})),
        "x"
    );
}

#[test]
fn live_location_uses_edit_time_and_numeric_coordinates() {
    let msg = convert_message(
        &json!({"id":2,"date_unixtime":1,"edited":"2024-01-02T03:04:05+01:00",
        "location_information":{"latitude":1.5,"longitude":2.5},"live_location_period_seconds":90,
        "reply_to_message_id":1,"forwarded_from":"Source"}),
        None,
    )
    .unwrap();
    assert_eq!(
        msg.raw_data["geo_live"],
        json!({"lat":1.5,"long":2.5,"period":90,"at":"2024-01-02T02:04:05"})
    );
    assert_eq!(msg.raw_data["forward_from_name"], "Source");
    assert_eq!(msg.reply_to_msg_id, Some(1));
    for point in [
        Value::Null,
        json!({"latitude":false,"longitude":1}),
        json!({"latitude":"1","longitude":2}),
    ] {
        assert_eq!(
            export_media_payload(&json!({"location_information":point}), None),
            Some(("geo", json!({})))
        );
    }
    assert_eq!(
        export_media_payload(
            &json!({"place_name":"Place","address":"Here","location_information":{"latitude":1,"longitude":2}}),
            None
        ),
        Some((
            "venue",
            json!({"title":"Place","address":"Here","lat":1.0,"long":2.0})
        ))
    );
    assert_eq!(
        export_media_payload(
            &json!({"contact_information":{"first_name":"One","last_name":false,"phone_number":"example","ignored":"x"}}),
            None
        ),
        Some((
            "contact",
            json!({"first_name":"One","phone_number":"example"})
        ))
    );
}

#[test]
fn poll_options_keep_original_positions_and_tally() {
    let poll = json!({"question":[{"text":"Pick"}],"answers":[null,{"text":"One","voters":2,"chosen":false},{"text":["Two"],"voters":true}],"closed":true,"total_voters":2});
    assert_eq!(
        export_media_payload(&json!({"poll":poll}), None),
        Some((
            "poll",
            json!({
                "question":"Pick","answers":[{"text":"One","option":"1"},{"text":"Two","option":"2"}],
                "closed":true,"results":{"total_voters":2,"results":[{"option":"1","voters":2,"chosen":false},{"option":"2","voters":0}]}
            })
        ))
    );
    assert_eq!(
        export_media_payload(&json!({"poll":{}}), None),
        Some(("poll", json!({"question":"","answers":[]})))
    );
}

#[test]
fn merges_gate_edits_keep_snapshot_and_preserve_cards() {
    let message = |text: &str, edited: Option<i64>| {
        convert_message(&json!({"id":1,"date_unixtime":0,
        "from_id":"user1","from":"New","text":text,"edited_unixtime":edited,"poll":{},"forwarded_from":"Origin"}), None).unwrap()
    };
    let mut old = message("current", Some(3));
    old.sender_name = Some("Captured".into());
    old.is_outgoing = Some(true);
    old.raw_data
        .insert("poll".into(), json!({"question":"Captured"}));
    old.raw_data.insert("entities".into(), json!([{}]));
    old.raw_data.insert("grouped_id".into(), json!("album"));
    let snapshot = old.clone();
    for incoming in [message("older", Some(2)), message("other", None)] {
        incoming.merge_into(&mut old);
        assert_eq!(old, snapshot);
    }
    let observed = message("current", Some(5));
    let latest = observed.edit_date;
    observed.merge_into(&mut old);
    message("stale", Some(4)).merge_into(&mut old);
    assert_eq!(old.edit_date, latest);
    assert_eq!(old.text, "current");
    assert_eq!(old.raw_data, snapshot.raw_data);
    message("edited", Some(5)).merge_into(&mut old);
    assert_eq!(old.text, "edited");
    assert!(!old.raw_data.contains_key("entities"));
    assert_eq!(old.raw_data["poll"], snapshot.raw_data["poll"]);
    assert_eq!(old.raw_data["grouped_id"], "album");
    old.text.clear();
    message("filled", Some(2)).merge_into(&mut old);
    assert_eq!(old.text, "filled");
    assert_eq!(old.edit_date, latest);
}

#[test]
fn private_and_group_name_precedence() {
    let names = Names {
        last_name: Some("Kept".into()),
        ..Default::default()
    };
    for kind in ["personal_chat", "bot_chat"] {
        let patch = ChatPatch::new(kind, Some("New".into()), Some(&names));
        assert_eq!(patch.kind, Some("private"));
        assert_eq!(patch.first_name, None);
        assert_eq!(patch.title, None);
    }
    assert_eq!(
        ChatPatch::new("html_export", Some("Export".into()), Some(&names)),
        ChatPatch::default()
    );
    assert_eq!(
        ChatPatch::new("html_export", Some("Export".into()), None)
            .title
            .as_deref(),
        Some("Export")
    );
    for (value, expected) in [("  ", None), ("Renamed", Some("Renamed"))] {
        let patch = ChatPatch::new("public_supergroup", Some(value.into()), Some(&names));
        assert_eq!(patch.title.as_deref(), expected);
        assert_eq!(patch.kind, Some("supergroup"));
    }
}

#[test]
fn archive_json_preserves_field_order_and_escapes_unicode() {
    let extras = json!({
        "forward_from_name": "a: b, c \"É😀\"",
        "contact": {"first_name": "Ada", "last_name": "Z"},
        "array": [true, null, 3]
    });
    assert_eq!(
        archive_json(&extras).unwrap(),
        r#"{"forward_from_name": "a: b, c \"\u00c9\ud83d\ude00\"", "contact": {"first_name": "Ada", "last_name": "Z"}, "array": [true, null, 3]}"#
    );
}
