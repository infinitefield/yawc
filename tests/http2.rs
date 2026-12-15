//! End-to-end tests for WebSockets over HTTP/2 (RFC 8441).
//!
//! The server is hyper's HTTP/2 server with `enable_connect_protocol()`, the client is
//! yawc's HTTP/2 handshake. Everything runs over plaintext TCP using HTTP/2 prior
//! knowledge so the tests do not need certificates.

// The wasm build compiles integration tests too, and none of this exists there.
#![cfg(all(feature = "http2", not(target_arch = "wasm32")))]

mod echo;

use futures::{SinkExt, StreamExt};
use std::net::SocketAddr;
use yawc::{
    close::CloseCode, frame::OpCode, Frame, HttpVersion, HttpWebSocket, Options, WebSocket,
};

/// Connects to `addr` over HTTP/2 prior knowledge.
async fn connect(addr: SocketAddr, options: Options) -> yawc::Result<HttpWebSocket> {
    connect_with(addr, options, HttpVersion::Http2).await
}

/// Connects to `addr` with an explicit version selection.
async fn connect_with(
    addr: SocketAddr,
    options: Options,
    version: HttpVersion,
) -> yawc::Result<HttpWebSocket> {
    WebSocket::connect(format!("ws://{addr}/chat").parse()?)
        .http_version(version)
        .with_options(options)
        .await
}

#[tokio::test]
async fn echoes_text_and_binary() {
    let addr = echo::http2(Options::default(), true).await;
    let mut ws = connect(addr, Options::default()).await.unwrap();

    ws.send(Frame::text("hello over h2")).await.unwrap();
    let frame = ws.next().await.unwrap();
    assert_eq!(frame.opcode(), OpCode::Text);
    assert_eq!(frame.payload().as_ref(), b"hello over h2");

    ws.send(Frame::binary(vec![1, 2, 3, 4])).await.unwrap();
    let frame = ws.next().await.unwrap();
    assert_eq!(frame.opcode(), OpCode::Binary);
    assert_eq!(frame.payload().as_ref(), &[1, 2, 3, 4]);
}

#[tokio::test]
async fn echoes_payload_larger_than_one_h2_frame() {
    // Comfortably past the 16 KiB default HTTP/2 frame size, so the payload is split
    // across DATA frames and reassembled by the stream adapter.
    let payload = vec![0xa5_u8; 256 * 1024];
    let options = Options::default().with_limits(1024 * 1024, 4 * 1024 * 1024);

    let addr = echo::http2(options.clone(), true).await;
    let mut ws = connect(addr, options).await.unwrap();

    ws.send(Frame::binary(payload.clone())).await.unwrap();
    let frame = ws.next().await.unwrap();

    assert_eq!(frame.opcode(), OpCode::Binary);
    assert_eq!(frame.payload().len(), payload.len());
    assert_eq!(frame.payload().as_ref(), payload.as_slice());
}

#[tokio::test]
async fn echoes_with_permessage_deflate() {
    let options = Options::default().with_balanced_compression();

    let addr = echo::http2(options.clone(), true).await;
    let mut ws = connect(addr, options).await.unwrap();

    // Highly compressible, so this exercises the deflate path rather than the
    // passthrough one.
    let payload = "yawc ".repeat(4096);
    ws.send(Frame::text(payload.clone())).await.unwrap();

    let frame = ws.next().await.unwrap();
    assert_eq!(frame.opcode(), OpCode::Text);
    assert_eq!(frame.payload().as_ref(), payload.as_bytes());
}

#[tokio::test]
async fn many_messages_in_sequence() {
    let addr = echo::http2(Options::default(), true).await;
    let mut ws = connect(addr, Options::default()).await.unwrap();

    for i in 0..100 {
        let msg = format!("message {i}");
        ws.send(Frame::text(msg.clone())).await.unwrap();

        let frame = ws.next().await.unwrap();
        assert_eq!(frame.payload().as_ref(), msg.as_bytes());
    }
}

#[tokio::test]
async fn completes_the_close_handshake() {
    let addr = echo::http2(Options::default(), true).await;
    let mut ws = connect(addr, Options::default()).await.unwrap();

    ws.send(Frame::close(CloseCode::Normal, b"bye"))
        .await
        .unwrap();

    let frame = ws.next().await.unwrap();
    assert_eq!(frame.opcode(), OpCode::Close);
    assert!(ws.next().await.is_none());
}

