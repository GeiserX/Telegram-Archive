// SPDX-License-Identifier: GPL-3.0-or-later
//! A log line of the running program goes through `ta_say::say!`,
//! `ta_say::say_to!` or `ta_db::viewer_log`, which give it the time, the name
//! and the level. Only command output, usage errors and the lines of the
//! configuration loader go to stderr directly. `direct_stderr.txt` lists them.
use std::{collections::BTreeMap, fs, path::Path};

/// Calls that write a line, and whether the first argument is the writer.
const CALLS: [(&str, bool); 9] = [
    ("eprintln!(", false),
    ("eprint!(", false),
    ("dbg!(", false),
    ("err!(", false),
    ("err_line(", false),
    ("write!(", true),
    ("writeln!(", true),
    (".write_all(", false),
    (".write_fmt(", false),
];

fn in_name(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// Whether this expression is a command's `err` writer or stderr itself.
fn is_stderr(expression: &str) -> bool {
    expression.contains("stderr") || expression.rsplit(|c| !in_name(c)).next() == Some("err")
}

/// The code without comments, and without test modules.
fn code(source: &str) -> String {
    let mut code = String::new();
    let mut lines = source.lines().peekable();
    while let Some(line) = lines.next() {
        let module = |next: &&str| next.starts_with("mod ") && next.ends_with('{');
        if line == "#[cfg(test)]" && lines.peek().is_some_and(module) {
            // rustfmt puts the end of a top-level module in the first column.
            lines.by_ref().find(|line| *line == "}");
        } else if !line.trim_start().starts_with("//") {
            code.push_str(line);
            code.push('\n');
        }
    }
    code
}

/// The text up to the parenthesis that closes the call.
fn arguments(rest: &str) -> &str {
    let (mut depth, mut quoted, mut escaped) = (1, false, false);
    for (at, c) in rest.char_indices() {
        match c {
            _ if escaped => escaped = false,
            '\\' if quoted => escaped = true,
            '"' => quoted = !quoted,
            '(' if !quoted => depth += 1,
            ')' if !quoted => depth -= 1,
            _ => {}
        }
        if depth == 0 {
            return &rest[..at];
        }
    }
    rest
}

/// The arguments of every direct write to stderr, each on one line.
fn direct(source: &str) -> Vec<String> {
    let code = code(source);
    let mut found = Vec::new();
    for (call, has_writer) in CALLS {
        for (at, _) in code.match_indices(call) {
            let before = &code[..at];
            // `write!(` is not the end of another macro's name.
            if !call.starts_with('.') && before.ends_with(in_name) {
                continue;
            }
            let text = arguments(&code[at + call.len()..]);
            let writes = if has_writer {
                is_stderr(text.split(',').next().unwrap_or_default().trim())
            } else if call.starts_with('.') {
                let start = before.rfind([';', '{', '}', '=']).map_or(0, |i| i + 1);
                is_stderr(before[start..].trim_end())
            } else {
                true
            };
            if writes {
                let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
                found.push(format!("{call}{})", text.trim_end_matches(',')));
            }
        }
    }
    found
}

fn scan(folder: &Path, name: &str, found: &mut BTreeMap<String, usize>) {
    for entry in fs::read_dir(folder).unwrap() {
        let entry = entry.unwrap();
        let file = entry.file_name().into_string().unwrap();
        // The separator is always `/`, on Windows too.
        let name = format!("{name}/{file}");
        if entry.file_type().unwrap().is_dir() {
            if file != "tests" {
                scan(&entry.path(), &name, found);
            }
        } else if file.ends_with(".rs") && !file.ends_with("tests.rs") {
            for text in direct(&fs::read_to_string(entry.path()).unwrap()) {
                *found.entry(format!("{name} {text}")).or_default() += 1;
            }
        }
    }
}

#[test]
fn only_the_listed_places_write_to_stderr_without_a_logger() {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let mut found = BTreeMap::new();
    for entry in fs::read_dir(crates).unwrap() {
        let entry = entry.unwrap();
        let source = entry.path().join("src");
        if source.is_dir() {
            let name = entry.file_name().into_string().unwrap();
            scan(&source, &format!("{name}/src"), &mut found);
        }
    }
    let mut listed = BTreeMap::new();
    for line in include_str!("direct_stderr.txt").lines() {
        if !line.is_empty() && !line.starts_with('#') {
            *listed.entry(line.to_owned()).or_default() += 1;
        }
    }
    let missing = |from: &BTreeMap<String, usize>, other: &BTreeMap<String, usize>| {
        from.iter()
            .filter(|(place, count)| other.get(*place) != Some(*count))
            .map(|(place, count)| format!("\n  {count} x {place}"))
            .collect::<String>()
    };
    assert!(
        found == listed,
        "A log line needs ta_say::say! or ta_say::say_to!.\nIn the code, not in the list:{}\nIn the list, not in the code:{}",
        missing(&found, &listed),
        missing(&listed, &found),
    );
}

#[test]
fn every_form_of_a_direct_write_is_found() {
    let found = [
        "fn a() { eprintln!(\"a\") }",
        "fn a() { eprint!(\"a\") }",
        "fn a() { ta_say::err!(\n    \"a (b\",\n) }",
        "fn a() { writeln!(err, \"a\")?; }",
        "fn a() {\r\n    writeln!(\r\n        ctx.err,\r\n        \"a\"\r\n    )?;\r\n}",
        "fn a() { write!(stderr, \"a\")?; }",
        "fn a() { let _ = writeln!(std::io::stderr().lock(), \"a\"); }",
        "fn a() { ctx.err.write_all(&bytes)?; }",
        "fn a() { io::stderr().write_all(&bytes)?; }",
        "#[cfg(test)]\nmod tests {\n    fn a() { eprintln!(\"a\") }\n}\nfn b() { eprintln!(\"b\") }",
        "#[cfg(test)]\nmod tests;\nfn b() { eprintln!(\"b\") }",
    ];
    for source in found {
        assert_eq!(direct(source).len(), 1, "{source}");
    }
    let ignored = [
        "fn a() { writeln!(out, \"a\")?; out.write_all(b)?; }",
        "fn a() { ta_say::say_to!(err, Warn, \"config\", \"a\")?; }",
        "// eprintln!(\"a\")",
    ];
    for source in ignored {
        assert_eq!(direct(source), Vec::<String>::new(), "{source}");
    }
}
