//! Forward-only ZIP. Entries use 32-bit data descriptors for compatibility
//! with desktop extractors. Directory offsets and counts can require ZIP64.
//! Only finish() writes a directory. Dropping on error leaves an invalid ZIP.
use crate::{CHUNK, invalid};
use flate2::{Compression, write::DeflateEncoder};
use jiff::{Timestamp, tz::Offset};
use std::io::{self, Read, Write};

struct Sink<W> {
    out: W,
    offset: u64,
}
impl<W: Write> Write for Sink<W> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        let n = self.out.write(&data[..data.len().min(CHUNK)])?;
        self.offset += n as u64;
        Ok(n)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.out.flush()
    }
}

pub(crate) struct Zip<W> {
    sink: Sink<W>,
    prefix: String,
    directory: Vec<u8>,
    count: u64,
    buffer: Vec<u8>,
}

// ZIP records contain little-endian fields of mixed widths.
macro_rules! fields {
    ($out:expr, $($field:expr),+ $(,)?) => {
        $( $out.write_all(&($field).to_le_bytes())?; )+
    };
}

impl<W: Write> Zip<W> {
    pub fn new(out: W, prefix: String) -> Self {
        Self {
            sink: Sink { out, offset: 0 },
            prefix,
            directory: Vec::new(),
            count: 0,
            buffer: vec![0; CHUNK],
        }
    }
    pub fn text(&mut self, name: &str, s: &str) -> io::Result<()> {
        self.entry(name, s.as_bytes(), s.len() as u64, true)
    }
    pub fn store(&mut self, name: &str, input: impl Read, size: u64) -> io::Result<()> {
        self.entry(name, input, size, false)
    }
    fn entry(
        &mut self,
        name: &str,
        mut input: impl Read,
        size: u64,
        compress: bool,
    ) -> io::Result<()> {
        let name = format!("{}{name}", self.prefix);
        let len = u16::try_from(name.len()).map_err(|_| invalid("ZIP entry name too long"))?;
        let size = u32::try_from(size).map_err(|_| invalid("ZIP entry too large"))?;
        let start = self.sink.offset;
        let now = Offset::UTC.to_datetime(Timestamp::now());
        let time =
            (now.hour() as u16) << 11 | (now.minute() as u16) << 5 | (now.second() as u16 / 2);
        let date = ((now.year().clamp(1980, 2107) - 1980) as u16) << 9
            | (now.month() as u16) << 5
            | now.day() as u16;
        let method = if compress { 8u16 } else { 0 };
        let flags = 0x0808u16; // UTF-8 and a trailing descriptor
        fields!(
            self.sink,
            0x04034b50u32,
            20u16,
            flags,
            method,
            time,
            date,
            0u32,
            0u32,
            0u32,
            len,
            0u16
        );
        self.sink.write_all(name.as_bytes())?;
        let body = self.sink.offset;
        let mut hash = crc32fast::Hasher::new();
        let mut remaining = u64::from(size);
        let mut transfer = |dest: &mut dyn Write| -> io::Result<()> {
            loop {
                let n = match input.read(&mut self.buffer) {
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    r => r?,
                };
                if n == 0 {
                    break;
                }
                remaining = remaining
                    .checked_sub(n as u64)
                    .ok_or_else(|| invalid("ZIP input grew while copying"))?;
                hash.update(&self.buffer[..n]);
                dest.write_all(&self.buffer[..n])?;
            }
            if remaining != 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            Ok(())
        };
        if compress {
            let mut stream = DeflateEncoder::new(&mut self.sink, Compression::default());
            transfer(&mut stream)?;
            stream.finish()?;
        } else {
            transfer(&mut self.sink)?;
        }
        let crc = hash.finalize();
        let packed = u32::try_from(self.sink.offset - body)
            .map_err(|_| invalid("Compressed entry too large"))?;
        fields!(self.sink, 0x08074b50u32, crc, packed, size);

        let wide = start >= u64::from(u32::MAX);
        let extra = if wide { 12u16 } else { 0 };
        let version = if wide { 45u16 } else { 20 };
        let offset = u32::try_from(start).unwrap_or(u32::MAX);
        fields!(
            self.directory,
            0x02014b50u32,
            0x031eu16,
            version,
            flags,
            method,
            time,
            date,
            crc,
            packed,
            size,
            len,
            extra,
            0u16,
            0u16,
            0u16,
            0o100644u32 << 16,
            offset
        );
        self.directory.extend_from_slice(name.as_bytes());
        if wide {
            fields!(self.directory, 1u16, 8u16, start);
        }
        self.count += 1;
        Ok(())
    }