#[tokio::test]
async fn one_connection_carries_concurrent_websockets() {
    // Each connect() opens its own HTTP/2 connection, but they share one server task and
    // must not interfere.
    let addr = echo::http2(Options::default(), true).await;

    let mut sockets = Vec::new();
    for _ in 0..4 {
        sockets.push(connect(addr, Options::default()).await.unwrap());
    }

    for (i, ws) in sockets.iter_mut().enumerate() {
        ws.send(Frame::text(format!("socket {i}"))).await.unwrap();
    }

    for (i, ws) in sockets.iter_mut().enumerate() {
        let frame = ws.next().await.unwrap();
        assert_eq!(frame.payload().as_ref(), format!("socket {i}").as_bytes());
    }
}

#[tokio::test]
async fn server_without_connect_protocol_is_reported_clearly() {
    // Same server, but never advertising SETTINGS_ENABLE_CONNECT_PROTOCOL.
    let addr = echo::http2(Options::default(), false).await;

    let err = match connect(addr, Options::default()).await {
        Ok(_) => panic!("handshake unexpectedly succeeded without extended CONNECT support"),
        Err(err) => err,
    };

    assert!(
        err.is_handshake_error(),
        "expected a handshake error, got {err:?}"
    );
}

#[tokio::test]
async fn ping_is_answered_with_a_pong() {
    let addr = echo::http2(Options::default(), true).await;
    let mut ws = connect(addr, Options::default()).await.unwrap();

    ws.send(Frame::ping(&b"knock"[..])).await.unwrap();

    let frame = ws.next().await.unwrap();
    assert_eq!(frame.opcode(), OpCode::Pong);
    assert_eq!(frame.payload().as_ref(), b"knock");
}

#[tokio::test]
async fn http1_version_uses_the_upgrade_handshake() {
    // Selecting a version routes through the same builder as HTTP/2 but must still speak
    // the RFC 6455 handshake, against a server that only knows HTTP/1.1.
    let addr = echo::http1().await;
    let mut ws = connect_with(addr, Options::default(), HttpVersion::Http1)
        .await
        .unwrap();

    ws.send(Frame::text("over http/1.1")).await.unwrap();

    let frame = ws.next().await.unwrap();
    assert_eq!(frame.payload().as_ref(), b"over http/1.1");
}

#[tokio::test]
async fn the_default_version_is_http1() {
    // Selecting a version is opt-in, and the default must not drag an existing caller
    // onto the RFC 8441 path.
    assert_eq!(HttpVersion::default(), HttpVersion::Http1);

    let addr = echo::http1().await;
    let mut ws = connect_with(addr, Options::default(), HttpVersion::default())
        .await
        .unwrap();

    ws.send(Frame::text("default is 6455")).await.unwrap();

    let frame = ws.next().await.unwrap();
    assert_eq!(frame.payload().as_ref(), b"default is 6455");
}

#[tokio::test]
async fn http1_version_carries_compression() {
    let addr = echo::http1().await;
    let options = Options::default().with_balanced_compression();

    let mut ws = connect_with(addr, options, HttpVersion::Http1)
        .await
        .unwrap();

    let payload = "deflate me ".repeat(2048);
    ws.send(Frame::text(payload.clone())).await.unwrap();

    let frame = ws.next().await.unwrap();
    assert_eq!(frame.payload().as_ref(), payload.as_bytes());
}

#[tokio::test]
async fn http2_against_an_http1_server_fails_rather_than_hanging() {
    let addr = echo::http1().await;

    let result = connect_with(addr, Options::default(), HttpVersion::Http2).await;

    assert!(
        result.is_err(),
        "expected HTTP/2 prior knowledge to fail against an HTTP/1.1 server"
    );
}

#[tokio::test]
async fn fragmented_message_is_reassembled() {
    let addr = echo::http2(Options::default(), true).await;
    let ws = connect(addr, Options::default()).await.unwrap();
    let mut streaming = ws.into_streaming();

    streaming
        .send(Frame::text("first ").with_fin(false))
        .await
        .unwrap();
    streaming
        .send(Frame::continuation("second").with_fin(true))
        .await
        .unwrap();

    // The server reassembles, so what comes back is one unfragmented message.
    let mut received = Vec::new();
    while let Some(frame) = streaming.next().await {
        received.extend_from_slice(frame.payload());
        if frame.is_fin() {
            break;
        }
    }

    assert_eq!(received, b"first second");
}
