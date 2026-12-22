// SPDX-License-Identifier: GPL-3.0-or-later
//! Synthetic payloads only. These mirror `rust/parity/viewer/test_v10_shapes.py`; where
//! Python raises `ShapeError`, the Rust boundary keeps the value and reports its path.
use crate::{frame_in, http, manifest, route_in};
use axum::{
    Router,
    body::{Body, Bytes, to_bytes},
    http::{HeaderValue, Request, StatusCode, header},
    middleware,
    response::{IntoResponse, Response},
    routing::{get, post},
};
use chrono::Utc;
use chrono_tz::{Asia::Tokyo, Europe::Madrid, Tz};
use serde_json::{Value, json};
use tower::ServiceExt;

const CHAT: &str = "/api/chats/{chat_ref}";

fn message(extra: Value) -> Value {
    let mut row = json!({
        "id": 7,
        "date": "2026-01-02T03:04:05",
        "edit_date": null,
        "edit_hide": null,
        "created_at": "2026-01-02T03:04:06.250000",
        "is_outgoing": 1,
        "is_pinned": 0,
        "is_deleted": 0,
        "deleted_at": null,
        "sender_account_deleted_at": null,
        "version_count": 1,
        "raw_data": {"geo_live": {"at": "2026-01-02T03:04:05"}, "poll": {"closed": 0}},
        "media": {"id": "7_voice", "downloaded": true, "transcripts": [], "transcript": null},
        "reactions": [{"emoji": "x", "count": 1, "user_ids": []}],
        "removed_reactions": [],
        "reaction_history": [],
        "reaction_history_omitted": 0,
        "snapshots": {},
    });
    for (key, value) in extra.as_object().unwrap() {
        row[key] = value.clone();
    }
    row
}

fn mapped(method: &str, path: &str, payload: Value) -> Value {
    mapped_in(method, path, payload, &Utc)
}

fn mapped_in<Z: chrono::TimeZone>(method: &str, path: &str, mut payload: Value, zone: &Z) -> Value {
    let outcome = route_in(method, path, &mut payload, zone);
    assert!(outcome.problems.is_empty(), "{:?}", outcome.problems);
    payload
}

fn stats(value: Value) -> (Value, Vec<String>) {
    let mut body = json!({"first_message_date": value});
    let outcome = route_in("GET", &format!("{CHAT}/stats"), &mut body, &Utc);
    (body["first_message_date"].clone(), outcome.problems)
}

fn check(value: &str, expected: &str) {
    let (out, problems) = stats(json!(value));
    assert!(problems.is_empty(), "{value}: {problems:?}");
    assert_eq!(out, expected, "{value}");
}

#[test]
fn naive_is_utc_and_gains_z() {
    check("2026-01-02T03:04:05", "2026-01-02T03:04:05Z");
}

#[test]
fn microseconds_keep_six_digits_and_zero_fraction_is_dropped() {
    check("2026-01-02T03:04:05.000250", "2026-01-02T03:04:05.000250Z");
    check("2026-01-02T03:04:05.000000", "2026-01-02T03:04:05Z");
}

#[test]
fn short_fraction_is_padded_and_long_fraction_cut() {
    check("2026-01-02T03:04:05.5", "2026-01-02T03:04:05.500000Z");
    check(
        "2026-01-02T03:04:05.123456999",
        "2026-01-02T03:04:05.123456Z",
    );
}

#[test]
fn offsets_become_the_same_instant_in_utc() {
    check(
        "2026-01-02T03:04:05.503118+00:00",
        "2026-01-02T03:04:05.503118Z",
    );
    check("2026-01-02T03:04:05Z", "2026-01-02T03:04:05Z");
    check("2026-01-02T01:30:00+02:00", "2026-01-01T23:30:00Z");
    check("2026-01-01T23:30:00-01:15", "2026-01-02T00:45:00Z");
    // What the Rust listener writes with `to_rfc3339`: nine digits and +00:00.
    check(
        "2026-01-02T03:04:05.123456789+00:00",
        "2026-01-02T03:04:05.123456Z",
    );
}

#[test]
fn space_separator_and_null() {
    check("2026-01-02 03:04:05", "2026-01-02T03:04:05Z");
    assert_eq!(stats(Value::Null), (Value::Null, vec![]));
}