    pub fn finish(mut self) -> io::Result<()> {
        let start = self.sink.offset;
        let size = self.directory.len() as u64;
        self.sink.write_all(&self.directory)?;
        let count = u16::try_from(self.count).unwrap_or(u16::MAX);
        let length = u32::try_from(size).unwrap_or(u32::MAX);
        let offset = u32::try_from(start).unwrap_or(u32::MAX);
        if count == u16::MAX || length == u32::MAX || offset == u32::MAX {
            let pos = self.sink.offset;
            fields!(
                self.sink,
                0x06064b50u32,
                44u64,
                45u16,
                45u16,
                0u32,
                0u32,
                self.count,
                self.count,
                size,
                start
            );
            fields!(self.sink, 0x07064b50u32, 0u32, pos, 1u32);
        }
        fields!(
            self.sink,
            0x06054b50u32,
            0u16,
            0u16,
            count,
            count,
            length,
            offset,
            0u16
        );
        self.sink.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interrupted_entry_never_gets_a_directory() {
        struct Broken;
        impl Read for Broken {
            fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
                Err(io::Error::other("read failed"))
            }
        }
        let mut out = Vec::new();
        let mut zip = Zip::new(&mut out, "top/".into());
        zip.store("first", &b"ok"[..], 2).unwrap();
        let err = zip
            .store("second", (&b"part"[..]).chain(Broken), 8)
            .unwrap_err();
        assert_eq!(err.to_string(), "read failed");
        drop(zip);
        assert!(out.ends_with(b"part"));
        assert!(!out.windows(4).any(|s| s == b"PK\x05\x06"));
    }
    #[test]
    fn size_changes_abort_the_entry() {
        let mut zip = Zip::new(io::sink(), "top/".into());
        assert!(zip.store("a", &b"xx"[..], 1).is_err());
        assert!(zip.store("b", &b""[..], 1).is_err());
    }

    #[test]
    fn wide_offsets_use_zip64_directory_and_classic_descriptor() {
        // Skip the preceding 4 GiB without allocating it.
        let mut out = Vec::new();
        let mut zip = Zip::new(&mut out, "top/".into());
        let start = 1u64 << 32;
        zip.sink.offset = start;
        zip.store("test", &b"data"[..], 4).unwrap();
        zip.finish().unwrap();
        let central = out.windows(4).position(|s| s == b"PK\x01\x02").unwrap();
        assert_eq!(&out[central - 16..central - 12], b"PK\x07\x08");
        assert_eq!(&out[central + 42..central + 46], &u32::MAX.to_le_bytes());
        let record = out.len() - 22 - 20 - 56;
        assert_eq!(&out[record - 8..record], &start.to_le_bytes());
        assert_eq!(&out[record..record + 4], b"PK\x06\x06");
        assert_eq!(
            &out[record + 48..record + 56],
            &(start + central as u64).to_le_bytes()
        );
    }
    #[test]
    fn many_entries_split_the_directory_into_bounded_writes() {
        #[derive(Default)]
        struct Counter {
            largest: usize,
            wide: bool,
        }
        impl Write for Counter {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                self.largest = self.largest.max(bytes.len());
                self.wide |= bytes == b"PK\x06\x06";
                Ok(bytes.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let mut counter = Counter::default();
        let mut zip = Zip::new(&mut counter, "top/".into());
        for id in 0..=u16::MAX {
            zip.store(&id.to_string(), io::empty(), 0).unwrap();
        }
        zip.finish().unwrap();
        assert!(counter.wide);
        assert_eq!(counter.largest, CHUNK);
    }
}
