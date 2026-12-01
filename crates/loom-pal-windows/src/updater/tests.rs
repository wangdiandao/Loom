//! End-to-end loopback HTTP integration tests for the Windows WinHTTP updater backend.

use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::thread;
use std::time::Duration;

use loom_pal_api::PalError;
use loom_types::{UpdateArtifact, UpdateDownloadProgress};

use super::sha256::CngSha256;
use super::winhttp::{
    download_and_verify, fetch_manifest, parse_and_validate_url_with_policy, validate_safe_filename,
};

fn unique_test_dir(label: &str) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "loom-updater-e2e-{label}-{}-{n}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create test temp dir");
    dir
}

fn sha256_bytes(data: &[u8]) -> String {
    let mut hasher = CngSha256::new().expect("create CNG sha256");
    hasher.update(data).expect("update sha256");
    hasher.finish_hex().expect("finish sha256")
}

/// Spawns a single-shot or multi-request local HTTP test server on `127.0.0.1:0`.
fn spawn_http_server<F>(max_requests: usize, handler: F) -> (String, thread::JoinHandle<()>)
where
    F: Fn(&str, &mut std::net::TcpStream) + Send + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback TcpListener");
    let addr = listener.local_addr().expect("local_addr");
    let base_url = format!("http://127.0.0.1:{}", addr.port());

    let handle = thread::spawn(move || {
        for _ in 0..max_requests {
            let Ok((mut stream, _)) = listener.accept() else {
                break;
            };
            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
            let mut req_buf = [0u8; 4096];
            let n = stream.read(&mut req_buf).unwrap_or(0);
            let req_text = String::from_utf8_lossy(&req_buf[..n]);
            let request_target = req_text
                .lines()
                .next()
                .and_then(|line| line.split_whitespace().nth(1))
                .unwrap_or("/");
            handler(request_target, &mut stream);
            let _ = stream.flush();
        }
    });

    (base_url, handle)
}

#[test]
fn url_policy_enforces_production_https_allowlist_and_filename_safety() {
    // Production policy (allow_dev_loopback = false)
    for ok_url in [
        "https://github.com/wangdiandao/Loom/releases/latest/download/update-manifest.json",
        "https://objects.githubusercontent.com/github-production-release-asset/12345",
        "https://release-assets.githubusercontent.com/asset.zip",
        "https://github-releases.githubusercontent.com/asset.exe",
    ] {
        assert!(
            parse_and_validate_url_with_policy(ok_url, false).is_ok(),
            "expected allowlisted URL to pass: {ok_url}"
        );
    }

    for bad_url in [
        "http://github.com/wangdiandao/Loom/releases/latest/download/update-manifest.json",
        "http://127.0.0.1:8080/update-manifest.json",
        "http://localhost:8080/update-manifest.json",
        "https://evil.example.com/update-manifest.json",
        "https://github.com.evil.com/update-manifest.json",
        "https://user:pass@github.com/update-manifest.json",
        "ftp://github.com/update-manifest.json",
        "https://github.com/bad path",
    ] {
        assert!(
            parse_and_validate_url_with_policy(bad_url, false).is_err(),
            "expected disallowed URL to fail production policy: {bad_url}"
        );
    }

    // Dev/test loopback policy (allow_dev_loopback = true)
    assert!(
        parse_and_validate_url_with_policy("http://127.0.0.1:18080/manifest.json", true).is_ok()
    );
    assert!(
        parse_and_validate_url_with_policy("http://localhost:18080/manifest.json", true).is_ok()
    );
    assert!(
        parse_and_validate_url_with_policy("http://evil.example.com/manifest.json", true).is_err()
    );

    // Safe artifact filename checks
    assert!(validate_safe_filename("loom-0.2.0-windows-x64-setup.exe").is_ok());
    for bad_name in [
        "",
        ".",
        "..",
        "../evil.exe",
        r"sub\evil.exe",
        "sub/evil.exe",
        "C:evil.exe",
        "bad\0name.exe",
    ] {
        assert!(
            validate_safe_filename(bad_name).is_err(),
            "expected unsafe filename '{bad_name}' to be rejected"
        );
    }
}

#[test]
fn fetch_manifest_follows_valid_redirect_and_rejects_disallowed_redirect_host() {
    let manifest_json = br#"{"schema_version":1,"version":"0.2.0","artifacts":{}}"#;
    let payload = manifest_json.to_vec();

    // 1. Valid redirect within loopback host succeeds.
    let (base_url, server) = spawn_http_server(2, move |target, stream| match target {
        "/latest/update-manifest.json" => {
            let resp = "HTTP/1.1 302 Found\r\nLocation: /v0.2.0/update-manifest.json\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
            let _ = stream.write_all(resp.as_bytes());
        }
        "/v0.2.0/update-manifest.json" => {
            let header = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                payload.len()
            );
            let _ = stream.write_all(header.as_bytes());
            let _ = stream.write_all(&payload);
        }
        _ => {
            let _ = stream.write_all(
                b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            );
        }
    });

    let bytes = fetch_manifest(&format!("{base_url}/latest/update-manifest.json"))
        .expect("fetch_manifest across valid redirect");
    assert_eq!(bytes, manifest_json);
    server.join().expect("join redirect server");

    // 2. Redirect to a non-allowlisted host MUST be rejected.
    let (evil_base, evil_server) = spawn_http_server(1, |_target, stream| {
        let resp = "HTTP/1.1 302 Found\r\nLocation: https://evil.example.com/malicious.json\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
        let _ = stream.write_all(resp.as_bytes());
    });

    let err = fetch_manifest(&format!("{evil_base}/redirect-evil"))
        .expect_err("redirect to disallowed host must fail");
    assert!(matches!(err, PalError::InvalidArgument(_)));
    evil_server.join().expect("join evil redirect server");
}

