//! Regression tests for the remote client surface (`remote.rs`): relay header/target/stream
//! hygiene, `remote_call` deadlines and non-JSON answers, and `errorReason` in the status shape.
//! Every server here is a loopback mock owned by the test; nothing leaves the machine.

use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use teamproxy_core::config::{PoolKind, RemoteClientConfig};
use teamproxy_core::tls::build_http_client;
use teamproxy_server::remote::{
    build_teamproxy_status, is_origin_form_target, remote_call, remote_call_timeout_for,
    remote_call_with_timeout, start_remote_relay, REMOTE_CALL_TIMEOUT, REMOTE_RELOAD_TIMEOUT,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;

const TOKEN: &str = "remote-token-audit-cfg-1234567890";

/// Read one HTTP/1.1 request head (up to the blank line).
async fn read_head(stream: &mut TcpStream) -> String {
    let mut buf = Vec::new();
    let mut byte = [0u8; 1];
    while !buf.ends_with(b"\r\n\r\n") {
        match stream.read(&mut byte).await {
            Ok(0) | Err(_) => break,
            Ok(_) => buf.push(byte[0]),
        }
    }
    String::from_utf8_lossy(&buf).to_string()
}

/// A one-shot-per-connection mock upstream: records every request head and answers with
/// `response` (raw bytes); when `abort_after_write` the socket is dropped without finishing.
async fn mock_upstream(response: &'static [u8]) -> (String, Arc<Mutex<Vec<String>>>, JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    let heads = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&heads);
    let task = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let seen = Arc::clone(&seen);
            tokio::spawn(async move {
                let head = read_head(&mut stream).await;
                seen.lock().unwrap().push(head);
                let _ = stream.write_all(response).await;
                let _ = stream.flush().await;
                // Dropping the stream closes it (an unfinished chunked body stays unfinished).
            });
        }
    });
    (base, heads, task)
}

async fn raw_request(port: u16, request: &str) -> String {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut out = Vec::new();
    let _ = tokio::time::timeout(Duration::from_secs(5), stream.read_to_end(&mut out)).await;
    String::from_utf8_lossy(&out).to_string()
}

