use std::process::Command;

const VIEWER: &str = env!("CARGO_BIN_EXE_telegram-archive-viewer");

#[test]
fn command_overrides_fail_before_configuration_without_echoing_values() {
    let result = Command::new(VIEWER)
        .env_clear()
        .env("PYTHON_DOTENV_DISABLED", "1")
        .env("VIEWER_PORT", "invalid")
        .args(["uvicorn", "synthetic:app", "--port", "1234"])
        .output()
        .unwrap();
    assert_eq!(result.status.code(), Some(2));
    assert!(result.stdout.is_empty());
    let message = String::from_utf8(result.stderr).unwrap();
    assert!(message.contains("accepts no arguments"));
    assert!(message.contains("VIEWER_HOST") && message.contains("VIEWER_PORT"));
    assert!(!message.contains("synthetic"));
}

#[cfg(unix)]
mod unix {
    use super::{Command, VIEWER};
    use std::{fs, net::SocketAddr, process::Stdio, time::Duration};
    use tokio::{
        io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
        net::TcpStream,
        time::{sleep, timeout},
    };

    fn fixture() -> tempfile::TempDir {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path();
        // Keep module-relative dotenv discovery inside the synthetic fixture.
        let viewer = dir.join("viewer");
        if fs::hard_link(VIEWER, &viewer).is_err() {
            fs::copy(VIEWER, &viewer).unwrap();
        }

        root
    }

    #[test]
    fn invalid_indexed_dotenv_settings_still_fail_before_database_access() {
        let root = fixture();
        let dir = root.path();
        let module = dir.join("telegram_archive");
        fs::create_dir(&module).unwrap();
        fs::write(module.join("config.py"), "").unwrap();
        fs::write(
            module.join(".env"),
            "export 'TG_ACCOUNT_2_LABEL'=synthetic\n",
        )
        .unwrap();
        let result = Command::new(dir.join("viewer"))
            .current_dir(dir)
            .env_clear()
            .env("BACKUP_PATH", "capture")
            .env("SESSION_DIR", "sessions")
            .env("DATABASE_URL", "sqlite:///missing.db?mode=ro")
            .output()
            .unwrap();
        assert!(!result.status.success());
        assert_eq!(result.stderr, b"Invalid archive settings\n");
        assert!(!dir.join("capture").exists());
        assert!(!dir.join("sessions").exists());
    }

    #[tokio::test]
    async fn viewer_bootstraps_then_reopens_without_capture_directories() {
        let root = fixture();
        let dir = root.path();
        let viewer = dir.join("viewer");
        fs::write(dir.join("blocked"), "not a directory").unwrap();
        fs::write(
            dir.join(".env"),
            "export DATABASE_DIR='${ROOT}/store'\nDB_PATH=unused/archive.db\nVIEWER_PORT=invalid\n",
        )
        .unwrap();
        for signal in ["-TERM", "-INT"] {
            let mut cmd = tokio::process::Command::new(&viewer);
            cmd.current_dir(dir)
                .env_clear()
                .env("ROOT", "selected")
                .env("BACKUP_PATH", "capture")
                .env("SESSION_DIR", "blocked/sessions")
                .env("VIEWER_HOST", "127.0.0.1")
                .env("VIEWER_PORT", "0")
                .env("PUSH_NOTIFICATIONS", "off")
                .env("INTERNAL_PUSH_SECRET", "synthetic")
                .stderr(Stdio::piped())
                .kill_on_drop(true);
            if signal == "-INT" {
                fs::create_dir(dir.join("capture")).unwrap();
                cmd.env("DATABASE_PATH", "unused/other.db")
                    .env(
                        "DATABASE_URL",
                        "sqlite:///selected/store/telegram_backup.db?mode=ro",
                    )
                    .env("PYTHON_DOTENV_DISABLED", "1");
            }
            let mut child = cmd.spawn().unwrap();
            let mut log = BufReader::new(child.stderr.take().unwrap()).lines();
            let address: SocketAddr = timeout(Duration::from_secs(30), async {
                while let Some(line) = log.next_line().await.unwrap() {
                    if let Some(addr) = line.strip_prefix("Viewer listening on ") {
                        return addr.parse().unwrap();
                    }
                }
                panic!("Viewer exited before binding");
            })
            .await
            .unwrap();
            assert!(address.ip().is_loopback() && address.port() != 0);
            assert!(dir.join("selected/store/telegram_backup.db").is_file());
            if signal == "-TERM" {
                assert!(!dir.join("capture").exists());
            }
            for path in ["capture/media", "blocked/sessions", "unused"] {
                assert!(!dir.join(path).exists());
            }

            // Withhold the body until the server has started handling the request.
            let mut client = timeout(Duration::from_secs(5), async {
                let mut health = TcpStream::connect(address).await.unwrap();
                health
                    .write_all(
                        b"GET /api/health HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
                    )
                    .await
                    .unwrap();
                let mut result = String::new();
                health.read_to_string(&mut result).await.unwrap();
                assert!(result.starts_with("HTTP/1.1 200"));
                assert!(result.contains("\"database\":\"connected\""));
                let mut client = TcpStream::connect(address).await.unwrap();
                let request = b"POST /internal/push HTTP/1.1\r\nHost: localhost\r\n\
                            Content-Length: 2\r\nExpect: 100-continue\r\nConnection: close\r\n\r\n";
                client.write_all(request).await.unwrap();
                const EXPECTED: &[u8] = b"HTTP/1.1 100 Continue\r\n\r\n";
                let mut response = [0; EXPECTED.len()];
                client.read_exact(&mut response).await.unwrap();
                assert_eq!(&response, EXPECTED);
                client
            })
            .await
            .unwrap();
            timeout(Duration::from_secs(5), async {
                assert!(
                    Command::new("kill")
                        .arg(signal)
                        .arg(child.id().unwrap().to_string())
                        .status()
                        .unwrap()
                        .success()
                );
                if signal == "-TERM" {
                    while TcpStream::connect(address).await.is_ok() {
                        sleep(Duration::from_millis(10)).await;
                    }
                    client.write_all(b"{}").await.unwrap();
                    let mut response = String::new();
                    client.read_to_string(&mut response).await.unwrap();
                    assert!(response.starts_with("HTTP/1.1 403"));
                }
                // SIGINT leaves the same request stalled through the drain deadline.
                assert!(child.wait().await.unwrap().success());
            })
            .await
            .expect("Viewer exceeded the parity driver's shutdown budget");
            if signal == "-INT" {
                assert!(
                    log.next_line()
                        .await
                        .unwrap()
                        .unwrap()
                        .contains("timed out")
                );
            }
        }
    }
}
