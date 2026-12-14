//! A lint for open-command templates that hand the file name to code.
//!
//! The shell never parses a file name: it reaches the command only as a
//! TA_OPEN_* variable, and that is the guarantee. A program the template
//! starts can still read its arguments as code (`sh -c`, `osascript -e`,
//! `eval`, a pipe into a shell). The template is the operator's own code, so
//! this check only refuses the common shapes of that mistake. It does not
//! catch every template that runs a file name.
//!
//! Each word is read with its shell quoting removed and its line
//! continuations joined, so `'-c'`, `\-c` and `ev\<newline>al` count as
//! `-c` and `eval`.
//!
//! 1. The word that holds a placeholder has only path characters and quotes
//!    around the placeholders.
//! 2. A template with a placeholder has no pipe, and no redirection reads or
//!    writes a placeholder word.
//! 3. A placeholder word is not the program to run, not the value of an
//!    option that takes code (`-c %FILENAME%` or `-c%FILENAME%`), not any
//!    later word after PowerShell `-Command`/`-c` (stopping the option scan
//!    at `-File`/`-f`, whose own script operand still cannot hold a
//!    placeholder) or cmd `/c`, `/k`, `/r`, not an argument of a shell
//!    builtin that evaluates its arguments, and not on a cmd `call` line.
//! 4. A Windows template has no `!`: cmd /v:on reads it as expansion
//!    syntax next to the references.
use super::{Shell, VARS};
use std::ops::Range;

/// Each known placeholder in `template`, found exactly as the substitution
/// finds it: an unknown `%NAME%` gives back its first `%` only.
pub(super) fn placeholders(template: &str) -> Vec<Range<usize>> {
    let mut found = Vec::new();
    let mut at = 0;
    while let Some(i) = template[at..].find('%') {
        let open = at + i;
        if let Some(j) = template[open + 1..].find('%') {
            let close = open + 1 + j;
            let name = &template[open + 1..close];
            if VARS.iter().any(|(n, _)| n.eq_ignore_ascii_case(name)) {
                found.push(open..close + 1);
                at = close + 1;
                continue;
            }
        }
        at = open + 1;
    }
    found
}

#[derive(Debug)]
enum Token {
    Word(Range<usize>),
    // An operator: ; & && || | |& ( ) newline, or a redirection.
    Op(String),
}

fn redirection(op: &str) -> bool {
    op.starts_with(['<', '>'])
}

// Words and operators, by the quoting rules of `shell`.
fn tokens(shell: Shell, template: &str) -> Vec<Token> {
    let mut out = Vec::new();
    let mut start: Option<usize> = None;
    let mut quote: Option<char> = None;
    let mut escaped = false;
    let mut chars = template.char_indices().peekable();
    let escape = if shell == Shell::Posix { '\\' } else { '^' };
    while let Some((i, c)) = chars.next() {
        if escaped {
            escaped = false;
            continue;
        }
        // A line continuation joins the words around it.
        if quote.is_none()
            && shell == Shell::Posix
            && c == '\\'
            && template[i..].starts_with("\\\n")
        {
            chars.next();
            continue;
        }
        if let Some(q) = quote {
            if shell == Shell::Posix && q == '"' && c == '\\' {
                escaped = true;
            } else if c == q {
                quote = None;
            }
            continue;
        }
        let end = |start: &mut Option<usize>, out: &mut Vec<Token>| {
            if let Some(s) = start.take() {
                out.push(Token::Word(s..i));
            }
        };
        if c == escape {
            start.get_or_insert(i);
            escaped = true;
        } else if c == '"' || (shell == Shell::Posix && c == '\'') {
            start.get_or_insert(i);
            quote = Some(c);
        } else if c == ' ' || c == '\t' {
            end(&mut start, &mut out);
        } else if "\n;&|()<>".contains(c) {
            end(&mut start, &mut out);
            let mut op = c.to_string();
            while let Some(&(_, next)) = chars.peek() {
                let pair = format!("{op}{next}");
                if matches!(
                    pair.as_str(),
                    "&&" | "||" | ";;" | "|&" | ">>" | "<<" | ">&" | "<&" | ">|" | "<>" | "<<<"
                ) {
                    op = pair;
                    chars.next();
                } else {
                    break;
                }
            }
            // A file descriptor number such as the 2 in 2>/dev/null.
            if redirection(&op)
                && let Some(Token::Word(w)) = out.last()
                && w.end == i
                && unquote(shell, &template[w.clone()])
                    .bytes()
                    .all(|b| b.is_ascii_digit())
            {
                out.pop();
            }
            out.push(Token::Op(op));
        } else {
            start.get_or_insert(i);
        }
    }
    if let Some(s) = start {
        out.push(Token::Word(s..template.len()));
    }
    out
}

