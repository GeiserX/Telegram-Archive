use serde::Serialize;
use serde_json::{Serializer, ser::Formatter};
use std::io::{self, Write};

/// Use Python json.dumps separators and ASCII escapes for import markers
/// and message extras. Version hashes have a separate compact encoding.
pub fn archive_json(value: &impl Serialize) -> serde_json::Result<String> {
    let mut serializer = Serializer::with_formatter(Vec::new(), ArchiveFormat);
    value.serialize(&mut serializer)?;
    Ok(String::from_utf8(serializer.into_inner()).expect("UTF-8 JSON"))
}

struct ArchiveFormat;

impl Formatter for ArchiveFormat {
    fn begin_array_value<W: Write + ?Sized>(&mut self, w: &mut W, first: bool) -> io::Result<()> {
        if !first {
            w.write_all(b", ")?;
        }
        Ok(())
    }

    fn begin_object_key<W: Write + ?Sized>(&mut self, w: &mut W, first: bool) -> io::Result<()> {
        self.begin_array_value(w, first)
    }

    fn begin_object_value<W: Write + ?Sized>(&mut self, w: &mut W) -> io::Result<()> {
        w.write_all(b": ")
    }

    fn write_string_fragment<W: Write + ?Sized>(&mut self, w: &mut W, s: &str) -> io::Result<()> {
        for unit in s.encode_utf16() {
            if unit < 0x7f {
                w.write_all(&[unit as u8])?;
            } else {
                write!(w, "\\u{unit:04x}")?;
            }
        }
        Ok(())
    }
}
