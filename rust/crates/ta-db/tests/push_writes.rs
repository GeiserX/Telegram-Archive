//! Only the code that owns push channels writes `push_subscriptions`.
//!
//! A channel records only its owner name, so a write anywhere else could hand
//! a channel to the wrong principal or leave one behind its owner. This test
//! reads every crate's source and fails on any other write.

use std::{
    fs,
    path::{Path, PathBuf},
};

/// (file under `crates/`, enclosing function, why it may write).
const WRITERS: &[(&str, &str, &str)] = &[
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
        "prune",
        "removes a dead endpoint, matching the whole row delivery chose through push_owner",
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

fn enclosing_fn(lines: &[&str], at: usize) -> String {
    for line in lines[..=at].iter().rev() {
        let words: Vec<&str> = line.split_whitespace().collect();
        if let Some(i) = words.iter().position(|w| *w == "fn")
            && words[..i]
                .iter()
                .all(|w| w.starts_with("pub") || matches!(*w, "async" | "const" | "unsafe"))
            && let Some(name) = words.get(i + 1)
        {
            return name
                .split(|c: char| !(c.is_alphanumeric() || c == '_'))
                .next()
                .unwrap()
                .to_owned();
        }
    }
    String::new()
}

/// A write as (file, enclosing function, line).
type Write = (String, String, usize);
/// A bare table name as (file, line).
type Named = (String, usize);

/// Every write to the table and every bare table-name literal.
fn scan(crates: &Path) -> (Vec<Write>, Vec<Named>) {
    let mut files = Vec::new();
    sources(crates, &mut files);
    let (mut writes, mut names) = (Vec::new(), Vec::new());
    for file in files {
        let text = fs::read_to_string(&file).unwrap();
        // An inline test module writes fixtures and closes the file. A
        // `#[cfg(test)] mod tests;` declaration does not end the scan.
        let all: Vec<&str> = text.lines().collect();
        let end = (0..all.len())
            .find(|&i| {
                all[i].trim() == "#[cfg(test)]"
                    && all.get(i + 1).is_some_and(|next| {
                        let next = next.trim();
                        next.starts_with("mod ") && next.ends_with('{')
                    })
            })
            .unwrap_or(all.len());
        let lines = &all[..end];
        let rel = file
            .strip_prefix(crates)
            .unwrap()
            .to_string_lossy()
            .replace('\\', "/");
        for (i, line) in lines.iter().enumerate() {
            let squeezed = line
                .to_lowercase()
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ");
            if ["insert into", "delete from", "update", "replace into"]
                .iter()
                .any(|verb| squeezed.contains(&format!("{verb} push_subscriptions")))
            {
                writes.push((rel.clone(), enclosing_fn(lines, i), i + 1));
            }
            if line.contains("\"push_subscriptions\"") {
                names.push((rel.clone(), i + 1));
            }
        }
    }
    (writes, names)
}

#[test]
fn only_the_push_owners_write_channels() {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let (writes, names) = scan(crates);
    let stray: Vec<_> = writes
        .iter()
        .filter(|(file, function, _)| !WRITERS.iter().any(|(f, n, _)| f == file && n == function))
        .collect();
    assert!(
        stray.is_empty(),
        "push_subscriptions written outside push_owner and purge_channels: {stray:?}"
    );
    let stray: Vec<_> = names
        .iter()
        .filter(|(file, _)| !TABLE_LISTS.iter().any(|(f, _)| f == file))
        .collect();
    assert!(
        stray.is_empty(),
        "push_subscriptions named outside the allowed table lists: {stray:?}"
    );
    // Each allowed writer that exists in this tree must still be found, so a
    // moved or renamed writer cannot leave the scan matching nothing.
    for (file, function, _) in WRITERS {
        if crates.join(file).exists() {
            assert!(
                writes.iter().any(|(f, n, _)| f == file && n == function),
                "{file} {function} no longer writes push_subscriptions; update the list"
            );
        }
    }
}
