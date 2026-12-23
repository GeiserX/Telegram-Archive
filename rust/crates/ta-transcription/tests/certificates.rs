// SPDX-License-Identifier: GPL-3.0-or-later
//! SSL_CERT_FILE belongs to one process, so the test runs itself again as a child.
use std::{path::Path, process::Command};
use ta_transcription::{ConfigError, TranscriptionClient};

#[test]
fn ssl_cert_file_must_hold_certificates_and_empty_means_not_set() {
    const EXPECTED: &str = "TA_TEST_CERTIFICATES";
    if let Ok(expected) = std::env::var(EXPECTED) {
        // 9.x reads the file for a plain http server too.
        for url in ["https://server.invalid", "http://server.invalid"] {
            let client = TranscriptionClient::new(url, "", Default::default());
            let error = client.err();
            assert_eq!(error.is_some(), expected == "refused", "{error:?}");
            assert!(matches!(error, None | Some(ConfigError::Certificates)));
        }
        return;
    }
    let folder = tempfile::tempdir().unwrap();
    let text = folder.path().join("text");
    std::fs::write(&text, "no certificate").unwrap();
    for (file, expected) in [
        (folder.path().join("missing").as_path(), "refused"),
        (&text, "refused"),
        (Path::new(""), "accepted"),
    ] {
        let name = "ssl_cert_file_must_hold_certificates_and_empty_means_not_set";
        let output = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", name])
            .env("SSL_CERT_FILE", file)
            .env(EXPECTED, expected)
            .output()
            .unwrap();
        assert!(output.status.success(), "{file:?}: {output:?}");
    }
}
