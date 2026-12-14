#![cfg(not(target_arch = "wasm32"))]

//! A connection that keeps its grown buffers sends and receives large compressed
//! messages without allocating, as a client and as a server.
//!
//! This file holds a single test because the counting allocator is process-wide.
mod common;

use bytes::Bytes;
use futures::{SinkExt, StreamExt};
use tokio::io::duplex;
use yawc::{Frame, Options, Role, WebSocket};

/// A book-like message far over the default 1 KiB that still compresses to a small frame.
fn large_payload() -> Bytes {
    let levels: Vec<String> = (0..20_000).map(|tick| format!("[0.{tick:05},1]")).collect();
    Bytes::from(format!("{{\"bids\":[{}]}}", levels.join(",")))
}

/// Which side of the connection sends the large messages.
#[derive(Clone, Copy, Debug)]
enum Sender {
    Client,
    Server,
}

/// Allocations while one side sends and the other receives the last 16 of 48 large
/// messages, the sender fragmenting them into `fragment`-sized frames if set.
async fn message_allocations(
    options: Options,
    extensions: Option<&str>,
    sender: Sender,
    fragment: Option<usize>,
) -> usize {
    let sender_options = match fragment {
        Some(size) => options.clone().with_max_fragment_size(size),
        None => options.clone(),
    };
    let (client_options, server_options) = match sender {
        Sender::Client => (sender_options, options),
        Sender::Server => (options, sender_options),
    };
    // Room for a whole message, so a send completes before its receive.
    let (client_io, server_io) = duplex(1 << 20);
    let server =
        WebSocket::from_stream_with_extensions(server_io, Role::Server, extensions, server_options)
            .expect("the server accepts options");
    let client =
        WebSocket::from_stream_with_extensions(client_io, Role::Client, extensions, client_options)
            .expect("the client accepts options");
    let (mut tx, mut rx) = match sender {
        Sender::Client => (client, server),
        Sender::Server => (server, client),
    };
    let payload = large_payload();
    let mut allocations = 0;
    for index in 0..48 {
        let before = common::allocations();
        tx.send(Frame::text(payload.clone())).await.expect("send");
        let received = rx.next().await.expect("receive");
        assert_eq!(received.payload(), &payload);
        drop(received);
        if index >= 32 {
            allocations += common::allocations() - before;
        }
    }
    allocations
}

#[tokio::test]
async fn large_messages_reuse_retained_buffers() {
    let payload_len = large_payload().len();
    assert!(payload_len > 200 * 1024);
    // The sender grows its deflate output and write buffers; the receiver its read
    // buffer for whole frames, its assembly buffer for fragments, and its inflate
    // output buffer.
    for (extensions, base) in [
        (
            Some("permessage-deflate"),
            Options::default().with_balanced_compression(),
        ),
        (None, Options::default().without_compression()),
    ] {
        for sender in [Sender::Client, Sender::Server] {
            for fragment in [None, Some(16 * 1024)] {
                let default = message_allocations(base.clone(), extensions, sender, fragment).await;
                assert!(
                    default > 0,
                    "the default gives grown buffers away ({extensions:?}, {sender:?}, {fragment:?})"
                );
                let retained = message_allocations(
                    base.clone().with_retained_buffer_limit(payload_len),
                    extensions,
                    sender,
                    fragment,
                )
                .await;
                assert_eq!(
                    retained, 0,
                    "retained buffers allocated per message ({extensions:?}, {sender:?}, {fragment:?})"
                );
            }
        }
    }
}
