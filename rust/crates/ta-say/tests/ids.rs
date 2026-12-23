// SPDX-License-Identifier: GPL-3.0-or-later
//! As in 9.x (tests/test_no_account_pii_in_logs.py), no log line names a chat,
//! a topic or an account. The ID of a private chat is a person.
use std::path::Path;

const NAMES: [&str; 11] = [
    "chat", "chat_id", "chats", "peer", "peer_id", "dialog", "user", "user_id", "target", "topic",
    "topic_id",
];

/// The arguments of a macro call, up to its closing parenthesis. Inside a
/// string only the names in braces count.
fn names(call: &str) -> Vec<&str> {
    let (mut depth, mut quoted, mut found) = (1, false, Vec::new());
    let word = |c: char| c.is_alphanumeric() || c == '_';
    let mut chars = call.char_indices().peekable();
    let mut before = ' ';
    while let Some((i, c)) = chars.next() {
        match c {
            '\\' if quoted => {
                chars.next();
            }
            '"' => quoted = !quoted,
            '(' if !quoted => depth += 1,
            ')' if !quoted => depth -= 1,
            _ if word(c) && !word(before) && (!quoted || before == '{') => {
                found.push(call[i..].split(|c| !word(c)).next().unwrap());
            }
            _ => {}
        }
        if depth == 0 {
            break;
        }
        before = c;
    }
    found
}

fn named(source: &str) -> Vec<&str> {
    let calls = source.split("ta_say::").skip(1);
    calls
        .filter_map(|rest| rest.split_once("!(").filter(|(name, _)| name.len() < 8))
        .filter(|(_, call)| names(call).iter().any(|n| NAMES.contains(n)))
        .map(|(_, call)| call.split(';').next().unwrap())
        .collect()
}

fn scan(dir: &Path, lines: &mut usize, bad: &mut Vec<String>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            scan(&path, lines, bad);
        } else if path.extension().is_some_and(|e| e == "rs") {
            let text = std::fs::read_to_string(&path).unwrap();
            *lines += text.matches("ta_say::").count();
            let found = named(&text).into_iter();
            bad.extend(found.map(|call| format!("{}: {call}", path.display())));
        }
    }
}

#[test]
fn no_log_line_names_a_chat() {
    let leak = r#"ta_say::say!(Error, "x", "chat (it) {chat}: {e}")"#;
    assert_eq!(named(leak).len(), 1);
    assert_eq!(named(r#"ta_say::err!("failed: {}", peer.id)"#).len(), 1);
    assert_eq!(
        named(r#"ta_say::err!("a chat failed: {e}"); chat"#).len(),
        0
    );
    let (mut lines, mut bad) = (0, Vec::new());
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    for entry in std::fs::read_dir(crates).unwrap() {
        let source = entry.unwrap().path().join("src");
        if source.is_dir() {
            scan(&source, &mut lines, &mut bad);
        }
    }
    assert!(lines > 100, "only {lines} log lines found");
    assert!(bad.is_empty(), "{bad:#?}");
}
