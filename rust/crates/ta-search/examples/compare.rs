//! Line protocol for the offline differential test. Each input is a sequence
//! of hexadecimal Unicode scalars so controls and line breaks survive intact.

use std::io::{self, BufRead, Write};
use ta_search::{PG_TSQUERY_FROM_SEARCH, fts_match_query, search_has_words};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut output = io::BufWriter::new(io::stdout().lock());
    writeln!(output, "{PG_TSQUERY_FROM_SEARCH}")?;
    for line in io::stdin().lock().lines() {
        let mut search = String::new();
        for value in line?.split_ascii_whitespace() {
            search.push(char::try_from(u32::from_str_radix(value, 16)?)?);
        }
        let words = search_has_words(&search);
        match fts_match_query(&search) {
            Some(query) => writeln!(output, "{words}\tsome\t{query}")?,
            None => writeln!(output, "{words}\tnone")?,
        }
    }
    output.flush()?;
    Ok(())
}
