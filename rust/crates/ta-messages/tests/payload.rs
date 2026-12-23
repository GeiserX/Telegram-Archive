//! Cases from test_location_contact_capture, test_payload_backfill,
//! test_extended_media_kinds and test_message_snapshots::TestThePlan.
use serde_json::{Value, json};
use ta_messages::*;

fn poll(a: u32, b: u32) -> Value {
    let media = json!({"_":"MessageMediaPoll","poll":{
        "id":7, "question":{"_":"TextWithEntities","text":"Demo question?"},
        "answers":[{"text":{"text":"Answer A"},"option":[0]},{"text":"Answer B","option":"AQ=="}],
        "closed":false,"public_voters":false,"multiple_choice":false,"quiz":false},
        "results":{"total_voters":a+b,"results":[{"option":[0],"voters":a},{"option":[1],"voters":b}]}});
    let state = extract_media_poll(&media).unwrap();
    assert_eq!(
        extract_media_payload(&media, None),
        Some(("poll", state.clone()))
    );
    state
}

#[test]
fn poll_bytes_flags_hidden_and_bad_results() {
    assert_eq!(
        poll(3, 1),
        json!({"id":7,"question":"Demo question?",
        "answers":[{"text":"Answer A","option":"AA=="},{"text":"Answer B","option":"AQ=="}],
        "closed":false,"public_voters":false,"multiple_choice":false,"quiz":false,
        "results":{"total_voters":4,"results":[{"option":"AA==","voters":3,"correct":null},
            {"option":"AQ==","voters":1,"correct":null}]}})
    );
    assert_eq!(
        extract_poll_state(&Value::Null, &json!({"total_voters":4})),
        Some(json!({"results":{"total_voters":4,"results":[]}}))
    );
    assert_eq!(
        extract_poll_results(&json!({"results":[{"option":[256],"voters":1}]})),
        None
    );
    assert_eq!(
        extract_poll_results(&json!({"results":[{"option":"invalid","voters":1}]})),
        None
    );
    assert_eq!(
        extract_media_payload(
            &json!({"_":"MessageMediaPoll","poll":{"answers":[{}]}}),
            None
        ),
        None
    );
    assert_eq!(
        extract_media_payload(&json!({"_":"MessageMediaPoll","poll":null}), None),
        None
    );
    assert_eq!(extract_media_poll(&json!({})), None);
}

#[test]
fn tallies_require_nonnegative_integer_counts_and_an_optional_total() {
    for invalid in [json!("bad"), json!(true), json!(1.5), json!(-1)] {
        assert_eq!(
            extract_poll_results(&json!({"total_voters":invalid,"results":[]})),
            None
        );
        assert_eq!(
            extract_poll_results(&json!({"results":[{"option":[0],"voters":invalid}]})),
            None
        );
    }
    assert_eq!(
        extract_poll_results(&json!({"results":[{"option":[0]}]})),
        None
    );
    // An option whose count Telegram left out keeps the total and the answer.
    let hidden = json!({"option":[49],"voters":null,"correct":true});
    assert_eq!(
        extract_poll_results(&json!({"total_voters":7,"results":[hidden]})),
        Some(json!({"total_voters":7,"results":[{"option":"MQ==","voters":null,"correct":true}]}))
    );
    assert_eq!(
        extract_poll_results(&json!({"total_voters":null,"results":[]})),
        Some(json!({"total_voters":null,"results":[]}))
    );
    assert_eq!(
        extract_poll_state(
            &Value::Null,
            &json!({"results":[{"option":[0],"voters":0}]})
        ),
        Some(
            json!({"results":{"total_voters":null,"results":[{"option":"AA==","voters":0,"correct":null}]}})
        )
    );
}

