// SPDX-License-Identifier: GPL-3.0-or-later
use serde_json::{Value, json};
use std::fmt::Write;

/// Archive spans use UTF-16 offsets into Message::text. A rich message also
/// retains its block tree. Both can be obtained from ta_messages.
#[derive(Default, Clone, Debug)]
pub struct Formatting {
    pub grouped_id: Option<i64>,
    pub entities: Vec<Value>,
    pub rich_message: Option<Value>,
}

impl Formatting {
    pub fn raw(&self) -> Value {
        let mut raw = json!({});
        if let Some(id) = self.grouped_id.filter(|&id| id != 0) {
            raw["grouped_id"] = id.to_string().into();
        }
        raw["entities"] = self.entities.clone().into();
        if let Some(tree) = &self.rich_message {
            raw["rich_message"] = tree.clone();
        }
        raw
    }
}

// Match json.dumps defaults, including escaping both halves of astral
// characters. Keys retain insertion order, unlike the version hash.
pub(super) fn archive_json(value: &Value) -> String {
    match value {
        Value::Array(items) => format!(
            "[{}]",
            items
                .iter()
                .map(archive_json)
                .collect::<Vec<_>>()
                .join(", ")
        ),
        Value::Object(fields) => {
            let pairs = fields
                .iter()
                .map(|(key, v)| {
                    format!(
                        "{}: {}",
                        archive_json(&Value::String(key.clone())),
                        archive_json(v)
                    )
                })
                .collect::<Vec<_>>();
            format!("{{{}}}", pairs.join(", "))
        }
        Value::String(_) => {
            let mut out = String::new();
            for unit in value.to_string().encode_utf16() {
                if unit < 127 {
                    out.push(unit as u8 as char);
                } else {
                    write!(&mut out, "\\u{unit:04x}").unwrap();
                }
            }
            out
        }
        _ => value.to_string(),
    }
}
