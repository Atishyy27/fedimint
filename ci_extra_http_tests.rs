use std::sync::Arc;
use std::time::Duration;

use fedimint_core::util::SafeUrl;
use reqwest::Method;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpListener;

use super::{
    ERROR_BODY_READ_TIMEOUT, HttpConnection, MAX_ERROR_BODY_BYTES, MAX_ERROR_EXCERPT_CHARS,
};
use crate::IGatewayConnection as _;
use crate::error::ServerError;

const UNAVAILABLE: &str = "503 Service Unavailable";
const BASE: &str = "HTTP request returned unexpected status: 503 Service Unavailable";

/// What the server does once the response bytes are written
#[derive(Clone, Copy)]
enum After {
    Close,
    /// Keep the connection open until the client drops it
    Hold,
}

async fn request_raw(response: Vec<u8>, after: After) -> Result<serde_json::Value, ServerError> {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("test listener binds");
    let address = listener.local_addr().expect("listener has address");
    fedimint_core::runtime::spawn("error body HTTP test server", async move {
        let (mut stream, _) = listener.accept().await.expect("request connects");
        // Drain the whole request head, so that closing does not reset the connection
        let mut request = Vec::new();
        let mut buf = [0; 1024];
        while !request.windows(4).any(|w| w == b"\r\n\r\n") {
            let n = stream.read(&mut buf).await.expect("request can be read");
            assert_ne!(n, 0, "request ended early");
            request.extend_from_slice(&buf[..n]);
        }
        // The client may hang up before taking an oversized body
        let _ = stream.write_all(&response).await;
        if matches!(after, After::Hold) {
            while matches!(stream.read(&mut buf).await, Ok(n) if n > 0) {}
        }
    });

    HttpConnection {
        client: Arc::new(reqwest::Client::new()),
        base_url: SafeUrl::parse(&format!("http://{address}/")).expect("test URL is safe"),
    }
    .request(None, Method::GET, "pay_invoice", None)
    .await
}

/// Response declaring `content_length`, which need not match `body`
fn response(status: &str, content_length: usize, body: &[u8]) -> Vec<u8> {
    let mut response = format!(
        "HTTP/1.1 {status}\r\ncontent-length: {content_length}\r\nconnection: close\r\n\r\n"
    )
    .into_bytes();
    response.extend_from_slice(body);
    response
}

/// Single-chunk response without a content-length
fn chunked(body: &[u8], terminated: bool) -> Vec<u8> {
    let mut response = format!(
        "HTTP/1.1 {UNAVAILABLE}\r\ntransfer-encoding: chunked\r\nconnection: close\r\n\r\n{:x}\r\n",
        body.len()
    )
    .into_bytes();
    response.extend_from_slice(body);
    response.extend_from_slice(b"\r\n");
    if terminated {
        response.extend_from_slice(b"0\r\n\r\n");
    }
    response
}

fn error_message(result: Result<serde_json::Value, ServerError>) -> String {
    match result {
        Err(ServerError::InvalidRequest(message)) => message,
        other => panic!("expected InvalidRequest, got {other:?}"),
    }
}

async fn message_for(body: impl AsRef<[u8]>) -> String {
    let body = body.as_ref();
    error_message(request_raw(response(UNAVAILABLE, body.len(), body), After::Close).await)
}

fn with_excerpt(excerpt: &str) -> String {
    format!("{BASE}: {excerpt}")
}

#[test]
fn limits_match_the_spec() {
    assert_eq!(MAX_ERROR_EXCERPT_CHARS, 256);
    assert_eq!(MAX_ERROR_BODY_BYTES, 4096);
    assert_eq!(ERROR_BODY_READ_TIMEOUT, Duration::from_secs(5));
}

#[tokio::test]
async fn success_is_unaffected() {
    let body = br#"{"ok":true}"#;
    let result = request_raw(response("200 OK", body.len(), body), After::Close).await;
    assert_eq!(
        result.expect("200 succeeds"),
        serde_json::json!({"ok": true})
    );
}

#[tokio::test]
async fn message_carries_the_actual_status() {
    for status in ["201 Created", "404 Not Found"] {
        let result = request_raw(response(status, 4, b"nope"), After::Close).await;
        assert_eq!(
            error_message(result),
            format!("HTTP request returned unexpected status: {status}: nope")
        );
    }
}

#[tokio::test]
async fn plain_text_is_trimmed_and_appended() {
    assert_eq!(
        message_for("  \r\n no route to destination \n\t").await,
        with_excerpt("no route to destination")
    );
}

#[tokio::test]
async fn empty_and_whitespace_bodies_give_no_excerpt() {
    for body in ["", " ", " \r\n\t "] {
        assert_eq!(message_for(body).await, BASE, "body {body:?}");
    }
}