#[test]
fn invalid_results_alone_do_not_claim_the_first_capture() {
    let mut media =
        json!({"_":"MessageMediaPoll","results":{"results":[{"option":[256],"voters":1}]}});
    assert_eq!(extract_media_poll(&media), None);
    let raw = &message_snapshot(&json!({"media":media}))["raw_data"];
    assert!(raw.get("poll").is_none());
    let plan = snapshot_plan(&json!({}), &json!({}), &observed_snapshot_states(raw));
    assert!(plan.rows.is_empty());
    assert_eq!(plan.fills, json!({}));

    media["poll"] = json!({"question":"Q","answers":[{"option":[0],"text":"A"}]});
    let full = extract_media_poll(&media).unwrap();
    assert_eq!(full["question"], "Q");
    assert_eq!(full.get("results"), Some(&Value::Null));
}

#[test]
fn malformed_latest_rows_fall_back_to_valid_first_captures() {
    let raw = json!({"webpage":{"title":"First"},"poll":poll(3,1)});
    let observed = observed_snapshot_states(&raw);
    let malformed = json!({"preview":null,"poll":[]});
    let plan = snapshot_plan(&raw, &malformed, &observed);
    assert!(plan.rows.is_empty());
    assert_eq!(plan.fills, json!({}));
    let latest = json!({"preview":{"title":"Newer"}});
    assert_eq!(
        snapshot_plan(&raw, &latest, &observed).rows,
        vec![("preview", raw["webpage"].clone())]
    );
    let plan = snapshot_plan(&json!({"webpage":null,"poll":"bad"}), &malformed, &observed);
    assert_eq!(plan.fills, json!({}));
    assert_eq!(plan.rows.len(), 2);
}

#[test]
fn changed_vote_counts_are_compared_to_the_newest_row() {
    let first = json!({"poll":poll(3,1)});
    let newer = json!({"poll":poll(5,2)});
    let archived = json!(first.to_string());
    let none = json!({});
    let plan = snapshot_plan(&archived, &none, &first);
    assert!(plan.rows.is_empty());
    assert_eq!(plan.fills, none);
    let plan = snapshot_plan(&archived, &none, &newer);
    assert_eq!(plan.rows, vec![("poll", poll(5, 2))]);
    assert_eq!(plan.fills, none);
    assert!(snapshot_plan(&archived, &newer, &newer).rows.is_empty());
    assert_eq!(
        snapshot_plan(&archived, &newer, &first).rows,
        vec![("poll", poll(3, 1))]
    );
}

#[test]
fn first_capture_and_partial_updates_are_distinct() {
    let raw = json!({"grouped_id":"1","webpage":{"title":"Demo"}});
    let observed = observed_snapshot_states(&raw);
    assert_eq!(observed, json!({"preview":{"title":"Demo"}}));
    let empty = json!({});
    let plan = snapshot_plan(&empty, &empty, &observed);
    assert_eq!(plan.fills, json!({"webpage":{"title":"Demo"}}));
    assert!(plan.rows.is_empty());
    for malformed in [json!("{bad"), json!({"webpage":"bad"})] {
        let plan = snapshot_plan(&malformed, &empty, &observed);
        assert_eq!(plan.fills, empty);
        assert_eq!(plan.rows, vec![("preview", json!({"title":"Demo"}))]);
    }
    let partial = json!({"results":{"total_voters":4,"results":[]}});
    let plan = snapshot_plan(&empty, &empty, &json!({"poll":partial}));
    assert_eq!(plan.fills, empty);
    assert_eq!(plan.rows, vec![("poll", partial)]);
    let incoming = json!({"poll":poll(3,1),"grouped_id":"2","webpage":{"title":"Changed"}});
    assert_eq!(
        keep_archived_snapshot_keys(&raw, &incoming),
        json!({"webpage":{"title":"Demo"},"grouped_id":"2"})
    );
    assert_eq!(
        keep_archived_snapshot_keys(&empty, &incoming),
        json!({"grouped_id":"2"})
    );
}