#[tokio::test]
async fn relay_drops_dynamic_hop_by_hop_accept_encoding_and_local_credentials() {
    let (base, heads, upstream) =
        mock_upstream(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\nX-Up-Hop: 1\r\n\r\nok").await;
    let (relay_port, shut) = start_remote_relay(base, TOKEN.to_string()).await.unwrap();

    let resp = raw_request(
        relay_port,
        "GET /v1/models?x=1 HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close, x-secret-hop\r\n\
         X-Secret-Hop: must-not-leave\r\nAccept-Encoding: zstd\r\nAuthorization: Bearer local-login\r\n\
         X-Api-Key: local-key\r\nX-Keep: kept\r\n\r\n",
    )
    .await;
    assert!(resp.starts_with("HTTP/1.1 200"), "{resp}");
    assert!(resp.contains("\r\n2\r\nok\r\n0\r\n\r\n"), "{resp}");

    let head = heads.lock().unwrap()[0].to_ascii_lowercase();
    assert!(head.starts_with("get /v1/models?x=1 http/1.1"), "{head}");
    assert!(head.contains(&format!("x-api-key: {}", TOKEN.to_ascii_lowercase())), "{head}");
    assert!(head.contains("x-keep: kept"), "{head}");
    assert!(!head.contains("x-secret-hop"), "{head}");
    assert!(!head.contains("zstd"), "{head}");
    assert!(!head.contains("local-login"), "{head}");
    assert!(!head.contains("local-key"), "{head}");

    let _ = shut.send(true);
    upstream.abort();
}

#[tokio::test]
async fn relay_rejects_non_origin_form_targets_without_contacting_upstream() {
    let (base, heads, upstream) =
        mock_upstream(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
    let (relay_port, shut) = start_remote_relay(base, TOKEN.to_string()).await.unwrap();

    for target in ["http://evil.example/v1/models", "//evil.example/v1/models"] {
        let resp = raw_request(
            relay_port,
            &format!("GET {target} HTTP/1.1\r\nHost: evil.example\r\nConnection: close\r\n\r\n"),
        )
        .await;
        assert!(resp.starts_with("HTTP/1.1 400"), "{target}: {resp}");
        assert!(resp.contains("invalid_request_error"), "{resp}");
    }
    assert!(heads.lock().unwrap().is_empty());

    assert!(is_origin_form_target("/v1/messages?beta=true"));
    assert!(!is_origin_form_target("//host/x"));
    assert!(!is_origin_form_target("*"));
    assert!(!is_origin_form_target("http://h/x"));

    let _ = shut.send(true);
    upstream.abort();
}

#[tokio::test]
async fn relay_propagates_upstream_stream_failure_as_truncation() {
    // A chunked SSE body that dies after one chunk (no terminating `0\r\n\r\n`).
    let (base, _heads, upstream) = mock_upstream(
        b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n6\r\nhello\n\r\n",
    )
    .await;
    let (relay_port, shut) = start_remote_relay(base, TOKEN.to_string()).await.unwrap();
    let client = build_http_client(Some(Duration::from_secs(10)), false).unwrap();
    let resp = client
        .get(format!("http://127.0.0.1:{relay_port}/v1/stream"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    // Before the fix the relay ended the body cleanly, so the client got a "complete" response.
    assert!(resp.bytes().await.is_err());

    let _ = shut.send(true);
    upstream.abort();
}

#[tokio::test]
async fn relay_refuses_bad_token_or_non_origin_url() {
    assert!(start_remote_relay("http://127.0.0.1:1".into(), "bad token".into()).await.is_err());
    assert!(start_remote_relay("http://127.0.0.1:1".into(), String::new()).await.is_err());
    assert!(start_remote_relay("http://example.com".into(), TOKEN.into()).await.is_err());
    assert!(start_remote_relay("https://h.ts.net:8457/path".into(), TOKEN.into()).await.is_err());
    assert!(start_remote_relay("https://user:pw@h.ts.net:8457".into(), TOKEN.into()).await.is_err());
}

fn client_cfg(url: String) -> RemoteClientConfig {
    RemoteClientConfig {
        url,
        token: TOKEN.to_string(),
        extra: Default::default(),
    }
}

#[tokio::test]
async fn remote_call_rejects_non_json_success_and_reports_timeouts() {
    let (base, _heads, upstream) = mock_upstream(
        b"HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: 13\r\nConnection: close\r\n\r\n<html></html>",
    )
    .await;
    let err = remote_call(&client_cfg(base), http::Method::GET, "/teamproxy/status", None)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("원격 응답을 읽을 수 없습니다(HTTP 200)"), "{err}");
    upstream.abort();

    let (base, _heads, upstream) = mock_upstream(
        b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 11\r\nConnection: close\r\n\r\n{\"ok\":true}",
    )
    .await;
    let ok = remote_call(&client_cfg(base), http::Method::GET, "/teamproxy/status", None)
        .await
        .unwrap();
    assert_eq!(ok, json!({ "ok": true }));
    upstream.abort();

    // A pool that accepts but never answers: the per-call deadline fires with a Korean cause.
    let silent = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://127.0.0.1:{}", silent.local_addr().unwrap().port());
    let hold = tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((stream, _)) = silent.accept().await {
            held.push(stream);
        }
    });
    let started = std::time::Instant::now();
    let err = remote_call_with_timeout(
        &client_cfg(base),
        http::Method::POST,
        "/teamproxy/reload",
        None,
        Duration::from_millis(300),
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("초 안에 답이 없음"), "{err}");
    assert!(started.elapsed() < Duration::from_secs(5));
    hold.abort();

    assert_eq!(remote_call_timeout_for("/teamproxy/reload"), REMOTE_RELOAD_TIMEOUT);
    assert_eq!(remote_call_timeout_for("/teamproxy/reload?x=1"), REMOTE_RELOAD_TIMEOUT);
    assert_eq!(remote_call_timeout_for("/teamproxy/status"), REMOTE_CALL_TIMEOUT);
    assert_eq!(REMOTE_RELOAD_TIMEOUT, Duration::from_secs(120));
}

#[test]
fn teamproxy_status_carries_error_reason() {
    let snapshot = json!({
        "accounts": [
            { "name": "a1", "status": "error", "errorReason": "auth-revoked", "enabled": true },
            { "name": "a2", "status": "active", "errorReason": null, "enabled": true },
        ]
    });
    let out = build_teamproxy_status(&snapshot, PoolKind::Codex, "test", Value::Null, Value::Null, 0);
    assert_eq!(out["accounts"][0]["errorReason"], "auth-revoked");
    assert_eq!(out["accounts"][0]["state"], "error");
    assert_eq!(out["accounts"][1]["errorReason"], Value::Null);
}
