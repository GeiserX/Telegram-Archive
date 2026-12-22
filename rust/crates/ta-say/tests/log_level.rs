// SPDX-License-Identifier: GPL-3.0-or-later
//! A logger belongs to one process, so the test runs itself again as a child.
use std::process::Command;

#[test]
fn a_line_has_the_form_of_9x_obeys_the_level_and_comes_once() {
    const LEVEL: &str = "TA_TEST_LOG_LEVEL";
    if let Ok(level) = std::env::var(LEVEL) {
        if level != "no logger" {
            ta_say::log_archive(&level);
        }
        let err = &mut std::io::stderr();
        ta_say::say!(Debug, "telegram_backup", "one");
        ta_say::say!(Info, "db.base", "two {}", 2);
        ta_say::say_to!(err, Warn, "config", "WARNING: three").unwrap();
        ta_say::say_to!(err, Error, "scheduler", "four {level}").unwrap();
        return;
    }
    let run = |level: &str| {
        let name = "a_line_has_the_form_of_9x_obeys_the_level_and_comes_once";
        let output = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", name, "--nocapture"])
            .env(LEVEL, level)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        String::from_utf8(output.stderr).unwrap()
    };
    let all = [
        "telegram_archive.telegram_backup - DEBUG - one",
        "telegram_archive.db.base - INFO - two 2",
        "telegram_archive.config - WARNING - WARNING: three",
        "telegram_archive.scheduler - ERROR - four ",
    ];
    for (level, hidden) in [
        ("DEBUG", 0),
        ("", 1),
        ("warn", 2),
        ("ERROR", 3),
        ("CRITICAL", 4),
    ] {
        let text = run(level);
        let lines: Vec<_> = text.lines().collect();
        let expected = &all[hidden..];
        assert_eq!(lines.len(), expected.len(), "{level}: {text}");
        for (line, expected) in lines.iter().zip(expected) {
            let (time, line) = line.split_at("2026-01-01 00:00:00".len());
            assert!(
                time.as_bytes()[10] == b' ' && time.as_bytes()[16] == b':',
                "{text}"
            );
            let line = line.strip_prefix(" - ").unwrap();
            let end = if line.contains("four") { level } else { "" };
            assert_eq!(line, format!("{expected}{end}"));
        }
    }
    let text = run("no logger");
    let lines: Vec<_> = text.lines().collect();
    assert_eq!(lines, ["one", "two 2", "WARNING: three", "four no logger"]);
}
