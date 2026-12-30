use std::env;
use std::fs;
use std::path::PathBuf;
use std::process::Command as StdCommand;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::process::Command as AsyncCommand;

/// Creates a unique temporary directory for each test so parallel runs never collide.
fn temp_test_dir(prefix: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = env::temp_dir().join(format!(
        "rget_test_{}_{}_{}",
        prefix,
        std::process::id(),
        nanos
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

/// Spawns a lightweight local HTTP/1.1 test server and returns its base URL.
async fn spawn_test_server<F, Fut>(handler: F) -> String
where
    F: Fn(String, usize) -> Fut + Send + Sync + 'static,
    Fut: std::future::Future<Output = Vec<u8>> + Send,
{
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handler = Arc::new(handler);
    let counter = Arc::new(AtomicUsize::new(0));

    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let handler = Arc::clone(&handler);
            let req_num = counter.fetch_add(1, Ordering::SeqCst);
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let n = socket.read(&mut buf).await.unwrap_or(0);
                if n == 0 {
                    return;
                }
                let request_text = String::from_utf8_lossy(&buf[..n]).to_string();
                let response_bytes = handler(request_text, req_num).await;
                let _ = socket.write_all(&response_bytes).await;
                let _ = socket.shutdown().await;
            });
        }
    });

    format!("http://{}", addr)
}

fn rget_bin() -> &'static str {
    env!("CARGO_BIN_EXE_rget")
}

#[test]
fn help_subcommand_prints_usage_without_retrying() {
    for flag in ["help", "HELP", "-h", "--help"] {
        let start = Instant::now();
        let output = StdCommand::new(rget_bin()).arg(flag).output().unwrap();
        let elapsed = start.elapsed();

        assert!(
            output.status.success(),
            "flag '{}' failed: {}",
            flag,
            String::from_utf8_lossy(&output.stderr)
        );
        // Should return instantaneously without entering the 2s+ retry backoff loop
        assert!(
            elapsed.as_secs() < 1,
            "flag '{}' took too long ({:?}), likely triggered retry",
            flag,
            elapsed
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("Usage:"),
            "expected usage output for '{}', got: {}",
            flag,
            stderr
        );
    }
}

#[test]
fn version_subcommand_prints_version() {
    for flag in ["version", "-V", "--version"] {
        let output = StdCommand::new(rget_bin()).arg(flag).output().unwrap();
        assert!(output.status.success());
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(stdout.contains("rget v"));
    }
}

#[test]
fn invalid_url_fails_fast_without_retrying() {
    for bad_input in ["not-a-url", "ftp://example.com/file.zip", "http://"] {
        let start = Instant::now();
        let output = StdCommand::new(rget_bin()).arg(bad_input).output().unwrap();
        let elapsed = start.elapsed();

        assert!(
            !output.status.success(),
            "expected failure for '{}'",
            bad_input
        );
        assert!(
            elapsed.as_secs() < 1,
            "invalid URL '{}' took too long ({:?}), likely triggered retry",
            bad_input,
            elapsed
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("invalid URL"),
            "expected invalid URL error for '{}', got: {}",
            bad_input,
            stderr
        );
    }
}

#[test]
fn invalid_header_fails_fast_without_retrying() {
    for bad_args in [
        vec!["-H", "MissingColonHeader", "http://127.0.0.1:9/file.txt"],
        vec!["--header", "Bad Name: value", "http://127.0.0.1:9/file.txt"],
        vec!["--header=NoColon", "http://127.0.0.1:9/file.txt"],
        vec!["http://127.0.0.1:9/file.txt", "-H"],
    ] {
        let start = Instant::now();
        let output = StdCommand::new(rget_bin())
            .args(&bad_args)
            .output()
            .unwrap();
        let elapsed = start.elapsed();

        assert!(
            !output.status.success(),
            "expected failure for '{:?}'",
            bad_args
        );
        assert!(
            elapsed.as_secs() < 1,
            "invalid header '{:?}' took too long ({:?}), likely triggered retry",
            bad_args,
            elapsed
        );
    }
}

#[tokio::test(flavor = "current_thread")]
async fn sends_custom_headers_across_initial_and_resumed_requests() {
    let full_payload = b"AUTHORIZED_STREAM_DATA";
    let base_url = spawn_test_server(move |req, req_num| async move {
        let lower = req.to_ascii_lowercase();
        assert!(
            lower.contains("authorization: bearer secret-token"),
            "missing Authorization header in req {}: {}",
            req_num,
            req
        );
        assert!(
            lower.contains("x-custom-flag: enabled"),
            "missing X-Custom-Flag header in req {}: {}",
            req_num,
            req
        );

        if req_num == 0 {
            format!(
                "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            )
            .into_bytes()
        } else {
            assert!(
                lower.contains("range: bytes=10-"),
                "missing Range header on resume: {}",
                req
            );
            let rest = &full_payload[10..];
            format!(
                "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes 10-21/{}\r\nConnection: close\r\n\r\n",
                rest.len(),
                full_payload.len()
            )
            .into_bytes()
            .into_iter()
            .chain(rest.iter().copied())
            .collect()
        }
    })
    .await;

    let dir = temp_test_dir("custom_headers");
    let out_file = dir.join("secret.bin");
    fs::write(&out_file, &full_payload[..10]).unwrap();

    let output = AsyncCommand::new(rget_bin())
        .arg("-H")
        .arg("Authorization: Bearer secret-token")
        .arg("--header=X-Custom-Flag: enabled")
        .arg(format!("{}/secret.bin", base_url))
        .arg(&out_file)
        .output()
        .await
        .unwrap();

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(fs::read(&out_file).unwrap(), full_payload);

    let _ = fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "current_thread")]
