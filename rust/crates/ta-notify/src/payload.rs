use std::io::{self, Write};

use serde::{Deserialize, Serialize};
use serde_json::{Value, ser::Formatter};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NotificationType {
    NewMessage,
    Edit,
    Delete,
    ChatUpdate,
    Pin,
    Reaction,
    /// Send identifiers and status only. The viewer fetches transcript text.
    Transcript,
}

#[derive(Serialize, Deserialize)]
pub struct Notification {
    #[serde(rename = "type")]
    pub kind: NotificationType,
    pub chat_id: i64,
    pub account_id: Option<i64>,
    pub data: Value,
}

impl Notification {
    /// Take ownership so truncation never modifies the caller's copy.
    pub fn new(
        kind: NotificationType,
        chat_id: i64,
        account_id: Option<i64>,
        mut data: Value,
    ) -> Self {
        if let Some(fields) = data.as_object_mut() {
            shorten(fields.get_mut("message").and_then(|m| m.get_mut("text")));
            if shorten(fields.get_mut("new_text")) {
                fields.remove("entities");
            }
            for key in ["entities", "media"] {
                if fields.get(key).is_some_and(nonempty) && wire_json(fields).len() > 6000 {
                    fields.remove(key);
                }
            }
        }
        Self {
            kind,
            chat_id,
            account_id,
            data,
        }
    }

    pub fn to_json(&self) -> String {
        wire_json(self)
    }
}

fn shorten(field: Option<&mut Value>) -> bool {
    if let Some(Value::String(text)) = field
        && let Some((offset, _)) = text.char_indices().nth(500)
    {
        text.truncate(offset);
        text.push('…');
        return true;
    }
    false
}

fn nonempty(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64() != Some(0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(m) => !m.is_empty(),
    }
}

// Match json.dumps' separators and ensure_ascii, including UTF-16 surrogate
// pairs. Otherwise the byte threshold would silently change for non-ASCII data.
struct WireFormat;

impl Formatter for WireFormat {
    fn begin_array_value<W: ?Sized + Write>(
        &mut self,
        writer: &mut W,
        first: bool,
    ) -> io::Result<()> {
        if !first {
            writer.write_all(b", ")?;
        }
        Ok(())
    }

    fn begin_object_key<W: ?Sized + Write>(
        &mut self,
        writer: &mut W,
        first: bool,
    ) -> io::Result<()> {
        self.begin_array_value(writer, first)
    }

    fn begin_object_value<W: ?Sized + Write>(&mut self, writer: &mut W) -> io::Result<()> {
        writer.write_all(b": ")
    }

    fn write_string_fragment<W: ?Sized + Write>(
        &mut self,
        writer: &mut W,
        fragment: &str,
    ) -> io::Result<()> {
        for unit in fragment.encode_utf16() {
            if unit < 0x7f {
                writer.write_all(&[unit as u8])?;
            } else {
                write!(writer, "\\u{unit:04x}")?;
            }
        }
        Ok(())
    }
}

fn wire_json(value: &impl Serialize) -> String {
    let mut serializer = serde_json::Serializer::with_formatter(Vec::new(), WireFormat);
    value
        .serialize(&mut serializer)
        .expect("serializable notification fields");
    String::from_utf8(serializer.into_inner()).expect("ASCII JSON")
}
