// SPDX-License-Identifier: GPL-3.0-or-later
//! The library drops an update replay that Telegram calls too long and tells
//! only its own log. Two of its records tell us about it here.
use log::{Level, Record};
use std::{
    cell::Cell,
    fmt::{self, Write},
};

pub(crate) const LIBRARY: &str = "grammers_session::message_box";

/// A replay that the library dropped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Dropped {
    /// The bare ID of the channel, or `None` for the account.
    pub channel: Option<i64>,
    /// The state after the gap, or `None` if the record does not tell it.
    pub pts: Option<i64>,
}

thread_local! {
    static LAST: Cell<Option<Dropped>> = const { Cell::new(None) };
}

/// Take the replay that the library dropped on this thread since the last
/// call. Call it right after the poll that returned the batch of that replay.
pub fn dropped_replay() -> Option<Dropped> {
    LAST.take()
}

/// Keep what a record says about a dropped replay, if it reports one.
pub(crate) fn watch(record: &Record<'_>) {
    if let Some(dropped) = dropped(record) {
        LAST.set(Some(dropped));
    }
}

// `#` is a number, and `*` skips to the first copy of the words up to `?`. The
// state of a channel comes before its messages.
const ACCOUNT: &str = "handling too-long difference (pts = #); no longer getting diff";
const CHANNEL: &str =
    "applying channel difference channel_id=# difference=TooLong(* dialog: ?Dialog(* pts: ?Some(#)";
const CHANNEL_PTS: &str = "Some(#)";

fn dropped(record: &Record<'_>) -> Option<Dropped> {
    let mut start = match record.level() {
        Level::Debug => Start::new(ACCOUNT),
        Level::Trace => Start::new(CHANNEL),
        _ => return None,
    };
    // It stops with an error, because it never reads a record to its end.
    let _ = write!(start, "{}", record.args());
    let whole = start.rest.is_empty() && !start.other;
    let (channel, pts) = match (record.level(), &start.numbers[..]) {
        (Level::Debug, &[pts]) if whole => (None, Some(pts)),
        (Level::Trace, &[id, ref pts @ ..]) if start.rest.len() <= CHANNEL_PTS.len() => {
            (Some(id), pts.first().copied().filter(|_| whole))
        }
        _ => return None,
    };
    Some(Dropped { channel, pts })
}

/// Reads the numbers at the start of a record. The rest of it holds messages
/// and names, so no other character is kept, and the first one after the
/// known words ends the read.
#[derive(Default)]
struct Start {
    rest: &'static str,
    /// What is left of the words that `*` looks for.
    seek: &'static str,
    number: i64,
    numbers: Vec<i64>,
    /// The record has other words. A formatter can write on after an error.
    other: bool,
}

impl Start {
    fn new(rest: &'static str) -> Self {
        Self {
            rest,
            ..Self::default()
        }
    }
}

impl Write for Start {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        text.chars().try_for_each(|c| self.write_char(c))
    }

    fn write_char(&mut self, c: char) -> fmt::Result {
        if self.other {
            return Err(fmt::Error);
        }
        if let Some(rest) = self.rest.strip_prefix('#') {
            if let Some(digit) = c.to_digit(10) {
                self.number = self.number.saturating_mul(10).saturating_add(digit.into());
                return Ok(());
            }
            self.rest = rest;
            self.numbers.push(std::mem::take(&mut self.number));
        }
        if let Some(words) = self.rest.strip_prefix('*') {
            let next = self.seek.strip_prefix(c).or(words.strip_prefix(c));
            self.seek = next.unwrap_or(words);
            if let Some(rest) = self.seek.strip_prefix('?') {
                self.rest = rest;
                self.seek = "";
            }
            return Ok(());
        }
        let rest = self.rest.strip_prefix(c);
        self.other = rest.is_none() && !self.rest.is_empty();
        self.rest = rest.ok_or(fmt::Error)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    fn read(level: Level, text: fmt::Arguments<'_>) -> Option<Dropped> {
        dropped(&Record::builder().level(level).args(text).build())
    }

    #[test]
    fn only_the_start_of_a_record_counts() {
        let channel = "applying channel difference channel_id=7 difference=";
        let long =
            "TooLong(D { timeout: Some(3), dialog: Dialog(D { peer: 9, pts: Some(815), draft";
        let dropped = |pts| {
            let channel = Some(7);
            Some(Dropped { channel, pts })
        };
        assert_eq!(
            read(Level::Trace, format_args!("{channel}{long}")),
            dropped(Some(815))
        );
        // Without a number, nothing after the first `pts` counts.
        for pts in ["None", "Some(x)", "Some(8x)", "Some(8"] {
            let text = format!(
                "TooLong(D {{ dialog: Dialog(D {{ pts: {pts}, a: \" dialog: Dialog( pts: Some(314159)"
            );
            assert_eq!(
                read(Level::Trace, format_args!("{channel}{text}")),
                dropped(None),
                "{pts}"
            );
        }
        for text in [
            "Empty(",
            "Difference(\" difference=TooLong(\")",
            "TooLong",
            "TooLong(D { pts: Some(3)",
            "TooLong(D { dialog: Folder(D { a: \" dialog: Dialog( pts: Some(314159)",
            "",
        ] {
            assert_eq!(read(Level::Trace, format_args!("{channel}{text}")), None);
        }
        assert_eq!(read(Level::Debug, format_args!("{channel}{long}")), None);
        assert_eq!(read(Level::Trace, format_args!("a {channel}{long}")), None);
    }

    /// A field that writes on after an error, as `tracing` does, and counts
    /// the messages whose text is built.
    struct Fields<'a>(&'a str, &'a Cell<u32>);

    impl fmt::Display for Fields<'_> {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            let _ = f.write_str(self.0);
            let messages = [(); 100].map(|()| Message(self.1));
            let _ = write!(
                f,
                "TooLong(D {{ dialog: Dialog(D {{ pts: Some(3), messages: {messages:?} }}) }})"
            );
            write!(f, " more={messages:?}")
        }
    }

    struct Message<'a>(&'a Cell<u32>);

    impl fmt::Debug for Message<'_> {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            self.0.set(self.0.get() + 1);
            f.write_str("MARKER")
        }
    }

    #[test]
    fn no_message_of_a_record_is_ever_formatted() {
        let built = Cell::new(0);
        let read = |level, start| read(level, format_args!("{}", Fields(start, &built)));
        let start = "applying channel difference channel_id=7 difference=";
        assert!(read(Level::Trace, start).is_some());
        // A break in the words, then the rest of them in a later field.
        assert!(
            read(
                Level::Trace,
                "applying channel difference channel_id=7 other="
            )
            .is_none()
        );
        for other in [
            "processing updates updates=",
            "applying account difference ",
        ] {
            assert!(read(Level::Trace, other).is_none());
            assert!(read(Level::Debug, other).is_none());
        }
        assert_eq!(built.get(), 0);
        // The count works: a plain reader builds them all.
        let _ = Fields(start, &built).to_string();
        assert_eq!(built.get(), 200);
    }

    #[test]
    fn a_later_field_never_completes_the_words() {
        let mut start = Start::new("ab");
        assert!(start.write_str("ax").is_err());
        assert!(start.write_str("b").is_err());
        assert!(start.other);
    }
}
