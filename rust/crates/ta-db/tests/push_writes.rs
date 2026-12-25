//! Only the code that owns push channels names `push_subscriptions`.
//!
//! A channel records only its owner name, so a write anywhere else could hand
//! a channel to the wrong principal or leave one behind its owner. This test
//! reads every crate's source, drops comments and inline test modules, and
//! fails on any mention of the table outside the listed functions and files.
//! It matches the name with whitespace, quotes, commas, `#`, `+` and string
//! breaks removed, so SQL split over lines, a schema prefix and a name built
//! with `concat!` are all found. A name assembled at run time from parts
//! (`format!`, `to_owned() +`) is not; review catches that.

use std::{
    fs,
    ops::Range,
    path::{Path, PathBuf},
};

/// (file under `crates/`, function, why it may name the table).
const OWNERS: &[(&str, &str, &str)] = &[
    (
        "ta-capture/src/exclusions.rs",
        "delete_rows",
        "a chat purge removes the chat's channels once no account still has the chat, as 9.x delete_chat_and_related_data does",
    ),
    (
        "ta-db/src/share.rs",
        "purge_channels",
        "the one purge; callers run it inside their own transaction",
    ),
    (
        "ta-viewer-events/src/push.rs",
        "subscribe",
        "the subscribe upsert, after push_owner names the session as the owner",
    ),
    (
        "ta-viewer-events/src/push.rs",
        "unsubscribe",
        "removes only the caller's own endpoint under the caller's own name",
    ),
    (
        "ta-viewer-events/src/push.rs",
        "recipients",
        "reads the channels a message may go to; delivery asks push_owner",
    ),
    (
        "ta-viewer-events/src/push.rs",
        "current",
        "reads one channel again before sending to it",
    ),
    (
        "ta-viewer-events/src/push.rs",
        "prune",
        "removes a dead endpoint, matching the whole row delivery chose through push_owner",
    ),
    (
        "ta-viewer-events/src/clean_stop.rs",
        "tables",
        "reads every row into the digest a clean stop stores",
    ),
    (
        "ta-viewer-events/src/clean_stop.rs",
        "lock",
        "keeps other writers out while the digest is read or compared",
    ),
    (
        "ta-viewer-events/src/clean_stop.rs",
        "settle",
        "clears every channel at a start unless the digest from a clean stop still matches",
    ),
];

/// Files that name the table for generic row or schema work, never an
/// ownership change.
const TABLE_LISTS: &[(&str, &str)] = &[
    (
        "ta-db/src/legacy.rs",
        "migrations rebuild and widen the 9.x table",
    ),
    ("ta-db/src/schema.rs", "revision detection reads the schema"),
    (
        "ta-merge/src/rows.rs",
        "an archive merge copies every table row for row",
    ),
];

const TABLE: &str = "push_subscriptions";

fn sources(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        if path.is_dir() {
            if name != "tests" && name != "target" {
                sources(&path, out);
            }
        } else if name.ends_with(".rs") && name != "tests.rs" {
            out.push(path);
        }
    }
}

/// What each byte of a source file is.
#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Code,
    Text,
    Delimiter,
    Comment,
}

/// Whether the byte before `i` is not an identifier character.
fn prefix_start(src: &[u8], i: usize) -> bool {
    i.checked_sub(1)
        .and_then(|j| src.get(j))
        .is_none_or(|b| !(b.is_ascii_alphanumeric() || *b == b'_'))
}