// A word as the program receives it: quotes and escapes removed, line
// continuations joined. A quote left open runs to the end of the word.
fn unquote(shell: Shell, word: &str) -> String {
    let mut out = String::new();
    let mut quote = None;
    let mut chars = word.chars();
    while let Some(c) = chars.next() {
        match (shell, quote, c) {
            (Shell::Posix, Some('\''), '\'') | (_, Some('"'), '"') => quote = None,
            (Shell::Posix, Some('"'), '\\') => match chars.next() {
                Some('\n') | None => {}
                Some(next) if "$`\"\\".contains(next) => out.push(next),
                Some(next) => {
                    out.push('\\');
                    out.push(next);
                }
            },
            (_, Some(_), _) => out.push(c),
            (Shell::Posix, None, '\\') | (Shell::Cmd, None, '^') => match chars.next() {
                Some('\n') | None => {}
                Some(next) => out.push(next),
            },
            (Shell::Posix, None, '\'' | '"') | (Shell::Cmd, None, '"') => quote = Some(c),
            _ => out.push(c),
        }
    }
    out
}

// The program name a word stands for: unquoted, folders dropped, lower case,
// no .exe.
fn program(shell: Shell, word: &str) -> String {
    let word = unquote(shell, word).to_lowercase();
    let base = word.rsplit(['/', '\\']).next().unwrap_or_default();
    let base = base.strip_suffix(".exe").unwrap_or(base);
    if base == "%comspec%" {
        "cmd".into()
    } else {
        base.into()
    }
}

// Rule 1: path characters and closed quotes only.
fn plain(shell: Shell, template: &str, word: &Range<usize>, marks: &[Range<usize>]) -> bool {
    let quotes = if shell == Shell::Posix { "'\"" } else { "\"" };
    let mut open = None;
    let mut i = word.start;
    while i < word.end {
        if let Some(mark) = marks.iter().find(|m| m.start == i) {
            i = mark.end;
            continue;
        }
        let rest = &template[i..word.end];
        if shell == Shell::Posix && rest.starts_with("\\\n") {
            i += 2;
            continue;
        }
        let c = rest.chars().next().unwrap_or_default();
        // No character here means anything to sh or cmd in a word.
        if quotes.contains(c) {
            if open == Some(c) {
                open = None;
            } else if open.is_none() {
                open = Some(c);
            }
        } else if !(c.is_alphanumeric() || "._-/:\\+,@".contains(c)) {
            return false;
        }
        i += c.len_utf8();
    }
    i == word.end && open.is_none()
}

// Words before the program name that leave the program to the next word.
const PREFIXES: &[&str] = &[
    "exec", "command", "builtin", "env", "nohup", "time", "nice", "sudo", "xargs", "if", "then",
    "else", "elif", "do", "while", "until", "!", "{",
];
// Builtins that read an argument as a name, arithmetic or code.
const EVALUATING: &[&str] = &[
    "eval", "trap", "alias", "source", ".", "let", "declare", "typeset", "local", "readonly",
    "read", "unset", "export", "[[",
    // ssh joins its arguments into a command for the remote shell.
    "ssh",
];

// An option whose value is code: -c, -e, -E, a cluster such as bash's -lc,
// PowerShell's -Command and -EncodedCommand, cmd's /c, /k and /r.
// Single-letter options keep their case (open -R only reveals a file), and
// -r stays allowed for code -r.
fn code_option(word: &str) -> bool {
    let lower = word.to_lowercase();
    matches!(word, "-c" | "-e" | "-E")
        || matches!(
            lower.as_str(),
            "--command" | "--eval" | "/c" | "/k" | "/r" | "-ec"
        )
        || lower.starts_with("-com")
        || lower.starts_with("-enc")
        || (word.len() > 2
            && !word.starts_with("--")
            && word.starts_with('-')
            && word[1..].chars().all(|c| c.is_ascii_lowercase())
            && word.ends_with('c'))
}

fn joins_rest(program: &str, option: &str) -> bool {
    let lower = option.to_lowercase();
    match program {
        "pwsh" | "powershell" => lower.len() >= 2 && "-command".starts_with(&lower),
        "cmd" => matches!(lower.as_str(), "/c" | "/k" | "/r"),
        _ => false,
    }
}