#[test]
fn unexpected_values_are_kept_and_reported_by_path() {
    for bad in [
        json!("yesterday"),
        json!("2026-01-02"),
        json!("2026-13-02T03:04:05"),
        json!("2026-01-02T24:00:00"),
        json!("0000-01-02T03:04:05"),
        json!("2026-01-02T03:04:05.1234567890"),
        json!("2026-01-02T03:04:05+0100"),
        json!(1_735_689_600),
        json!(true),
    ] {
        let (out, problems) = stats(bad.clone());
        assert_eq!(out, bad);
        assert_eq!(problems.len(), 1, "{bad}");
        assert!(
            problems[0].starts_with("$.first_message_date: "),
            "{problems:?}"
        );
        assert!(
            !problems[0].contains("1735689600"),
            "a value never reaches the log"
        );
    }
}

#[test]
fn listener_start_is_read_in_the_backup_zone() {
    let payload = json!({"listeners": [{
        "account_id": 1, "active": true, "active_since": "2026-07-01T12:00:00",
        "last_update_at": "2026-07-01T10:00:30.000100+00:00",
        "deletions_blocked": 0, "last_rate_limit_at": null,
    }]});
    let madrid = mapped_in("GET", "/api/status", payload.clone(), &Madrid);
    assert_eq!(
        madrid["listeners"][0]["active_since"],
        "2026-07-01T10:00:00Z"
    );
    assert_eq!(
        madrid["listeners"][0]["last_update_at"],
        "2026-07-01T10:00:30.000100Z"
    );
    assert_eq!(madrid["listeners"][0]["deletions_blocked"], 0);
    let utc = mapped("GET", "/api/status", payload);
    assert_eq!(utc["listeners"][0]["active_since"], "2026-07-01T12:00:00Z");
    // The Rust listener writes six fraction digits, always.
    let rust = json!({"listener_active_since": "2026-07-01T12:00:00.000000"});
    assert_eq!(
        mapped_in("GET", "/api/stats", rust, &Madrid)["listener_active_since"],
        "2026-07-01T10:00:00Z"
    );
}

#[test]
fn local_value_with_offset_ignores_the_backup_zone() {
    let body = json!({"listener_active_since": "2026-07-01T12:00:00Z"});
    let out = mapped_in("GET", "/api/stats", body, &Tokyo);
    assert_eq!(out["listener_active_since"], "2026-07-01T12:00:00Z");
}

#[test]
fn local_times_around_a_change_follow_python_fold_zero() {
    let local = |text: &str, zone: &Tz| {
        let body = json!({"listener_active_since": text});
        mapped_in("GET", "/api/stats", body, zone)["listener_active_since"].clone()
    };
    // 02:30 does not exist in Madrid on 2026-03-29; fold=0 uses +01:00 from before.
    assert_eq!(
        local("2026-03-29T02:30:00", &Madrid),
        "2026-03-29T01:30:00Z"
    );
    // 02:30 happens twice on 2026-10-25; fold=0 is the first, at +02:00.
    assert_eq!(
        local("2026-10-25T02:30:00", &Madrid),
        "2026-10-25T00:30:00Z"
    );
}

#[test]
fn output_is_a_fixed_point() {
    let path = format!("{CHAT}/messages");
    let rows = json!([message(json!({"edit_date": "2026-01-02T03:04:06+00:00"}))]);
    let once = mapped("GET", &path, rows);
    let mut twice = once.clone();
    let outcome = route_in("GET", &path, &mut twice, &Utc);
    assert_eq!(twice, once);
    assert!(!outcome.changed && outcome.problems.is_empty());
}

#[test]
fn zero_and_one_become_booleans() {
    let body = mapped(
        "POST",
        "/api/admin/tokens",
        json!({"id": 5, "no_download": 1, "expires_at": null}),
    );
    assert_eq!(
        body,
        json!({"id": 5, "no_download": true, "expires_at": null})
    );
    let body = mapped(
        "POST",
        "/api/admin/viewers",
        json!({"is_active": 1, "no_download": 0}),
    );
    assert_eq!(body, json!({"is_active": true, "no_download": false}));
}

#[test]
fn booleans_and_nulls_pass() {
    let body = json!({"authenticated": true, "no_download": null});
    assert_eq!(mapped("GET", "/api/auth/check", body.clone()), body);
}

