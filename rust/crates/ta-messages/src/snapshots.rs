//! Decide what a poll or preview read would write, without database access.
use crate::items;
use serde_json::{Value, json};
use std::borrow::Cow;
use std::collections::BTreeSet;

pub const SNAPSHOT_RAW_KEYS: [(&str, &str); 2] = [("poll", "poll"), ("preview", "webpage")];

fn raw_data(value: &Value) -> Option<Cow<'_, Value>> {
    match value {
        Value::Object(_) => Some(Cow::Borrowed(value)),
        Value::String(s) if !s.is_empty() => serde_json::from_str::<Value>(s)
            .ok()
            .filter(Value::is_object)
            .map(Cow::Owned),
        Value::Null | Value::String(_) => Some(Cow::Owned(json!({}))),
        _ => None,
    }
}

pub fn observed_snapshot_states(raw: &Value) -> Value {
    let mut states = json!({});
    if let Some(raw) = raw_data(raw) {
        for (kind, key) in SNAPSHOT_RAW_KEYS {
            if raw[key].as_object().is_some_and(|o| !o.is_empty()) {
                states[kind] = raw[key].clone();
            }
        }
    }
    states
}

/// Partial updates keep the question, hidden counts and known quiz answers.
pub fn merge_poll_state(kept: &Value, incoming: &Value) -> Value {
    let mut state = if kept.is_object() {
        kept.clone()
    } else {
        json!({})
    };
    if let Some(fields) = incoming.as_object() {
        for (key, value) in fields {
            if key != "results" && !value.is_null() {
                state[key] = value.clone();
            }
        }
    }
    let tally = &incoming["results"];
    if !tally.is_object() {
        return state;
    }
    if !state["results"].is_object() {
        state["results"] = json!({});
    }
    let results = &mut state["results"];
    if !tally["total_voters"].is_null() {
        results["total_voters"] = tally["total_voters"].clone();
    }
    let options = items(&tally["results"]);
    if !options.is_empty() {
        // Only the incoming options have current counts. Keep quiz answers
        // absent from this tally separately until their counts return.
        let mut known: BTreeSet<_> = items(&results["results"])
            .iter()
            .filter(|old| old["correct"] == true)
            .filter_map(|old| old["option"].as_str())
            .chain(
                items(&results["correct_options"])
                    .iter()
                    .filter_map(Value::as_str),
            )
            .collect();
        let mut updated = options.to_vec();
        for entry in &mut updated {
            if entry["option"].as_str().is_some_and(|id| known.remove(id)) {
                entry["correct"] = true.into();
            }
        }
        if known.is_empty() {
            results.as_object_mut().unwrap().remove("correct_options");
        } else {
            results["correct_options"] = json!(known);
        }
        results["results"] = updated.into();
    } else if results.get("results").is_none() {
        results["results"] = tally["results"].clone();
    }
    state
}

#[derive(Debug, PartialEq)]
pub struct SnapshotPlan {
    /// Append these (kind, state) pairs to the history.
    pub rows: Vec<(&'static str, Value)>,
    /// Missing first captures keyed by raw_data key.
    pub fills: Value,
}

/// Compare against the newest row for each kind, falling back to the first
/// capture. Never overwrite malformed raw_data or fill from results alone.
pub fn snapshot_plan(archived: &Value, newest: &Value, observed: &Value) -> SnapshotPlan {
    let raw = raw_data(archived);
    let mut plan = SnapshotPlan {
        rows: vec![],
        fills: json!({}),
    };
    for (kind, key) in SNAPSHOT_RAW_KEYS {
        let incoming = &observed[kind];
        if !incoming.is_object() {
            continue;
        }
        let first = raw.as_deref().and_then(|r| r.get(key));
        let kept = newest
            .get(kind)
            .filter(|v| v.is_object())
            .or_else(|| first.filter(|v| v.is_object()));
        let state = if kind == "poll" {
            merge_poll_state(kept.unwrap_or(&Value::Null), incoming)
        } else {
            incoming.clone()
        };
        if kept == Some(&state) {
            continue;
        }
        let full = kind != "poll" || !items(&state["answers"]).is_empty();
        if full && raw.is_some() && first.is_none() && kept.is_none() {
            plan.fills[key] = state;
        } else {
            plan.rows.push((kind, state));
        }
    }
    plan
}

/// Rewriting unrelated message metadata must preserve first captures.
/// Returns a JSON object for readable input and leaves broken input intact.
pub fn keep_archived_snapshot_keys(archived: &Value, incoming: &Value) -> Value {
    let Some(raw) = raw_data(incoming) else {
        return incoming.clone();
    };
    let mut merged = raw.into_owned();
    let old = raw_data(archived);
    for (_, key) in SNAPSHOT_RAW_KEYS {
        if let Some(first) = old.as_deref().and_then(|o| o.get(key)) {
            merged[key] = first.clone();
        } else {
            merged.as_object_mut().unwrap().remove(key);
        }
    }
    merged
}