/// Classify every byte as code, string or character literal text, literal
/// delimiter/prefix (`"`, `#`, `r`, `b`, `c`, `br`, `cr`), or comment.
/// Lifetimes stay code.
fn lex(src: &[u8]) -> Vec<Kind> {
    let mut kinds = vec![Kind::Code; src.len()];
    let mut i = 0;
    let at = |i: usize| src.get(i).copied().unwrap_or(0);
    while i < src.len() {
        let start = i;
        let kind = match (at(i), at(i + 1)) {
            (b'/', b'/') => {
                while i < src.len() && src[i] != b'\n' {
                    i += 1;
                }
                Kind::Comment
            }
            (b'/', b'*') => {
                let mut depth = 0;
                loop {
                    match (at(i), at(i + 1)) {
                        (0, _) => break,
                        (b'/', b'*') => (depth, i) = (depth + 1, i + 2),
                        (b'*', b'/') => {
                            (depth, i) = (depth - 1, i + 2);
                            if depth == 0 {
                                break;
                            }
                        }
                        _ => i += 1,
                    }
                }
                Kind::Comment
            }
            (b'b' | b'c', b'r') if prefix_start(src, i) && matches!(at(i + 2), b'"' | b'#') => {
                let mut j = i + 2;
                while at(j) == b'#' {
                    j += 1;
                }
                if at(j) != b'"' {
                    i += 1;
                    continue;
                }
                let hashes = j - (i + 2);
                let open_end = (j + 1).min(src.len());
                kinds[start..open_end].fill(Kind::Delimiter);
                i = open_end;
                let text_start = i;
                while i < src.len() && !(src[i] == b'"' && (1..=hashes).all(|k| at(i + k) == b'#'))
                {
                    i += 1;
                }
                kinds[text_start..i.min(src.len())].fill(Kind::Text);
                let close_end = (i + 1 + hashes).min(src.len());
                kinds[i.min(src.len())..close_end].fill(Kind::Delimiter);
                i = close_end;
                continue;
            }
            (b'r', b'"' | b'#') if prefix_start(src, i) => {
                let mut j = i + 1;
                while at(j) == b'#' {
                    j += 1;
                }
                if at(j) != b'"' {
                    i += 1;
                    continue;
                }
                let hashes = j - i - 1;
                let open_end = (j + 1).min(src.len());
                kinds[start..open_end].fill(Kind::Delimiter);
                i = open_end;
                let text_start = i;
                while i < src.len() && !(src[i] == b'"' && (1..=hashes).all(|k| at(i + k) == b'#'))
                {
                    i += 1;
                }
                kinds[text_start..i.min(src.len())].fill(Kind::Text);
                let close_end = (i + 1 + hashes).min(src.len());
                kinds[i.min(src.len())..close_end].fill(Kind::Delimiter);
                i = close_end;
                continue;
            }
            (b'b' | b'c', b'"') if prefix_start(src, i) => {
                let open_end = (i + 2).min(src.len());
                kinds[start..open_end].fill(Kind::Delimiter);
                i = open_end;
                let text_start = i;
                while i < src.len() && src[i] != b'"' {
                    i += if src[i] == b'\\' { 2 } else { 1 };
                }
                kinds[text_start..i.min(src.len())].fill(Kind::Text);
                let close_end = (i + 1).min(src.len());
                kinds[i.min(src.len())..close_end].fill(Kind::Delimiter);
                i = close_end;
                continue;
            }
            (b'"', _) => {
                kinds[start] = Kind::Delimiter;
                i += 1;
                let text_start = i;
                while i < src.len() && src[i] != b'"' {
                    i += if src[i] == b'\\' { 2 } else { 1 };
                }
                kinds[text_start..i.min(src.len())].fill(Kind::Text);
                let close_end = (i + 1).min(src.len());
                kinds[i.min(src.len())..close_end].fill(Kind::Delimiter);
                i = close_end;
                continue;
            }
            (b'\'', b'\\') => {
                i += 3;
                while i < src.len() && src[i] != b'\'' {
                    i += 1;
                }
                i += 1;
                Kind::Text
            }
            (b'\'', _) if at(i + 2) == b'\'' => {
                i += 3;
                Kind::Text
            }
            _ => {
                i += 1;
                continue;
            }
        };
        let end = i.min(src.len());
        kinds[start..end].fill(kind);
    }
    kinds
}

/// The byte just after the `}` that closes the `{` at `open`, counting only
/// code braces.
fn close(src: &[u8], kinds: &[Kind], open: usize) -> usize {
    let mut depth = 0;
    for i in open..src.len() {
        if kinds[i] != Kind::Code {
            continue;
        }
        match src[i] {
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    return i + 1;
                }
            }
            _ => {}
        }
    }
    src.len()
}

/// The next code token after `from`: its start and the token.
fn token(src: &[u8], kinds: &[Kind], mut from: usize) -> Option<(usize, String)> {
    while from < src.len() && (kinds[from] != Kind::Code || src[from].is_ascii_whitespace()) {
        from += 1;
    }
    let word = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    let mut end = from;
    while end < src.len() && kinds[end] == Kind::Code && word(src[end]) {
        end += 1;
    }
    if end == from {
        end = (from + 1).min(src.len());
    }
    (from < src.len()).then(|| (from, String::from_utf8_lossy(&src[from..end]).into_owned()))
}

/// Inline test modules: `#[cfg(test)]` then `mod name {`, as spans.
fn test_modules(src: &[u8], kinds: &[Kind]) -> Vec<Range<usize>> {
    let text = String::from_utf8_lossy(src);
    let mut spans = Vec::new();
    for (at, _) in text.match_indices("#[cfg(test)]") {
        if kinds[at] != Kind::Code {
            continue;
        }
        let mut next = at + "#[cfg(test)]".len();
        let Some((_, word)) = token(src, kinds, next) else {
            continue;
        };
        if word != "mod" {
            continue;
        }
        next = token(src, kinds, next).unwrap().0 + 3;
        let Some((name_at, _)) = token(src, kinds, next) else {
            continue;
        };
        let after = token(src, kinds, name_at)
            .map(|(i, w)| i + w.len())
            .unwrap_or(src.len());
        if let Some((brace, b)) = token(src, kinds, after)
            && b == "{"
        {
            spans.push(at..close(src, kinds, brace));
        }
    }
    spans
}