#[test]
fn other_flag_values_are_kept_and_reported() {
    for bad in [
        json!(2),
        json!(-1),
        json!("1"),
        json!("true"),
        json!(1.0),
        json!([]),
    ] {
        let mut body = json!({"is_revoked": bad.clone()});
        let outcome = route_in("PUT", "/api/admin/tokens/9", &mut body, &Utc);
        assert_eq!(body["is_revoked"], bad);
        assert!(outcome.problems[0].starts_with("$.is_revoked: "), "{bad}");
    }
}

#[test]
fn edit_hide_keeps_its_three_states() {
    let rows = json!([
        message(json!({"edit_hide": 1})),
        message(json!({"edit_hide": 0})),
        message(json!({"edit_hide": null})),
    ]);
    let body = mapped("GET", &format!("{CHAT}/pinned"), rows);
    let states: Vec<_> = body
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["edit_hide"].clone())
        .collect();
    assert_eq!(states, [json!(1), json!(0), Value::Null]);
}

#[test]
fn edit_hide_stays_integer_on_all_message_routes() {
    for path in [format!("{CHAT}/messages"), format!("{CHAT}/pinned")] {
        let rows = json!([
            message(json!({"edit_hide": 1})),
            message(json!({"edit_hide": 0})),
            message(json!({"edit_hide": null})),
        ]);
        let body = mapped("GET", &path, rows);
        let arr = body.as_array().unwrap();
        assert_eq!(arr[0]["edit_hide"].as_i64(), Some(1), "{path} edit_hide=1");
        assert_eq!(arr[1]["edit_hide"].as_i64(), Some(0), "{path} edit_hide=0");
        assert!(arr[2]["edit_hide"].is_null(), "{path} edit_hide=null");
    }
    for value in [1i64, 0] {
        let by_date = mapped(
            "GET",
            &format!("{CHAT}/messages/by-date"),
            message(json!({"edit_hide": value})),
        );
        assert_eq!(
            by_date["edit_hide"].as_i64(),
            Some(value),
            "by-date edit_hide={value}"
        );
    }
}

#[test]
fn message_changes_only_named_fields() {
    let mut row = message(json!({
        "removed_reactions": [{"emoji": "x", "count": 1, "count_before": 2, "removed_at": "2026-01-03T00:00:00"}],
        "reaction_history": [
            {"emoji": "x", "count": 0, "previous_count": 1, "observed_at": "2026-01-03T00:00:00"},
            {"emoji": "x", "count": 1, "previous_count": 0, "observed_at": "2026-01-03T00:00:00.000001"}
        ],
        "snapshots": {"poll": {"payload": {"closed": 1}, "observed_at": "2026-01-03T00:00:00", "count": 1}},
    }));
    row["media"]["transcripts"] =
        json!([{"id": 1, "status": "done", "requested_at": "2026-01-03T00:00:00"}]);
    let before = row.clone();
    let out = mapped("GET", &format!("{CHAT}/messages"), json!([row]))[0].clone();
    let mut expected = before.clone();
    expected["date"] = json!("2026-01-02T03:04:05Z");
    expected["created_at"] = json!("2026-01-02T03:04:06.250000Z");
    expected["is_outgoing"] = json!(true);
    expected["is_pinned"] = json!(false);
    expected["is_deleted"] = json!(false);
    expected["removed_reactions"][0]["removed_at"] = json!("2026-01-03T00:00:00Z");
    expected["reaction_history"][0]["observed_at"] = json!("2026-01-03T00:00:00Z");
    expected["reaction_history"][1]["observed_at"] = json!("2026-01-03T00:00:00.000001Z");
    expected["snapshots"]["poll"]["observed_at"] = json!("2026-01-03T00:00:00Z");
    expected["media"]["transcripts"][0]["requested_at"] = json!("2026-01-03T00:00:00Z");
    assert_eq!(out, expected);
    assert_eq!(
        out["raw_data"], before["raw_data"],
        "stored Telegram data keeps its types"
    );
    assert_eq!(out["version_count"], 1);
    assert_eq!(out["reaction_history_omitted"], 0);
}

#[test]
fn absent_fields_stay_absent() {
    assert_eq!(
        mapped("GET", &format!("{CHAT}/messages"), json!([{"id": 1}])),
        json!([{"id": 1}])
    );
    let auth = json!({"authenticated": false});
    assert_eq!(mapped("GET", "/api/auth/check", auth.clone()), auth);
}