#[test]
fn download_and_verify_streams_progress_verifies_sha256_and_handles_mismatch_and_cancel() {
    let dir = unique_test_dir("download-flow");

    // 1. Successful multi-chunk download with redirect + progress callback + SHA-256 verification.
    let payload: Vec<u8> = (0..196_608u32)
        .map(|i| ((i * 13 + 7) & 0xFF) as u8)
        .collect();
    let expected_sha256 = sha256_bytes(&payload);
    let server_payload = payload.clone();

    let (base_url, server) = spawn_http_server(2, move |target, stream| match target {
        "/releases/download/v0.2.0/loom.zip" => {
            let resp = "HTTP/1.1 302 Found\r\nLocation: /cdn/loom.zip\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
            let _ = stream.write_all(resp.as_bytes());
        }
        "/cdn/loom.zip" => {
            let header = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                server_payload.len()
            );
            let _ = stream.write_all(header.as_bytes());
            for chunk in server_payload.chunks(32_768) {
                let _ = stream.write_all(chunk);
                let _ = stream.flush();
                thread::sleep(Duration::from_millis(25));
            }
        }
        _ => {
            let _ = stream.write_all(
                b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            );
        }
    });

    let artifact = UpdateArtifact {
        filename: "loom-0.2.0-windows-x64-portable.zip".into(),
        url: format!("{base_url}/releases/download/v0.2.0/loom.zip"),
        sha256: expected_sha256.to_uppercase(), // also verify case-insensitive hex comparison
        size: payload.len() as u64,
    };
    let cancel = AtomicBool::new(false);
    let mut progress_events: Vec<UpdateDownloadProgress> = Vec::new();

    let final_path = download_and_verify(&artifact, &dir, &cancel, |p| {
        progress_events.push(p);
    })
    .expect("download_and_verify must succeed");

    server.join().expect("join download server");
    assert_eq!(final_path, dir.join(&artifact.filename));
    assert_eq!(fs::read(&final_path).expect("read final"), payload);
    assert!(
        !dir.join(format!("{}.part", artifact.filename)).exists(),
        ".part file must be moved away on completion"
    );
    assert!(
        !progress_events.is_empty(),
        "progress callback must be invoked"
    );
    let last = progress_events.last().expect("final progress event");
    assert_eq!(last.downloaded_bytes, payload.len() as u64);
    assert_eq!(last.total_bytes, Some(payload.len() as u64));

    // 2. SHA-256 mismatch rejects download and deletes `.part`.
    let bad_payload = b"corrupted-release-payload".to_vec();
    let bad_server_payload = bad_payload.clone();
    let (bad_url, bad_server) = spawn_http_server(1, move |_target, stream| {
        let header = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            bad_server_payload.len()
        );
        let _ = stream.write_all(header.as_bytes());
        let _ = stream.write_all(&bad_server_payload);
    });

    let bad_artifact = UpdateArtifact {
        filename: "bad-checksum.zip".into(),
        url: format!("{bad_url}/bad.zip"),
        sha256: "f".repeat(64),
        size: bad_payload.len() as u64,
    };
    let err = download_and_verify(&bad_artifact, &dir, &cancel, |_| {})
        .expect_err("SHA-256 mismatch must fail");
    bad_server.join().expect("join bad server");
    assert!(matches!(err, PalError::OsError { .. }));
    assert!(
        !dir.join("bad-checksum.zip").exists(),
        "corrupt artifact must not be committed"
    );
    assert!(
        !dir.join("bad-checksum.zip.part").exists(),
        ".part file must be deleted on SHA-256 mismatch"
    );

    // 3. Cancellation mid-stream aborts cleanly and deletes `.part`.
    let cancel_flag = Arc::new(AtomicBool::new(false));
    let cancel_for_cb = Arc::clone(&cancel_flag);
    let chunks_sent = Arc::new(AtomicUsize::new(0));
    let chunks_for_server = Arc::clone(&chunks_sent);

    let (cancel_url, cancel_server) = spawn_http_server(1, move |_target, stream| {
        let total = 32_768 * 20;
        let header =
            format!("HTTP/1.1 200 OK\r\nContent-Length: {total}\r\nConnection: close\r\n\r\n");
        if stream.write_all(header.as_bytes()).is_err() {
            return;
        }
        let block = vec![0x5Au8; 32_768];
        for _ in 0..20 {
            if stream.write_all(&block).is_err() {
                break;
            }
            let _ = stream.flush();
            chunks_for_server.fetch_add(1, Ordering::Relaxed);
            thread::sleep(Duration::from_millis(60));
        }
    });

    let cancel_artifact = UpdateArtifact {
        filename: "cancelled.zip".into(),
        url: format!("{cancel_url}/slow.zip"),
        sha256: "0".repeat(64),
        size: 32_768 * 20,
    };
    let cancel_err = download_and_verify(&cancel_artifact, &dir, &cancel_flag, |_| {
        cancel_for_cb.store(true, Ordering::Relaxed);
    })
    .expect_err("cancelled download must fail");
    cancel_server.join().expect("join cancel server");
    assert!(matches!(cancel_err, PalError::Cancelled));
    assert!(!dir.join("cancelled.zip").exists());
    assert!(
        !dir.join("cancelled.zip.part").exists(),
        ".part file must be deleted when download is cancelled"
    );

    let _ = fs::remove_dir_all(&dir);
}