/// Every function with a body, as (name, span).
fn functions(src: &[u8], kinds: &[Kind]) -> Vec<(String, Range<usize>)> {
    let mut out = Vec::new();
    let mut i = 0;
    while let Some((at, word)) = token(src, kinds, i) {
        i = at + word.len();
        if word != "fn" {
            continue;
        }
        let Some((name_at, name)) = token(src, kinds, i) else {
            break;
        };
        // `fn(u8)` is a pointer type, not a function.
        if !name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_') {
            continue;
        }
        // The body starts at the first code `{` before any `;`.
        let body = (name_at..src.len())
            .filter(|&j| kinds[j] == Kind::Code)
            .find(|&j| matches!(src[j], b'{' | b';'));
        if let Some(open) = body.filter(|&j| src[j] == b'{') {
            out.push((name, at..close(src, kinds, open)));
        }
    }
    out
}

/// Byte offsets where the table name starts, with comments, literal
/// delimiters/prefixes, whitespace, commas, `+` and backslash line breaks
/// ignored.
fn mentions(src: &[u8], kinds: &[Kind], skip: &[Range<usize>]) -> Vec<usize> {
    let kept: Vec<(u8, usize)> = (0..src.len())
        .filter(|&i| {
            !matches!(kinds[i], Kind::Comment | Kind::Delimiter)
                && !skip.iter().any(|s| s.contains(&i))
        })
        .filter(|&i| !src[i].is_ascii_whitespace() && !b"\",#+\\".contains(&src[i]))
        .map(|i| (src[i].to_ascii_lowercase(), i))
        .collect();
    let squeezed: Vec<u8> = kept.iter().map(|(b, _)| *b).collect();
    squeezed
        .windows(TABLE.len())
        .enumerate()
        .filter(|(_, w)| *w == TABLE.as_bytes())
        .map(|(k, _)| kept[k].1)
        .collect()
}

/// Every mention of the table as (file, enclosing function or "", line).
fn scan(crates: &Path) -> Vec<(String, String, usize)> {
    let mut files = Vec::new();
    sources(crates, &mut files);
    let mut found = Vec::new();
    for file in files {
        let src = fs::read(&file).unwrap();
        let kinds = lex(&src);
        let tests = test_modules(&src, &kinds);
        let functions = functions(&src, &kinds);
        let rel = file
            .strip_prefix(crates)
            .unwrap()
            .to_string_lossy()
            .replace('\\', "/");
        for at in mentions(&src, &kinds, &tests) {
            // The innermost function around the mention, so a constant at
            // module level after a function is never counted as inside it.
            let function = functions
                .iter()
                .filter(|(_, span)| span.contains(&at))
                .min_by_key(|(_, span)| span.len())
                .map(|(name, _)| name.clone())
                .unwrap_or_default();
            let line = src[..at].iter().filter(|&&b| b == b'\n').count() + 1;
            found.push((rel.clone(), function, line));
        }
    }
    found
}

#[test]
fn only_the_push_owners_name_the_channel_table() {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let found = scan(crates);
    let stray: Vec<_> = found
        .iter()
        .filter(|(file, function, _)| {
            !TABLE_LISTS.iter().any(|(f, _)| f == file)
                && !OWNERS.iter().any(|(f, n, _)| f == file && n == function)
        })
        .collect();
    assert!(
        stray.is_empty(),
        "push_subscriptions named outside push_owner's callers and purge_channels: {stray:?}"
    );
    // Each listed owner that exists in this tree must still be found, so a
    // moved or renamed owner cannot leave the scan matching nothing.
    for (file, function, _) in OWNERS {
        if crates.join(file).exists() {
            assert!(
                found.iter().any(|(f, n, _)| f == file && n == function),
                "{file} {function} no longer names push_subscriptions; update the list"
            );
        }
    }
}

/// The scanner itself: each way to spell the name is found, in the right
/// function, and comments and test modules are not.
#[test]
fn the_scan_finds_every_spelling() {
    let src = br##"
// push_subscriptions in a comment
/* and push_subscriptions in a block */
fn writer() {
    let a = "DELETE FROM
        push_subscriptions WHERE x = 1";
}
const AFTER: &str = "DELETE FROM public.push_subscriptions";
fn other<'a>(x: &'a str) -> char {
    let b = concat!("DELETE FROM push_", "subscriptions");
    let c = r#"UPDATE Push_Subscriptions SET x = 1"#;
    let d = concat!(r"push_", r"subscriptions");
    let e = concat!(r#"push_"#, br"subscriptions");
    '{'
}
fn declared();
#[cfg(test)]
mod tests {
    fn fixture() { let _ = "push_subscriptions"; }
}
fn later() { let _ = "push_subscriptions"; }
"##;
    let kinds = lex(src);
    let tests = test_modules(src, &kinds);
    let functions = functions(src, &kinds);
    let names: Vec<String> = mentions(src, &kinds, &tests)
        .into_iter()
        .map(|at| {
            functions
                .iter()
                .filter(|(_, span)| span.contains(&at))
                .min_by_key(|(_, span)| span.len())
                .map_or_else(String::new, |(name, _)| name.clone())
        })
        .collect();
    assert_eq!(
        names,
        ["writer", "", "other", "other", "other", "other", "later"]
    );
}
