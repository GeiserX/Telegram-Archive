// SPDX-License-Identifier: GPL-3.0-or-later
//! 9.x reads the retry settings once, so a bad one is one warning. The
//! settings belong to one process, so this file holds one test.
#[test]
fn a_blank_log_threshold_is_one_warning_for_all_clients() {
    const CHILD: &str = "TA_TEST_THRESHOLD_CHILD";
    if std::env::var_os(CHILD).is_some() {
        ta_say::log_archive("INFO");
        for id in 1..=3 {
            ta_telegram::Options::new(id);
        }
        return;
    }
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .arg("--nocapture")
        .env(CHILD, "1")
        .env("FLOOD_WAIT_LOG_THRESHOLD", "")
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let text = String::from_utf8(output.stderr).unwrap();
    let line = " - telegram_archive.telegram_backup - WARNING - Invalid FLOOD_WAIT_LOG_THRESHOLD, using default=10";
    let lines: Vec<_> = text.lines().collect();
    assert!(lines.len() == 1 && lines[0].ends_with(line), "{text}");
}