#[test]
fn routes_without_fields_are_not_listed() {
    for (method, path) in [
        ("GET", "/api/chats/room/messages/search-count"),
        ("GET", "/api/folders"),
        ("GET", "/api/chats/room/export"),
        ("GET", "/media/room/7_photo"),
        ("GET", "/api/chats/room/messages/dates"),
        ("DELETE", "/api/admin/tokens"),
        ("GET", "/api/chats/"),
        ("GET", "/api/chats/room/messages/"),
    ] {
        assert!(manifest::route(method, path).is_none(), "{method} {path}");
    }
}

#[test]
fn concrete_paths_and_query_strings_resolve() {
    let rows = json!([message(json!({}))]);
    let by_template = mapped("GET", &format!("{CHAT}/messages"), rows.clone());
    assert_eq!(
        mapped("GET", "/api/chats/sample-room/messages?limit=1", rows),
        by_template
    );
    let version = json!([{"date": "2026-01-02T03:04:05", "captured_at": "2026-01-02T03:04:06", "media_only": true}]);
    let out = mapped("GET", "/api/chats/sample-room/messages/7/versions", version);
    assert_eq!(out[0]["captured_at"], "2026-01-02T03:04:06Z");
    assert_eq!(
        mapped("get", "/api/chats/sample-room", json!({"is_forum": 1})),
        json!({"is_forum": true})
    );
    // by-date is a literal segment, not a message id.
    let by_date = mapped(
        "GET",
        "/api/chats/room/messages/by-date",
        json!({"is_pinned": 1}),
    );
    assert_eq!(by_date, json!({"is_pinned": true}));
}

#[test]
fn a_shape_v10_has_no_rule_for_is_reported() {
    let mut body = json!({"detail": "not a list"});
    let outcome = route_in("GET", "/api/chats/r/messages", &mut body, &Utc);
    assert!(outcome.problems[0].contains("expected list"));
    assert_eq!(body, json!({"detail": "not a list"}));
    let mut rows = json!([message(json!({"media": "7_photo"}))]);
    let outcome = route_in("GET", "/api/chats/r/messages", &mut rows, &Utc);
    assert!(
        outcome
            .problems
            .iter()
            .any(|p| p.starts_with("$[0].media: expected object"))
    );
    assert_eq!(
        rows[0]["date"], "2026-01-02T03:04:05Z",
        "the rest is still converted"
    );
}

#[test]
fn custom_emoji_values_are_checked_per_id() {
    let body = json!({"8": {"kind": "image", "alt": "x", "text_color": false, "ready": true}});
    assert_eq!(mapped("GET", "/api/custom-emoji", body.clone()), body);
    let mut bad = json!({"8": {"ready": "yes"}});
    let outcome = route_in("GET", "/api/custom-emoji", &mut bad, &Utc);
    assert!(outcome.problems[0].starts_with("$.8.ready: "));
}

#[test]
fn documented_status_example() {
    let status = json!({
        "backup": {"last_run": "2026-09-28T03:00:12Z", "in_progress": false},
        "stats_calculated_at": "2026-09-28T00:00:05",
        "listeners": [{
            "account_id": 1, "active": true, "active_since": "2026-09-27T18:04:40",
            "last_update_at": "2026-09-28T09:41:12.503118+00:00",
            "deletions_blocked": 0, "last_rate_limit_at": null,
        }],
        "media": {"downloaded": 1200, "pending": 3, "exhausted": 0, "skipped": 45},
        "database": {"backend": "postgresql", "size_bytes": 734_003_200},
    });
    let out = mapped("GET", "/api/status", status.clone());
    assert_eq!(out["backup"]["last_run"], "2026-09-28T03:00:12Z");
    assert_eq!(out["stats_calculated_at"], "2026-09-28T00:00:05Z");
    assert_eq!(out["listeners"][0]["active_since"], "2026-09-27T18:04:40Z");
    assert_eq!(
        out["listeners"][0]["last_update_at"],
        "2026-09-28T09:41:12.503118Z"
    );
    assert_eq!(
        out["media"], status["media"],
        "media.downloaded on /api/status is a count"
    );
    assert_eq!(out["database"], status["database"]);
    let madrid = mapped_in("GET", "/api/status", status, &Madrid);
    assert_eq!(
        madrid["listeners"][0]["active_since"],
        "2026-09-27T16:04:40Z"
    );
}