fn pwsh_file_option(option: &str) -> bool {
    let lower = option.to_lowercase();
    lower.len() >= 2 && "-file".starts_with(&lower)
}

// NAME=value before the program.
fn assignment(word: &str) -> bool {
    word.split_once('=').is_some_and(|(name, _)| {
        name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
            && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    })
}

/// Why the lint refuses `template`, or None when it finds no common way to
/// run a file name. None is not a guarantee.
pub(super) fn refusal(shell: Shell, template: &str) -> Option<&'static str> {
    let marks = placeholders(template);
    if marks.is_empty() {
        return None;
    }
    let held = |w: &Range<usize>| marks.iter().any(|m| m.start >= w.start && m.end <= w.end);
    // cmd /v:on pairs any ! with the ones around a reference.
    if shell == Shell::Cmd && template.contains('!') {
        return Some("a ! in a Windows command");
    }
    // Simple commands: words between separators, without redirections.
    let mut commands: Vec<Vec<Range<usize>>> = vec![Vec::new()];
    let mut target = false;
    for token in tokens(shell, template) {
        match token {
            Token::Op(op) if op == "|" || op == "|&" => return Some("a pipe"),
            Token::Op(op) if redirection(&op) => target = true,
            Token::Op(_) => {
                target = false;
                commands.push(Vec::new());
            }
            Token::Word(w) => {
                if std::mem::take(&mut target) {
                    if held(&w) {
                        return Some("a redirection to or from a file name");
                    }
                } else if let Some(command) = commands.last_mut() {
                    command.push(w);
                }
            }
        }
    }
    for words in commands {
        if !words.iter().any(&held) {
            continue;
        }
        for w in words.iter().filter(|w| held(w)) {
            if !plain(shell, template, w, &marks) {
                return Some("a placeholder that is not a plain file argument");
            }
            // An option written against the placeholder: -c%FILENAME%.
            if let Some(mark) = marks.iter().find(|m| m.start >= w.start && m.end <= w.end)
                && code_option(unquote(shell, &template[w.start..mark.start]).trim_end_matches('='))
            {
                return Some("a placeholder as the value of an option that takes code");
            }
        }
        let unquoted: Vec<String> = words
            .iter()
            .map(|w| unquote(shell, &template[w.clone()]))
            .collect();
        let names: Vec<String> = words
            .iter()
            .map(|w| program(shell, &template[w.clone()]))
            .collect();
        if names.iter().any(|n| n == "call") {
            return Some("a cmd call line");
        }
        // The program: past assignments, prefixes and the options and
        // numbers that follow a prefix (nice -n 10, env -i).
        let mut at = 0;
        let mut prefixed = false;
        while at < words.len() {
            let word = &unquoted[at];
            if assignment(&template[words[at].clone()]) || PREFIXES.contains(&names[at].as_str()) {
                prefixed |= PREFIXES.contains(&names[at].as_str());
            } else if !(prefixed
                && (word.starts_with('-') || word.bytes().all(|b| b.is_ascii_digit())))
            {
                break;
            }
            at += 1;
        }
        if words.get(at).is_some_and(&held) {
            return Some("a placeholder as the program to run");
        }
        let name = names.get(at).map(String::as_str).unwrap_or_default();
        if EVALUATING.contains(&name)
            || (matches!(name, "printf" | "test" | "[") && names.iter().any(|n| n == "-v"))
        {
            return Some("a placeholder in a builtin that evaluates its arguments");
        }
        let mut option_limit = words.len();
        if matches!(name, "pwsh" | "powershell") {
            for (offset, option) in unquoted.iter().skip(at + 1).enumerate() {
                let idx = at + 1 + offset;
                if pwsh_file_option(option) {
                    if words.get(idx + 1).is_some_and(&held) {
                        return Some("a placeholder as the value of an option that takes code");
                    }
                    option_limit = idx;
                    break;
                }
                if joins_rest(name, option) {
                    if words[idx + 1..].iter().any(&held) {
                        return Some("a placeholder as the value of an option that takes code");
                    }
                    break;
                }
            }
        } else if name == "cmd"
            && let Some(i) = unquoted
                .iter()
                .skip(at + 1)
                .position(|option| joins_rest(name, option))
            && words[at + 1 + i + 1..].iter().any(&held)
        {
            return Some("a placeholder as the value of an option that takes code");
        }
        for (pair, option) in words[..option_limit].windows(2).zip(&unquoted) {
            if held(&pair[1]) && code_option(option) {
                return Some("a placeholder as the value of an option that takes code");
            }
        }
    }
    None
}
