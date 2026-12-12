use crate::{ChatSource, ExportWindow, Value};
use serde::Serialize;
use serde_json::{
    json,
    ser::{Formatter, Serializer},
};
use std::io::{self, Write};

pub fn export_chat_metadata(chat: &Value) -> Value {
    json!({"id":chat["id"],"ref":chat["ref"],"type":chat["type"],"title":chat["title"],"username":chat["username"]})
}

// Preserve insertion order and the spaces used by json.dumps(ensure_ascii=False).
struct Inline;
impl Formatter for Inline {
    fn begin_array_value<W: Write + ?Sized>(&mut self, w: &mut W, first: bool) -> io::Result<()> {
        if first { Ok(()) } else { w.write_all(b", ") }
    }
    fn begin_object_key<W: Write + ?Sized>(&mut self, w: &mut W, first: bool) -> io::Result<()> {
        self.begin_array_value(w, first)
    }
    fn begin_object_value<W: Write + ?Sized>(&mut self, w: &mut W) -> io::Result<()> {
        w.write_all(b": ")
    }
    fn write_f64<W: Write + ?Sized>(&mut self, w: &mut W, x: f64) -> io::Result<()> {
        let s = format!("{x:?}");
        if let Some((base, exp)) = s.split_once('e') {
            write!(w, "{base}e{:+03}", exp.parse::<i32>().unwrap())
        } else {
            w.write_all(s.as_bytes())
        }
    }
}
// The recovery export uses Python's pretty indentation with the same
// exponent spelling as chat exports. Stream each value at its parent depth.
struct Pretty {
    depth: usize,
    populated: bool,
}
impl Pretty {
    fn item<W: Write + ?Sized>(&self, w: &mut W, first: bool) -> io::Result<()> {
        if !first {
            w.write_all(b",")?;
        }
        write!(w, "\n{:width$}", "", width = self.depth)
    }
    fn open<W: Write + ?Sized>(&mut self, w: &mut W, token: u8) -> io::Result<()> {
        self.populated = false;
        self.depth += 2;
        w.write_all(&[token])
    }
    fn close<W: Write + ?Sized>(&mut self, w: &mut W, token: u8) -> io::Result<()> {
        self.depth -= 2;
        if self.populated {
            self.item(w, true)?;
        }
        w.write_all(&[token])
    }
}
impl Formatter for Pretty {
    fn begin_array<W: Write + ?Sized>(&mut self, w: &mut W) -> io::Result<()> {
        self.open(w, b'[')
    }
    fn end_array<W: Write + ?Sized>(&mut self, w: &mut W) -> io::Result<()> {
        self.close(w, b']')
    }
    fn begin_object<W: Write + ?Sized>(&mut self, w: &mut W) -> io::Result<()> {
        self.open(w, b'{')
    }
    fn end_object<W: Write + ?Sized>(&mut self, w: &mut W) -> io::Result<()> {
        self.close(w, b'}')
    }
    fn begin_array_value<W: Write + ?Sized>(&mut self, w: &mut W, first: bool) -> io::Result<()> {
        self.item(w, first)
    }
    fn begin_object_key<W: Write + ?Sized>(&mut self, w: &mut W, first: bool) -> io::Result<()> {
        self.item(w, first)
    }
    fn begin_object_value<W: Write + ?Sized>(&mut self, w: &mut W) -> io::Result<()> {
        Inline.begin_object_value(w)
    }
    fn end_array_value<W: Write + ?Sized>(&mut self, _: &mut W) -> io::Result<()> {
        self.populated = true;
        Ok(())
    }
    fn end_object_value<W: Write + ?Sized>(&mut self, _: &mut W) -> io::Result<()> {
        self.populated = true;
        Ok(())
    }
    fn write_f64<W: Write + ?Sized>(&mut self, w: &mut W, x: f64) -> io::Result<()> {
        Inline.write_f64(w, x)
    }
}

pub(crate) fn pretty(out: &mut impl Write, value: &Value, depth: usize) -> io::Result<()> {
    value.serialize(&mut Serializer::with_formatter(
        out,
        Pretty {
            depth,
            populated: false,
        },
    ))?;
    Ok(())
}

fn inline(out: &mut impl Write, value: &Value) -> io::Result<()> {
    value.serialize(&mut Serializer::with_formatter(out, Inline))?;
    Ok(())
}

// Keep the public shape even when a caller reuses a render row.
pub(crate) fn strip_paths(row: &mut Value) {
    if let Some(rows) = row.get_mut("transcripts").and_then(Value::as_array_mut) {
        for item in rows.iter_mut().filter_map(Value::as_object_mut) {
            item.shift_remove("copied_from_id");
        }
    }
    if let Some(media) = row.get_mut("media").and_then(Value::as_array_mut) {
        for item in media.iter_mut().filter_map(Value::as_object_mut) {
            item.shift_remove("file_path");
            item.shift_remove("downloaded");
        }
    }
    if let Some(versions) = row.get_mut("versions").and_then(Value::as_array_mut) {
        for version in versions {
            strip_paths(version);
        }
    }
}

pub fn write_chat_json(
    source: &mut dyn ChatSource,
    chat: &Value,
    window: &ExportWindow,
    out: &mut impl Write,
) -> io::Result<()> {
    let query = window.query(chat)?;
    out.write_all(b"{\n  \"chat\": ")?;
    inline(out, &export_chat_metadata(chat))?;
    if let Some(filters) = window.filters() {
        out.write_all(b",\n  \"filters\": ")?;
        inline(out, &filters)?;
    }
    out.write_all(b",\n  \"messages\": [\n")?;
    let mut line = Vec::new();
    let rows = source.messages(query, false)?;
    for (i, row) in
        crate::checked_rows(rows, Some(query.account_id), Some(query.chat_id)).enumerate()
    {
        let mut row = row?;
        if let Some(obj) = row.as_object_mut() {
            obj.retain(|key, _| {
                matches!(
                    key.as_str(),
                    "id" | "date"
                        | "sender"
                        | "text"
                        | "is_outgoing"
                        | "reply_to"
                        | "is_deleted"
                        | "deleted_at"
                        | "edit_date"
                        | "edit_hide"
                        | "media"
                        | "media_payload"
                        | "transcripts"
                        | "versions"
                        | "reaction_history"
                        | "snapshots"
                )
            });
        }
        strip_paths(&mut row);
        if i != 0 {
            out.write_all(b",\n")?;
        }
        line.clear();
        line.extend_from_slice(b"    ");
        inline(&mut line, &row)?;
        out.write_all(&line)?;
    }
    out.write_all(b"\n  ]\n}")
}

#[cfg(test)]
mod pretty_tests {
    use super::*;
    #[test]
    fn recovery_exponents_leave_text_and_empty_collections_intact() {
        let row = json!({"text":"1e-5","data":[{},[1e-5,1e20],[]],"a":{}});
        let mut output = Vec::new();
        pretty(&mut output, &row, 2).unwrap();
        assert_eq!(
            String::from_utf8(output).unwrap(),
            r#"{
    "text": "1e-5",
    "data": [
      {},
      [
        1e-05,
        1e+20
      ],
      []
    ],
    "a": {}
  }"#
        );
    }
}