#[test]
fn changes_next_before_follows_the_rows() {
    let body = json!({
        "changes": [{"kind": "deleted", "date": "2026-01-02T03:04:05", "cursor": "<cursor-0>"}],
        "next_cursor": "<last>", "next_before": "2026-01-02T03:04:05",
    });
    let out = mapped("GET", "/api/changes", body);
    assert_eq!(out["next_before"], out["changes"][0]["date"]);
    assert_eq!(out["next_cursor"], "<last>");
}

fn frame(value: Value) -> Value {
    let mut value = value;
    let outcome = frame_in(&mut value, &Utc);
    assert!(outcome.problems.is_empty(), "{:?}", outcome.problems);
    value
}

#[test]
fn new_message_frame_uses_the_message_fields() {
    let out = frame(
        json!({"type": "new_message", "chat_ref": "sample-room", "message": {
            "id": 1, "date": "2026-01-02T03:04:05+00:00", "edit_hide": null, "is_outgoing": 0,
            "text_may_be_truncated": false,
            "media": {"id": "1_photo", "downloaded": true, "no_download": true},
        }}),
    );
    assert_eq!(out["message"]["date"], "2026-01-02T03:04:05Z");
    assert_eq!(out["message"]["is_outgoing"], false);
    assert_eq!(out["message"]["edit_hide"], Value::Null);
}

#[test]
fn edit_delete_and_pin_frames() {
    let edit = json!({"type": "edit", "chat_ref": "r", "message_id": 1, "new_text": "a",
        "edit_date": "2026-01-02T03:04:05+00:00", "edit_hide": 1});
    let mut expected = edit.clone();
    expected["edit_date"] = json!("2026-01-02T03:04:05Z");
    expected["edit_hide"] = json!(true);
    assert_eq!(frame(edit), expected);
    // The viewer's own feed formats NaiveDateTime with Debug, which writes three digits.
    let delete = json!({"type": "delete", "chat_ref": "r", "message_id": 1,
        "deletion_mode": "soft", "deleted_at": "2026-01-02T03:04:05.500"});
    assert_eq!(frame(delete)["deleted_at"], "2026-01-02T03:04:05.500000Z");
    let pin = json!({"type": "pin", "chat_ref": "r", "message_ids": [1], "pinned": 1});
    assert_eq!(frame(pin)["pinned"], true);
}

#[test]
fn realtime_and_control_frames_are_unchanged() {
    for value in [
        json!({"type": "new_message", "chat_ref": "sample-room", "message": {"id": 1, "text": "sample"}}),
        json!({"type": "edit", "chat_ref": "sample-room", "message_id": 1, "new_text": "after",
            "edit_date": null, "edit_hide": null}),
        json!({"type": "pin", "chat_ref": "sample-room", "message_ids": [1], "pinned": true}),
        json!({"type": "reaction", "chat_ref": "sample-room", "message_id": 1, "reactions": []}),
        json!({"type": "transcript", "chat_ref": "sample-room", "message_id": 1, "transcript_id": null, "status": "done"}),
        json!({"type": "delete", "chat_ref": "sample-room", "message_id": 1, "deletion_mode": "hard", "deleted_at": null}),
        json!({"type": "pong"}),
        json!({"type": "subscribe_denied", "chat_ref": "missing", "reason": "subscription_limit"}),
        json!({"no_type": 1, "date": "2026-01-02T03:04:05"}),
    ] {
        let mut copy = value.clone();
        let outcome = frame_in(&mut copy, &Utc);
        assert_eq!(copy, value);
        assert!(!outcome.changed);
    }
}

