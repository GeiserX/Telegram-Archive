//! Offline Telegram message conversion. Inputs follow Telethon's `to_dict()`
//! shape, with a constructor name in `_` (or `type`), ISO timestamps, signed
//! 64-bit IDs and base64 strings for bytes. Poll options also accept byte
//! arrays. Pass JSON null for an absent object. No helper fetches missing data.
//!
//! ```
//! use serde_json::json;
//! use ta_messages::{message_snapshot, observed_snapshot_states};
//!
//! let message = json!({"id": 1, "message": "Hello", "media": {
//!     "_": "MessageMediaWebPage", "webpage": {"_": "WebPage", "title": "Demo"}
//! }});
//! let row = message_snapshot(&message);
//! assert_eq!(row["text"], "Hello");
//! assert_eq!(observed_snapshot_states(&row["raw_data"])["preview"]["title"], "Demo");
//! ```

use serde_json::Value;

fn kind(value: &Value) -> &str {
    value["_"]
        .as_str()
        .or_else(|| value["type"].as_str())
        .unwrap_or_default()
}

fn items(value: &Value) -> &[Value] {
    value.as_array().map(Vec::as_slice).unwrap_or_default()
}

fn nonempty(value: &Value) -> Option<&str> {
    value.as_str().filter(|s| !s.is_empty())
}

fn snake_case(name: &str) -> String {
    let mut result = String::new();
    for ch in name.chars() {
        if ch.is_ascii_uppercase() && !result.is_empty() {
            result.push('_');
        }
        result.push(ch.to_ascii_lowercase());
    }
    result
}

mod filenames;
mod identity;
mod media;
mod message;
mod payload;
mod rich;
mod snapshots;

pub use filenames::*;
pub use identity::*;
pub use media::*;
pub use message::*;
pub use payload::*;
pub use rich::*;
pub use snapshots::*;