async fn downloads_file_to_explicit_path() {
    let payload = b"Hello, rget integration test!";
    let base_url = spawn_test_server(move |_req, _num| async move {
        format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            payload.len()
        )
        .into_bytes()
        .into_iter()
        .chain(payload.iter().copied())
        .collect()
    })
    .await;

    let dir = temp_test_dir("explicit");
    let out_file = dir.join("output.txt");

    let output = AsyncCommand::new(rget_bin())
        .arg(format!("{}/hello.txt", base_url))
        .arg(&out_file)
        .output()
        .await
        .unwrap();

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(fs::read(&out_file).unwrap(), payload);

    let _ = fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "current_thread")]
async fn downloads_file_into_directory_path() {
    let payload = b"Directory inference works!";
    let base_url = spawn_test_server(move |_req, _num| async move {
        format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            payload.len()
        )
        .into_bytes()
        .into_iter()
        .chain(payload.iter().copied())
        .collect()
    })
    .await;

    let dir = temp_test_dir("dir_target");

    let output = AsyncCommand::new(rget_bin())
        .arg(format!("{}/nested/inferred.bin?token=123", base_url))
        .arg(&dir)
        .output()
        .await
        .unwrap();

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let expected_file = dir.join("inferred.bin");
    assert_eq!(fs::read(&expected_file).unwrap(), payload);

    let _ = fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "current_thread")]
async fn resumes_partial_download_with_206() {
    let full_payload = b"0123456789ABCDEF";
    let base_url = spawn_test_server(move |req, _num| async move {
        let range_line = req
            .lines()
            .find(|l| l.to_ascii_lowercase().starts_with("range:"))
            .expect("Expected Range header");
        assert!(
            range_line.contains("bytes=6-"),
            "Unexpected Range header: {}",
            range_line
        );

        let rest = &full_payload[6..];
        format!(
            "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes 6-15/16\r\nConnection: close\r\n\r\n",
            rest.len()
        )
        .into_bytes()
        .into_iter()
        .chain(rest.iter().copied())
        .collect()
    })
    .await;

    let dir = temp_test_dir("resume_206");
    let out_file = dir.join("partial.dat");
    fs::write(&out_file, &full_payload[..6]).unwrap();

    let output = AsyncCommand::new(rget_bin())
        .arg(format!("{}/partial.dat", base_url))
        .arg(&out_file)
        .output()
        .await
        .unwrap();

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(fs::read(&out_file).unwrap(), full_payload);

    let _ = fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "current_thread")]
async fn restarts_when_416_content_range_size_mismatches() {
    let fresh_payload = b"FRESH_CONTENT";
    let base_url = spawn_test_server(move |req, req_num| async move {
        if req_num == 0 {
            assert!(req.to_ascii_lowercase().contains("range: bytes="));
            format!(
                "HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */{}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                fresh_payload.len()
            )
            .into_bytes()
        } else {
            format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                fresh_payload.len()
            )
            .into_bytes()
            .into_iter()
            .chain(fresh_payload.iter().copied())
            .collect()
        }
    })
    .await;

    let dir = temp_test_dir("mismatch_416");
    let out_file = dir.join("stale.txt");
    // Write a stale file that is larger than `fresh_payload`
    fs::write(&out_file, b"STALE_OVERSIZED_LOCAL_FILE_DATA").unwrap();

    let output = AsyncCommand::new(rget_bin())
        .arg(format!("{}/stale.txt", base_url))
        .arg(&out_file)
        .output()
        .await
        .unwrap();

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(fs::read(&out_file).unwrap(), fresh_payload);

    let _ = fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "current_thread")]
async fn exits_cleanly_when_416_confirms_already_complete() {
    let payload = b"ALREADY_DONE";
    let base_url = spawn_test_server(move |_req, _req_num| async move {
        format!(
            "HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */{}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            payload.len()
        )
        .into_bytes()
    })
    .await;

    let dir = temp_test_dir("complete_416");
    let out_file = dir.join("done.txt");
    fs::write(&out_file, payload).unwrap();

    let output = AsyncCommand::new(rget_bin())
        .arg(format!("{}/done.txt", base_url))
        .arg(&out_file)
        .output()
        .await
        .unwrap();

    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("already completely downloaded"));
    assert_eq!(fs::read(&out_file).unwrap(), payload);

    let _ = fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "current_thread")]
async fn exits_with_failure_on_404_not_found() {
    let base_url = spawn_test_server(move |_req, _req_num| async move {
        b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec()
    })
    .await;

    let dir = temp_test_dir("not_found");
    let out_file = dir.join("missing.txt");

    let output = AsyncCommand::new(rget_bin())
        .arg(format!("{}/missing.txt", base_url))
        .arg(&out_file)
        .output()
        .await
        .unwrap();

    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("404"),
        "expected HTTP 404 error, got: {}",
        stderr
    );
    assert!(!out_file.exists());

    let _ = fs::remove_dir_all(&dir);
}