// #1010: a Telegram photo id is a 64-bit integer, which a browser's
// JSON.parse rounds above 2^53. v10 sends it as a string of digits, as it
// already sends a custom emoji's document_id.
#[test]
fn avatar_photo_id_is_sent_as_a_string_of_digits() {
    let list = mapped(
        "GET",
        "/api/chats",
        json!({"chats": [
            {"id": 123456789, "avatar_photo_id": 5_123_456_789_012_345_678_i64},
            {"id": 123456790, "avatar_photo_id": null},
            {"id": 123456791},
        ], "has_more": false}),
    );
    assert_eq!(
        list["chats"][0]["avatar_photo_id"],
        json!("5123456789012345678")
    );
    assert_eq!(list["chats"][0]["id"], json!(123456789));
    assert_eq!(list["chats"][1]["avatar_photo_id"], Value::Null);
    assert!(list["chats"][2].get("avatar_photo_id").is_none());
    let one = mapped(
        "GET",
        "/api/chats/room",
        json!({"avatar_photo_id": -5_123_456_789_012_345_678_i64}),
    );
    assert_eq!(one["avatar_photo_id"], json!("-5123456789012345678"));
    // Already a string of digits: a fixed point.
    assert_eq!(mapped("GET", "/api/chats/room", one.clone()), one);
    // Anything else is kept and reported by its path.
    for bad in [json!("12a"), json!(1.5), json!(true), json!([])] {
        let mut body = json!({"avatar_photo_id": bad.clone()});
        let outcome = route_in("GET", "/api/chats/room", &mut body, &Utc);
        assert_eq!(body["avatar_photo_id"], bad);
        assert_eq!(outcome.problems.len(), 1, "{bad}");
        assert!(
            outcome.problems[0].starts_with("$.avatar_photo_id: "),
            "{bad}"
        );
    }
}

#[tokio::test]
async fn avatar_photo_id_leaves_the_http_layer_as_exact_digits() {
    let router = app(Router::new().route(
        "/api/chats",
        get(|| async {
            axum::Json(json!({"chats": [{"avatar_photo_id": 5_123_456_789_012_345_678_i64}], "has_more": false}))
        }),
    ));
    let body = bytes(call(router, "GET", "/api/chats").await).await;
    assert_eq!(
        body,
        r#"{"chats":[{"avatar_photo_id":"5123456789012345678"}],"has_more":false}"#
    );
}

#[test]
fn every_field_has_one_kind_and_no_duplicates() {
    let rows = manifest::rows();
    let mut names: Vec<_> = rows.iter().map(|(m, r, f, _)| (m, r, f)).collect();
    names.sort();
    names.dedup();
    assert_eq!(names.len(), rows.len(), "a field is listed twice");
}

#[test]
fn document_lists_exactly_the_manifest() {
    let doc = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../../docs/rust-rewrite/API-10.md");
    let text = std::fs::read_to_string(&doc).expect("the v10 field list must be checked in");
    let mut documented: Vec<(String, String, String, String)> = text
        .lines()
        .filter_map(|line| {
            // | `GET` | `/api/stats` | `show_stats` | boolean | boolean |
            let cells: Vec<_> = line.split(" | ").collect();
            let unquote = |s: &str| s.strip_prefix('`')?.strip_suffix('`').map(str::to_owned);
            let method = unquote(cells.first()?.strip_prefix("| ")?)?;
            let kind = *cells.get(3)?;
            let wanted = matches!(method.as_str(), "GET" | "POST" | "PUT" | "DELETE" | "WS")
                && matches!(kind, "utc-time" | "local-time" | "boolean" | "id-string");
            if !wanted {
                return None;
            }
            Some((
                method,
                unquote(cells[1])?,
                unquote(cells[2])?,
                kind.to_owned(),
            ))
        })
        .collect();
    let mut listed: Vec<_> = manifest::rows()
        .into_iter()
        .map(|(m, r, f, k)| (m, r, f, k.to_owned()))
        .collect();
    documented.sort();
    listed.sort();
    assert_eq!(documented, listed);
    assert_eq!(listed.len(), 227);
}

// The HTTP boundary, driven through a real axum router.

async fn call(app: Router, method: &str, uri: &str) -> Response {
    let request = Request::builder()
        .method(method)
        .uri(uri)
        .body(Body::empty())
        .unwrap();
    app.oneshot(request).await.unwrap()
}

async fn bytes(response: Response) -> Bytes {
    to_bytes(response.into_body(), usize::MAX).await.unwrap()
}

fn app(router: Router) -> Router {
    router.layer(middleware::from_fn(http::layer))
}

