// SPDX-License-Identifier: GPL-3.0-or-later
//! The library drops an update replay that Telegram calls too long and tells
//! only its own log. Two of its records become a warning of 9.x here.
use log::{Level, Record};
use std::fmt::{self, Write};

pub(crate) const LIBRARY: &str = "grammers_session::message_box";
/// The logger of these warnings in 9.x.
pub(crate) const NAME: &str = "telegram_archive.update_state";

const TAIL: &str = "new messages arrive with the next backup; edits and deletions in the gap only with \
     SYNC_DELETIONS_EDITS=true within SYNC_DELETIONS_EDITS_DAYS; a message posted and deleted \
     in the gap is lost";

const ACCOUNT: [&str; 2] = [
    "handling too-long difference (pts = ",
    "); no longer getting diff",
];
const CHANNEL: [&str; 2] = [
    "applying channel difference channel_id=",
    " difference=TooLong(",
];

/// The warning for a record of the library, if it reports a dropped replay.
pub(crate) fn dropped(record: &Record<'_>) -> Option<String> {
    let (known, whose) = match record.level() {
        Level::Debug => (ACCOUNT, "the account"),
        Level::Trace => (CHANNEL, "a channel's"),
        _ => return None,
    };
    let mut start = Start {
        rest: known[0],
        end: Some(known[1]),
        other: false,
    };
    // It stops with an error, because it never reads a record to its end.
    let _ = write!(start, "{}", record.args());
    (start.rest.is_empty() && start.end.is_none() && !start.other)
        .then(|| format!("Telegram dropped {whose} replay as too long; {TAIL}"))
}

/// Compares the start of a record: known words, a number, known words. The
/// rest of it holds messages and names, so no character is kept, and the
/// first one after the known words ends the read.
struct Start {
    rest: &'static str,
    end: Option<&'static str>,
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
        if self.rest.is_empty() {
            match self.end {
                Some(_) if c.is_ascii_digit() || c == '-' => return Ok(()),
                Some(end) => (self.rest, self.end) = (end, None),
                None => return Err(fmt::Error),
            }
        }
        let rest = self.rest.strip_prefix(c);
        self.other = rest.is_none();
        self.rest = rest.ok_or(fmt::Error)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    fn read(level: Level, text: fmt::Arguments<'_>) -> Option<String> {
        dropped(&Record::builder().level(level).args(text).build())
    }

    #[test]
    fn only_the_start_of_a_record_counts() {
        let channel = "applying channel difference channel_id=7 difference=";
        assert!(read(Level::Trace, format_args!("{channel}TooLong(X")).is_some());
        for text in [
            "Empty(",
            "Difference(\" difference=TooLong(\")",
            "TooLong",
            "",
        ] {
            assert_eq!(read(Level::Trace, format_args!("{channel}{text}")), None);
        }
        assert_eq!(read(Level::Debug, format_args!("{channel}TooLong(X")), None);
        assert_eq!(
            read(Level::Trace, format_args!("a {channel}TooLong(X")),
            None
        );
    }

    /// A field that writes on after an error, as `tracing` does, and counts
    /// the messages whose text is built.
    struct Fields<'a>(&'a str, &'a Cell<u32>);

    impl fmt::Display for Fields<'_> {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            let _ = f.write_str(self.0);
            let messages = [(); 100].map(|()| Message(self.1));
            let _ = write!(f, "TooLong(Dropped {{ messages: {messages:?} }})");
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
            rest: "ab",
            end: None,
            other: false,
        };
        assert!(start.write_str("ax").is_err());
        assert!(start.write_str("b").is_err());
        assert!(start.other);
    }
}