#[test]
fn partial_tallies_keep_hidden_counts_and_known_correct_answers() {
    let mut first = poll(3, 1);
    first["results"]["results"][0]["correct"] = true.into();
    let hidden = json!({"results":{"total_voters":5,"results":[]}});
    let merged = merge_poll_state(&first, &hidden);
    assert_eq!(merged["results"]["total_voters"], 5);
    assert_eq!(merged["results"]["results"], first["results"]["results"]);
    let mut update = poll(6, 1);
    update["results"]["results"]
        .as_array_mut()
        .unwrap()
        .reverse();
    let merged = merge_poll_state(&first, &json!({"results":update["results"]}));
    assert_eq!(
        merged["results"]["results"][1],
        json!({"option":"AA==","voters":6,"correct":true})
    );
    assert_eq!(merged["question"], "Demo question?");
    let partial = json!({"results":{"total_voters":1,"results":[{"option":"AQ==","voters":1}]}});
    let state = merge_poll_state(&first, &partial);
    assert_eq!(state["results"]["results"], partial["results"]["results"]);
    assert_eq!(state["results"]["total_voters"], 1);
    assert_eq!(state["results"]["correct_options"], json!(["AA=="]));
    assert_eq!(merge_poll_state(&state, &partial), state);
    let restored = merge_poll_state(&state, &json!({"results":update["results"]}));
    assert_eq!(restored, merged);
    let plan = snapshot_plan(&json!({"poll":first}), &json!({}), &json!({"poll":partial}));
    assert_eq!(plan.rows, vec![("poll", state)]);
}

#[test]
fn contact_preserves_empty_fields_and_vcard_unfolds() {
    let card = json!({"_":"MessageMediaContact","first_name":"","last_name":"","phone_number":"","vcard":"","user_id":0,"other":1});
    assert_eq!(
        extract_media_payload(&card, None),
        Some((
            "contact",
            json!({"first_name":"","last_name":"","phone_number":"","vcard":"","user_id":0})
        ))
    );
    let text = "BEGIN:VCARD\r\nN:Te\r\n st;Demo;;;\r\nTEL;TYPE=cell;VALUE=uri:tel:+00\r\n 01\r\nEND:VCARD\r\n";
    assert_eq!(
        contact_payload_from_vcard(text.as_bytes()),
        Some(json!({"first_name":"Test","last_name":"Demo","phone_number":"0001","vcard":text}))
    );
    assert_eq!(
        contact_payload_from_vcard(b"BEGIN:VCARD\nFN:Full Name\nEND:VCARD").unwrap()["first_name"],
        "Full Name"
    );
    for bad in [
        &b""[..],
        b"BEGIN:VCARD\nEND:VCARD",
        b"\xff",
        &vec![0; VCARD_MAX_BYTES + 1],
    ] {
        assert_eq!(contact_payload_from_vcard(bad), None);
    }
}

#[test]
fn points_are_numeric_and_live_positions_use_hidden_edits() {
    let mut media = json!({"_":"MessageMediaGeo","geo":{"lat":1.5,"long":2.5,"accuracy_radius":10,"access_hash":7}});
    let point = json!({"lat":1.5,"long":2.5,"accuracy_radius":10});
    assert_eq!(
        extract_media_payload(&media, None),
        Some(("geo", point.clone()))
    );
    media["geo"]["lat"] = true.into();
    assert!(!payload_has_point(&media["geo"]));
    assert_eq!(
        extract_media_payload(&media, None),
        Some(("geo", json!({})))
    );
    let live = json!({"_":"MessageMediaGeoLive","geo":point,"period":900,"heading":90});
    let row = message_snapshot(
        &json!({"media":live,"date":"2026-03-01T12:00:00","edit_date":"2026-03-01T14:14:00+02:00","edit_hide":true}),
    );
    assert_eq!(
        row["raw_data"]["geo_live"],
        json!({"lat":1.5,"long":2.5,"accuracy_radius":10,"period":900,"heading":90,"at":"2026-03-01T12:14:00"})
    );
    assert!(is_map_preview_name("map_0123456789abcdef.png"));
    assert!(!is_map_preview_name("map_0123456789abcdef.jpeg"));
}