#[tokio::test]
async fn listed_json_is_rewritten_and_other_headers_are_kept() {
    let router = app(Router::new().route(
        "/api/chats/{chat_ref}",
        get(|| async {
            (
                [
                    (header::SET_COOKIE, "session=synthetic"),
                    (header::CACHE_CONTROL, "no-store"),
                ],
                axum::Json(
                    json!({"zeta": 1, "is_forum": 1, "alpha": 9_007_199_254_740_993_u64,
                    "size": 13.0, "small": 0.1, "created_at": "2026-01-02 03:04:05"}),
                ),
            )
        }),
    ));
    let response = call(router, "GET", "/api/chats/room").await;
    assert_eq!(response.status(), StatusCode::OK);
    let headers = response.headers().clone();
    assert_eq!(headers[header::SET_COOKIE], "session=synthetic");
    assert_eq!(headers[header::CACHE_CONTROL], "no-store");
    assert_eq!(headers[header::CONTENT_TYPE], "application/json");
    let body = bytes(response).await;
    // Key order, large integers and float digits survive the round trip.
    assert_eq!(
        body,
        r#"{"zeta":1,"is_forum":true,"alpha":9007199254740993,"size":13.0,"small":0.1,"created_at":"2026-01-02T03:04:05Z"}"#
    );
}

