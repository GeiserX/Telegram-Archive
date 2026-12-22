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
    /// The state after the gap.
    pub pts: i64,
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

enum Part {
    Words(&'static str),
    Number,
    /// Skip to the end of these words.
    Until(&'static str),
}
use Part::{Number, Until, Words};

const ACCOUNT: &[Part] = &[
    Words("handling too-long difference (pts = "),
    Number,
    Words("); no longer getting diff"),
];
const CHANNEL: &[Part] = &[
    Words("applying channel difference channel_id="),
    Number,
    Words(" difference=TooLong("),
    // The state of the channel comes before its messages.
    Until(" pts: Some("),
    Number,
    Words(")"),
];

fn dropped(record: &Record<'_>) -> Option<Dropped> {
    let parts = match record.level() {
        Level::Debug => ACCOUNT,
        Level::Trace => CHANNEL,
        _ => return None,
    };
    let mut start = Start {
        parts,
        at: 0,
        numbers: vec![],
        other: false,
    };
    // It stops with an error, because it never reads a record to its end.
    let _ = write!(start, "{}", record.args());
    match start.numbers[..] {
        _ if start.other || !start.parts.is_empty() => None,
        [pts] => Some(Dropped { channel: None, pts }),
        [id, pts] => Some(Dropped {
            channel: Some(id),
            pts,
        }),
        _ => None,
    }
}

/// Reads the numbers at the start of a record. The rest of it holds messages
/// and names, so no other character is kept, and the first one after the last
/// part ends the read.
struct Start {
    parts: &'static [Part],
    /// How much of the present words has come.
    at: usize,
    numbers: Vec<i64>,
    /// The record has other words. A formatter can write on after an error.
    other: bool,
}

impl Write for Start {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        text.chars().try_for_each(|c| self.write_char(c))
    }

    fn write_char(&mut self, c: char) -> fmt::Result {
        if self.other {
            return Err(fmt::Error);
        }
        if let [Number, rest @ ..] = self.parts {
            if let Some(digit) = c.to_digit(10) {
                if self.at == 0 {
                    self.numbers.push(0);
                }
                self.at = 1;
                let number = self.numbers.last_mut().ok_or(fmt::Error)?;
                *number = number.saturating_mul(10).saturating_add(digit.into());
                return Ok(());
            }
            (self.parts, self.at) = (rest, 0);
        }
        let [Words(words) | Until(words), rest @ ..] = self.parts else {
            return Err(fmt::Error);
        };
        if words[self.at..].starts_with(c) {
            self.at += c.len_utf8();
        } else if matches!(self.parts[0], Until(_)) {
            self.at = usize::from(words.starts_with(c));
        } else {
            self.other = true;
            return Err(fmt::Error);
        }
        if self.at == words.len() {
            (self.parts, self.at) = (rest, 0);
        }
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
        let long = "TooLong(D { peer: 9, pts: 81, dialog: X { pts: Some(815), draft";
        let dropped = Dropped {
            channel: Some(7),
            pts: 815,
        };
        assert_eq!(
            read(Level::Trace, format_args!("{channel}{long}")),
            Some(dropped)
        );
        for text in [
            "Empty(",
            "Difference(\" difference=TooLong(\")",
            "TooLong",
            "TooLong(D { pts: Some(x)",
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
            let _ = write!(f, "TooLong(D {{ pts: Some(3), messages: {messages:?} }})");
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
        let mut start = Start {
            parts: &[Words("ab")],
            at: 0,
            numbers: vec![],
            other: false,
        };
        assert!(start.write_str("ax").is_err());
        assert!(start.write_str("b").is_err());
        assert!(start.other);
    }
}