#[test]
fn live_history_is_monotonic_deduplicated_and_stoppable() {
    let legacy = json!({"lat":0.5,"long":0.5,"period":900});
    let old = json!({"lat":1,"long":2,"period":900,"at":"2026-03-01T12:02:00"});
    let new = json!({"lat":1.5,"long":2.5,"heading":45,"at":"2026-03-01T12:14:00"});
    let first = merge_geo_live(&old, &new);
    assert_eq!(first, merge_geo_live(&new, &old));
    let merged = merge_geo_live(&first, &legacy);
    assert_eq!(merged["period"], 900);
    assert_eq!(
        merged["earlier"],
        json!([{"lat":0.5,"long":0.5},{"lat":1,"long":2,"at":"2026-03-01T12:02:00"}])
    );
    assert_eq!(merge_geo_live(&merged, &old), merged);
    assert_eq!(merge_geo_live(&merged, &merged), merged);
    let stopped = merge_geo_live(&merged, &json!({"period":60,"at":"2026-03-01T13:00:00"}));
    assert_eq!(stopped["period"], 60);
    assert_eq!(stopped["at"], new["at"]);
    assert_eq!(stopped["earlier"], merged["earlier"]);
}

#[test]
fn live_history_compares_whole_points_and_keeps_ties_in_encounter_order() {
    let a = json!({"lat":1,"long":2,"at":"2026-03-01T12:00:00","heading":90});
    let b = json!({"lat":1,"long":2,"at":"2026-03-01T12:00:00","heading":45});
    let legacy = json!({"lat":0,"long":1});
    let top = json!({"lat":3,"long":4,"at":"2026-03-01T12:01:00"});
    let mut stored = a.clone();
    stored["earlier"] = json!([a, null, top]);
    let mut incoming = top.clone();
    incoming["earlier"] = json!([b, legacy, a, b]);
    assert_eq!(
        merge_geo_live(&stored, &incoming)["earlier"],
        json!([legacy, a, b])
    );
}

#[test]
fn extended_kinds_allow_only_their_scalar_metadata() {
    for (media, key, payload) in [
        (
            json!({"_":"MessageMediaVenue","geo":{"lat":1,"long":2,"accuracy_radius":10},"title":"Cafe","venue_type":"food","venue_id":"demo"}),
            "venue",
            json!({"lat":1,"long":2,"accuracy_radius":10,"title":"Cafe","venue_type":"food","venue_id":"demo"}),
        ),
        (
            json!({"_":"MessageMediaDice","emoticon":[],"value":6}),
            "dice",
            json!({"value":6}),
        ),
        (
            json!({"_":"MessageMediaInvoice","currency":"USD","total_amount":10}),
            "invoice",
            json!({"currency":"USD","total_amount":10,"test":false}),
        ),
        (
            json!({"_":"MessageMediaStory","peer":{"_":"PeerChannel","channel_id":1},"id":7}),
            "story",
            json!({"peer_id":-1_000_000_000_001i64,"story_id":7}),
        ),
        (
            json!({"_":"MessageMediaGiveaway","months":3,"channels":[1,2],"until_date":"2026-09-01T00:00:00"}),
            "giveaway",
            json!({"months":3,"channel_count":2,"until_date":"2026-09-01T00:00:00"}),
        ),
        (
            json!({"_":"MessageMediaGiveawayResults","winners_count":4}),
            "giveaway_results",
            json!({"winners_count":4}),
        ),
        (
            json!({"_":"MessageMediaGame","game":{"title":"Demo","extra":9}}),
            "game",
            json!({"title":"Demo"}),
        ),
        (
            json!({"_":"MessageMediaUnsupported"}),
            "unsupported",
            json!({}),
        ),
    ] {
        assert!(MEDIA_PAYLOAD_KEYS.contains(&key));
        assert_eq!(classify_media_type(&media), Some(key));
        assert_eq!(extract_media_payload(&media, None), Some((key, payload)));
    }
}
