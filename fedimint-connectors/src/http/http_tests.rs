use std::sync::Arc;

use fedimint_core::util::SafeUrl;
use reqwest::Method;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpListener;

use super::{
    ERROR_BODY_READ_TIMEOUT, HttpConnection, MAX_ERROR_BODY_BYTES, MAX_ERROR_EXCERPT_CHARS,
};
use crate::IGatewayConnection as _;
use crate::error::ServerError;

async fn request_with_body(body: &str) -> Result<serde_json::Value, ServerError> {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("test listener binds");
    let address = listener.local_addr().expect("listener has address");
    let body = body.to_string();
    fedimint_core::runtime::spawn("error body HTTP test server", async move {
        let (mut stream, _) = listener.accept().await.expect("request connects");
        let mut request = [0; 4096];
        let _ = stream
            .read(&mut request)
            .await
            .expect("request can be read");
        let response = format!(
            "HTTP/1.1 503 Service Unavailable\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        );
        stream
            .write_all(response.as_bytes())
            .await
            .expect("response can be written");
    });

    HttpConnection {
        client: Arc::new(reqwest::Client::new()),
        base_url: SafeUrl::parse(&format!("http://{address}/")).expect("test URL is safe"),
    }
    .request(None, Method::GET, "pay_invoice", None)
    .await
}

#[tokio::test]
async fn unstructured_error_body_reaches_the_client() {
    let Err(ServerError::InvalidRequest(message)) =
        request_with_body("  unable to find a path to destination\n").await
    else {
        panic!("expected InvalidRequest");
    };
    assert_eq!(
        message,
        "HTTP request returned unexpected status: 503 Service Unavailable: unable to find a path to destination"
    );
}

#[tokio::test]
async fn blank_error_body_keeps_the_status_only_message() {
    let Err(ServerError::InvalidRequest(message)) = request_with_body(" \r\n ").await else {
        panic!("expected InvalidRequest");
    };
    assert_eq!(
        message,
        "HTTP request returned unexpected status: 503 Service Unavailable"
    );
}

#[tokio::test]
async fn long_error_body_is_capped() {
    let body = "y".repeat(MAX_ERROR_EXCERPT_CHARS + 1);
    let Err(ServerError::InvalidRequest(message)) = request_with_body(&body).await else {
        panic!("expected InvalidRequest");
    };
    assert!(message.ends_with(&format!(": {}...", "y".repeat(MAX_ERROR_EXCERPT_CHARS))));
}

#[tokio::test]
async fn control_chars_in_error_body_are_replaced() {
    let Err(ServerError::InvalidRequest(message)) =
        request_with_body("no route\x1b[31m\rforged line").await
    else {
        panic!("expected InvalidRequest");
    };
    assert_eq!(
        message,
        "HTTP request returned unexpected status: 503 Service Unavailable: no route [31m forged line"
    );
}

#[tokio::test]
async fn json_error_body_is_not_shown() {
    let Err(ServerError::InvalidRequest(message)) =
        request_with_body(r#"{"error":"some_code"}"#).await
    else {
        panic!("expected InvalidRequest");
    };
    assert_eq!(
        message,
        "HTTP request returned unexpected status: 503 Service Unavailable"
    );
}

#[tokio::test]
async fn oversized_error_body_keeps_the_status_only_message() {
    let body = "x".repeat(MAX_ERROR_BODY_BYTES + 1);
    let Err(ServerError::InvalidRequest(message)) = request_with_body(&body).await else {
        panic!("expected InvalidRequest");
    };
    assert_eq!(
        message,
        "HTTP request returned unexpected status: 503 Service Unavailable"
    );
}

#[tokio::test]
async fn stalled_error_body_keeps_the_status_only_message() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (release, wait) = tokio::sync::oneshot::channel::<()>();
    let server = fedimint_core::runtime::spawn("stalled error response", async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut request = [0; 4096];
        assert_ne!(stream.read(&mut request).await.unwrap(), 0);
        // No Content-Length shortcut: exercise the deadline while reading a
        // chunked response whose next chunk never arrives.
        stream
            .write_all(
                b"HTTP/1.1 503 Service Unavailable\r\ntransfer-encoding: chunked\r\n\r\n1\r\n{\r\n",
            )
            .await
            .unwrap();
        wait.await.unwrap();
    });
    let result = fedimint_core::task::timeout(
        ERROR_BODY_READ_TIMEOUT + std::time::Duration::from_secs(5),
        HttpConnection {
            client: Arc::new(reqwest::Client::new()),
            base_url: SafeUrl::parse(&format!("http://{address}/")).unwrap(),
        }
        .request(None, Method::GET, "pay_invoice", None),
    )
    .await
    .expect("error-body deadline must bound the request");
    let Err(ServerError::InvalidRequest(message)) = result else {
        panic!("expected InvalidRequest");
    };
    assert_eq!(
        message,
        "HTTP request returned unexpected status: 503 Service Unavailable"
    );
    release.send(()).unwrap();
    server.await.unwrap();
}