#[tokio::test]
async fn an_explicit_content_length_is_updated() {
    let router = app(Router::new().route(
        "/api/admin/viewers",
        post(|| async {
            let body = r#"{"is_active":1,"no_download":0}"#;
            (
                [
                    (header::CONTENT_TYPE, "application/json; charset=utf-8"),
                    (header::CONTENT_LENGTH, "31"),
                ],
                body,
            )
        }),
    ));
    let response = call(router, "POST", "/api/admin/viewers").await;
    let length = response.headers()[header::CONTENT_LENGTH].clone();
    let body = bytes(response).await;
    assert_eq!(body, r#"{"is_active":true,"no_download":false}"#);
    assert_eq!(length, HeaderValue::from(body.len()));
}

#[tokio::test]
async fn unchanged_payloads_keep_their_exact_bytes() {
    // Already v10: no rewrite, so even spacing and key order are the handler's own.
    let raw = r#"{ "authenticated": true,  "b": 1, "a": 2 }"#;
    let router = app(Router::new().route(
        "/api/auth/check",
        get(move || async move { ([(header::CONTENT_TYPE, "application/json")], raw) }),
    ));
    assert_eq!(
        bytes(call(router, "GET", "/api/auth/check").await).await,
        raw
    );
}

#[tokio::test]
async fn errors_streams_unlisted_routes_and_other_types_pass_untouched() {
    const NAIVE: &str = r#"{"is_forum":1,"created_at":"2026-01-02T03:04:05"}"#;
    let naive = NAIVE;
    fn json() -> [(header::HeaderName, &'static str); 1] {
        [(header::CONTENT_TYPE, "application/json")]
    }
    let router = app(Router::new()
        .route(
            "/api/chats/{chat_ref}",
            get(|| async { (StatusCode::NOT_FOUND, json(), NAIVE).into_response() }),
        )
        .route(
            "/api/chats/{chat_ref}/messages",
            get(|| async {
                // A stream has no exact size, so the boundary must not buffer it.
                let chunks = futures_util::stream::iter([Ok::<_, std::convert::Infallible>(NAIVE)]);
                (json(), Body::from_stream(chunks)).into_response()
            }),
        )
        .route(
            "/api/chats/{chat_ref}/stats",
            get(|| async { ([(header::CONTENT_TYPE, "text/plain")], NAIVE) }),
        )
        .route(
            "/api/chats/{chat_ref}/export",
            get(|| async { (json(), NAIVE) }),
        )
        .route(
            "/api/chats/{chat_ref}/topics",
            get(|| async {
                (
                    [
                        (header::CONTENT_TYPE, "application/json"),
                        (header::CONTENT_ENCODING, "identity"),
                    ],
                    NAIVE,
                )
            }),
        ));
    for uri in [
        "/api/chats/room",
        "/api/chats/room/messages",
        "/api/chats/room/stats",
        "/api/chats/room/export",
        "/api/chats/room/topics",
    ] {
        assert_eq!(
            bytes(call(router.clone(), "GET", uri).await).await,
            naive,
            "{uri}"
        );
    }
}

#[tokio::test]
async fn a_large_page_uses_the_same_boolean_contract() {
    // Pad with legal JSON whitespace so the regression does not allocate
    // millions of parsed rows. The old 64 MiB fallback returned an integer.
    let router = app(Router::new().route(
        "/api/chats/room",
        get(|| async {
            let mut body = " ".repeat(64 * 1024 * 1024);
            body.push_str(r#"{"is_forum":1}"#);
            ([(header::CONTENT_TYPE, "application/json")], body)
        }),
    ));
    let response = call(router, "GET", "/api/chats/room").await;
    assert_eq!(bytes(response).await, r#"{"is_forum":true}"#);
}

#[tokio::test]
async fn head_matches_shaped_get_headers_and_preserves_explicit_405() {
    let raw = r#"[{"id":1,"date":"2026-01-02T03:04:05","is_pinned":1}]"#;
    let inner = Router::new()
        .route(
            "/api/chats/{chat_ref}/pinned",
            get(move || async move {
                (
                    [
                        (header::CONTENT_TYPE, "application/json".to_owned()),
                        (header::CONTENT_LENGTH, raw.len().to_string()),
                    ],
                    raw,
                )
            }),
        )
        .route(
            "/api/chats",
            get(|| async { axum::Json(json!({"chats": []})) })
                .head(|| async { StatusCode::METHOD_NOT_ALLOWED }),
        );
    let router = crate::wrap(inner);

    let get_resp = call(router.clone(), "GET", "/api/chats/room/pinned").await;
    assert_eq!(get_resp.status(), StatusCode::OK);
    let get_ct = get_resp.headers()[header::CONTENT_TYPE].clone();
    let get_cl = get_resp.headers()[header::CONTENT_LENGTH].clone();
    let get_body = bytes(get_resp).await;
    assert_eq!(get_cl, get_body.len().to_string());
    assert_ne!(get_body.len(), raw.len());

    let head_resp = call(router.clone(), "HEAD", "/api/chats/room/pinned").await;
    assert_eq!(head_resp.status(), StatusCode::OK);
    assert_eq!(head_resp.headers()[header::CONTENT_TYPE], get_ct);
    assert_eq!(head_resp.headers()[header::CONTENT_LENGTH], get_cl);
    assert!(bytes(head_resp).await.is_empty());

    let denied = call(router, "HEAD", "/api/chats").await;
    assert_eq!(denied.status(), StatusCode::METHOD_NOT_ALLOWED);
}

#[tokio::test]
async fn head_wrapper_drops_range_header_when_synthesizing_get() {
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };
    let raw = r#"[{"id":1,"date":"2026-01-02T03:04:05","is_pinned":1}]"#;
    let saw_get = Arc::new(AtomicBool::new(false));
    let seen = saw_get.clone();
    let inner = Router::new().route(
        "/api/chats/{chat_ref}/pinned",
        get(
            move |method: axum::http::Method, headers: axum::http::HeaderMap| {
                let seen = seen.clone();
                async move {
                    if method == axum::http::Method::GET {
                        seen.store(true, Ordering::SeqCst);
                        assert!(
                            !headers.contains_key(header::RANGE),
                            "synthesized GET for HEAD must not forward Range"
                        );
                    }
                    (
                        [
                            (header::CONTENT_TYPE, "application/json".to_owned()),
                            (header::CONTENT_LENGTH, raw.len().to_string()),
                        ],
                        raw,
                    )
                }
            },
        ),
    );
    let router = crate::wrap(inner);
    let req = Request::builder()
        .method("HEAD")
        .uri("/api/chats/room/pinned")
        .header(header::RANGE, "bytes=0-1")
        .body(Body::empty())
        .unwrap();
    let resp = router.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(saw_get.load(Ordering::SeqCst));
    assert!(bytes(resp).await.is_empty());
}

#[cfg(unix)]
#[tokio::test]
async fn http_status_uses_the_first_occurrence_in_autumn() {
    // Isolate TZ and chrono's per-thread local zone cache from other tests.
    const CHILD: &str = "TA_TEST_LOCAL_FOLD";
    if std::env::var_os(CHILD).is_none() {
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .arg("http_status_uses_the_first_occurrence_in_autumn")
            .env("TZ", "Europe/Madrid")
            .env(CHILD, "1")
            .status()
            .unwrap();
        assert!(status.success());
        return;
    }
    let app = http::wrap(Router::new().route(
        "/api/status",
        get(async || axum::Json(json!({"listeners": [{"active_since": "2026-10-25T02:30:00"}]}))),
    ));
    let response = app
        .oneshot(
            Request::builder()
                .uri("/api/status")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let status: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(
        status["listeners"][0]["active_since"],
        "2026-10-25T00:30:00Z"
    );
}
