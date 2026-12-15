// SPDX-License-Identifier: GPL-3.0-or-later
//! The transcription client uses the deployment's certificate settings.
use std::process::Command;
use ta_transcription::{ConfigError, TranscriptionClient};

const NAME: &str = "ssl_cert_file_is_checked_for_https_servers";

#[test]
fn ssl_cert_file_is_checked_for_https_servers() {
    // A child process, so SSL_CERT_FILE is set for it alone.
    if std::env::var_os("TA_TRANSCRIPTION_CA_CHILD").is_some() {
        let https = TranscriptionClient::new("https://asr.example.invalid", "", Default::default());
        assert!(matches!(https, Err(ConfigError::Client)));
        // Control: a plain HTTP server needs no certificates.
        assert!(
            TranscriptionClient::new("http://asr.example.invalid", "", Default::default()).is_ok()
        );
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("ca.pem");
    std::fs::write(&file, "not a certificate\n").unwrap();
    let status = Command::new(std::env::current_exe().unwrap())
        .env("TA_TRANSCRIPTION_CA_CHILD", "1")
        .env("SSL_CERT_FILE", &file)
        .args(["--exact", NAME])
        .status()
        .unwrap();
    assert!(status.success());
}