#[tokio::test]
async fn json_of_any_kind_gives_no_excerpt() {
    for body in [
        r#"{"error":"nope"}"#,
        "[1,2]",
        "{}",
        "42",
        "-1.5e3",
        "true",
        "false",
        "null",
        r#""quoted""#,
        " \n {\"a\":1} \n ",
    ] {
        assert_eq!(message_for(body).await, BASE, "body {body:?}");
    }
}

#[tokio::test]
async fn almost_json_is_plain_text() {
    for body in [r#"{"error":"#, "42 peers offline", "{} {}", "nul"] {
        assert_eq!(message_for(body).await, with_excerpt(body), "body {body:?}");
    }
}

#[tokio::test]
async fn control_characters_become_single_spaces() {
    assert_eq!(
        message_for("a\r\nb\tc\0d\x1b[1me\u{7f}f\u{85}g").await,
        with_excerpt("a  b c d [1me f g")
    );
}

// Assumes blankness is judged after control characters are replaced
#[tokio::test]
async fn control_characters_only_give_no_excerpt() {
    assert_eq!(message_for("\0\x01\x1b\x7f").await, BASE);
}

#[tokio::test]
async fn invalid_utf8_is_replaced() {
    assert_eq!(
        message_for(b"bad \xff byte \xc3").await,
        with_excerpt("bad \u{fffd} byte \u{fffd}")
    );
}

#[tokio::test]
async fn exactly_256_chars_is_not_cut() {
    let body = "a".repeat(256);
    assert_eq!(message_for(&body).await, with_excerpt(&body));
}

#[tokio::test]
async fn char_257_is_cut() {
    let body = format!("{}b", "a".repeat(256));
    assert_eq!(
        message_for(body).await,
        with_excerpt(&format!("{}...", "a".repeat(256)))
    );
}

#[tokio::test]
async fn trimmed_whitespace_does_not_count_as_cut() {
    let text = "a".repeat(256);
    let body = format!("{}{text}{}", " ".repeat(300), "\n".repeat(300));
    assert_eq!(message_for(body).await, with_excerpt(&text));
}

#[tokio::test]
async fn cap_counts_chars_not_bytes() {
    let fits = "é".repeat(256);
    assert_eq!(message_for(&fits).await, with_excerpt(&fits));

    assert_eq!(
        message_for("é".repeat(257)).await,
        with_excerpt(&format!("{fits}..."))
    );
}

#[tokio::test]
async fn four_byte_char_at_the_cap_stays_whole() {
    let kept = format!("{}🦀", "a".repeat(255));
    assert_eq!(
        message_for(format!("{kept}tail")).await,
        with_excerpt(&format!("{kept}..."))
    );
}

#[tokio::test]
async fn cap_counts_replacement_chars() {
    assert_eq!(
        message_for([0xff; 257]).await,
        with_excerpt(&format!("{}...", "\u{fffd}".repeat(256)))
    );
}

#[tokio::test]
async fn body_of_4096_bytes_is_excerpted() {
    let excerpt = with_excerpt(&format!("{}...", "a".repeat(256)));
    assert_eq!(message_for("a".repeat(4096)).await, excerpt);

    let result = request_raw(chunked("a".repeat(4096).as_bytes(), true), After::Close).await;
    assert_eq!(error_message(result), excerpt);
}

#[tokio::test]
async fn body_of_4097_bytes_gives_no_excerpt() {
    assert_eq!(message_for("a".repeat(4097)).await, BASE);
}

// No content-length, so the limit has to be enforced while reading
#[tokio::test]
async fn chunked_body_of_4097_bytes_gives_no_excerpt() {
    let result = request_raw(chunked("a".repeat(4097).as_bytes(), true), After::Close).await;
    assert_eq!(error_message(result), BASE);
}

#[tokio::test]
async fn close_before_content_length_gives_no_excerpt() {
    let result = request_raw(response(UNAVAILABLE, 100, b"partial"), After::Close).await;
    assert_eq!(error_message(result), BASE);
}

#[tokio::test]
async fn close_before_last_chunk_gives_no_excerpt() {
    let result = request_raw(chunked(b"partial", false), After::Close).await;
    assert_eq!(error_message(result), BASE);
}

// Takes ERROR_BODY_READ_TIMEOUT of real time; the outer bound turns a hang into a failure
#[tokio::test]
async fn stalled_body_gives_no_excerpt() {
    let result = fedimint_core::runtime::timeout(
        ERROR_BODY_READ_TIMEOUT * 3,
        request_raw(response(UNAVAILABLE, 100, b"partial"), After::Hold),
    )
    .await
    .expect("error body read is bounded");
    assert_eq!(error_message(result), BASE);
}
