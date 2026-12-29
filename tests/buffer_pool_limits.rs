#![cfg(not(target_arch = "wasm32"))]

//! Unusual options and oversized frames neither make a connection allocate more than it
//! was configured to, nor leave large buffers behind on the thread.
//!
//! This file holds a single test because the counting allocator is process-wide.
mod common;

use futures::{FutureExt, SinkExt, StreamExt};
use tokio::io::{duplex, AsyncReadExt, AsyncWriteExt, DuplexStream};
use yawc::{Frame, Options, Role, WebSocket};

const KIB: isize = 1024;
const CONNECTIONS: usize = 8;

fn options() -> Options {
    Options::default().without_compression()
}

fn server(io: DuplexStream, options: Options) -> WebSocket<DuplexStream> {
    WebSocket::from_stream(io, Role::Server, options).expect("server")
}

/// A masked frame with an all-zero key, so the payload is sent as is.
fn frame(opcode: u8, payload: &[u8]) -> Vec<u8> {
    let mut wire = vec![0x80 | opcode, 0xff];
    wire.extend((payload.len() as u64).to_be_bytes());
    wire.extend([0; 4]);
    wire.extend(payload);
    wire
}

/// The boundary says when to flush, not how much memory to allocate.
async fn large_boundary(boundary: usize) {
    let (io, mut peer) = duplex(4096);
    let mut server = server(io, options().with_backpressure_boundary(boundary));
    let before = common::live_bytes();
    for _ in 0..3 {
        server.feed(Frame::binary("hi")).await.expect("feed");
        let used = common::live_bytes() - before;
        assert!(used < 128 * KIB, "boundary {boundary} allocated {used}");
        server.flush().await.expect("flush");
        peer.read_exact(&mut [0; 4]).await.expect("frame");
    }
    // SAFETY: the parts are dropped.
    drop(unsafe { server.split_stream() });
}

/// A configured write capacity holds while the peer is slow, whatever the boundary is.
async fn small_write_capacity() {
    let before = common::live_bytes();
    let mut open = Vec::new();
    for _ in 0..CONNECTIONS {
        let (io, peer) = duplex(8);
        let options = options()
            .with_read_buffer_capacity(1024)
            .with_write_buffer_capacity(1024)
            .with_backpressure_boundary(1 << 20);
        let mut server = server(io, options);
        server.send(Frame::binary("hi")).await.expect("send");
        let blocked = server.send(Frame::binary("0123456789")).now_or_never();
        assert!(blocked.is_none());
        open.push((server, peer));
    }
    let used = (common::live_bytes() - before) / CONNECTIONS as isize;
    assert!(used < 8 * KIB, "each connection holds {used}");
}

/// A large write grows the write buffer, which must be freed once flushed.
async fn large_write() {
    let mut open = Vec::new();
    for _ in 0..CONNECTIONS {
        let (io, peer) = duplex(4 << 20);
        let mut server = server(io, options());
        server
            .send(Frame::binary(vec![b'a'; (1 << 20) - 1]))
            .await
            .expect("send");
        open.push((server, peer));
    }
    for (server, _) in &mut open {
        server.flush().await.expect("flush");
    }
}

/// An oversized Close frame is rejected on its header without retaining memory.
async fn oversized_close() {
    for _ in 0..CONNECTIONS {
        let (io, mut peer) = duplex(4 << 20);
        let mut server = server(io, options());
        let mut payload = vec![b'a'; (1 << 20) - 1];
        payload[..2].copy_from_slice(&1000u16.to_be_bytes());
        peer.write_all(&frame(0x8, &payload)).await.expect("close");
        assert!(matches!(
            server.next_frame().await,
            Err(yawc::WebSocketError::InvalidCloseFrame)
        ));
    }
}

/// The next frame's header drains a buffer that a large frame made grow.
async fn header_after_large_frame() {
    for _ in 0..CONNECTIONS {
        let (io, mut peer) = duplex(4 << 20);
        let mut server = server(io, options().with_read_buffer_capacity(0));
        let mut wire = frame(0x2, &vec![0; 600_000]);
        wire.extend([0x82, 0x85, 0, 0, 0, 0]);
        peer.write_all(&wire).await.expect("frames");
        assert_eq!(server.next().await.expect("frame").payload().len(), 600_000);
        assert!(server.next().now_or_never().is_none());
    }
}

/// Buffers too large for the pool stay with their connection and go away with it.
async fn large_capacity() {
    let mut open = Vec::new();
    for _ in 0..CONNECTIONS {
        let (io, mut peer) = duplex(64);
        let mut server = server(io, options().with_read_buffer_capacity(4 << 20));
        peer.write_all(&[0x82, 0x81, 0, 0]).await.expect("half");
        assert!(server.next().now_or_never().is_none());
        open.push((server, peer));
    }
    for (server, peer) in &mut open {
        peer.write_all(&[0, 0, 5]).await.expect("other half");
        assert_eq!(server.next().await.expect("frame").payload().as_ref(), [5]);
        assert!(server.next().now_or_never().is_none());
    }
}

#[tokio::test]
async fn unusual_sizes_do_not_hold_memory() {
    for boundary in [0, 1, 64 << 20, usize::MAX] {
        large_boundary(boundary).await;
    }
    small_write_capacity().await;

    let before = common::live_bytes();
    for (name, scenario) in [
        ("large_write", large_write().boxed_local()),
        ("oversized_close", oversized_close().boxed_local()),
        ("header", header_after_large_frame().boxed_local()),
        ("large_capacity", large_capacity().boxed_local()),
    ] {
        scenario.await;
        let left = common::live_bytes() - before;
        // Eight buffers of the default size, doubled at most twice.
        assert!(left <= 8 * 32 * KIB, "{name} left {left} bytes");
    }
}
