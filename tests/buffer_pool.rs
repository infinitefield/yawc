#![cfg(not(target_arch = "wasm32"))]

//! Opening and closing many connections keeps memory flat, and reusing a buffer never
//! changes a message the application still holds.
//!
//! This file holds a single test because the counting allocator is process-wide.
mod common;

use std::sync::LazyLock;

use bytes::Bytes;
use futures::{future::join_all, FutureExt, SinkExt, StreamExt};
use tokio::{
    io::{duplex, AsyncWriteExt},
    runtime::Builder,
};
use yawc::{Frame, Options, Role, WebSocket};

const CAPACITY: usize = 16 * 1024;
const CONNECTIONS_PER_ROUND: usize = 100;
/// Below, at and above the buffer capacity.
const SIZES: [usize; 6] = [0, 20, 1024, CAPACITY - 1, CAPACITY, 3 * CAPACITY];
/// The pool keeps at most 8 buffers per thread. Growing for a partial frame can double
/// one. The rest is room for allocator and runtime noise.
const MAX_POOLED_BYTES: isize = (8 * 2 * CAPACITY + 64 * 1024) as isize;

fn options() -> Options {
    Options::default()
        .without_compression()
        .with_read_buffer_capacity(CAPACITY)
        .with_backpressure_boundary(CAPACITY)
}

/// A payload that differs between neighbouring connections and messages.
fn payload(connection: usize, message: usize) -> Bytes {
    static PATTERN: LazyLock<Vec<u8>> =
        LazyLock::new(|| (0..4 * CAPACITY).map(|index| (index % 251) as u8).collect());
    let start = (connection * 31 + message * 7) % 251;
    let size = SIZES[(connection + message) % SIZES.len()];
    Bytes::copy_from_slice(&PATTERN[start..start + size])
}

/// Echoes messages while holding every one received, then closes in one of three ways.
async fn connection(id: usize) {
    let (client_io, server_io) = duplex(16 * 1024);
    let mut client = WebSocket::from_stream(client_io, Role::Client, options()).expect("client");
    let mut server = WebSocket::from_stream(server_io, Role::Server, options()).expect("server");
    let echo = async {
        let mut held = Vec::new();
        for _ in 0..SIZES.len() {
            let frame = server.next().await.expect("server receives");
            held.push(frame.payload().clone());
            server.send(frame).await.expect("server sends");
        }
        (server, held)
    };
    let talk = async {
        let mut held = Vec::new();
        for message in 0..SIZES.len() {
            client
                .send(Frame::binary(payload(id, message)))
                .await
                .expect("client sends");
            let frame = client.next().await.expect("client receives");
            held.push(frame.payload().clone());
            tokio::task::yield_now().await;
        }
        (client, held)
    };
    let ((mut server, server_held), (mut client, client_held)) = tokio::join!(echo, talk);
    match id % 3 {
        0 => drop((client, server)),
        1 => {
            let (_, closed) = tokio::join!(client.close(), server.next());
            assert!(closed.is_none_or(|frame| frame.payload().len() < 126));
        }
        _ => {
            // The peer disappears in the middle of a frame.
            // SAFETY: the connection is not used again.
            let (framed, _, _) = unsafe { client.split_stream() };
            let mut io = framed.into_inner();
            io.write_all(&[0x82, 0xfe, 0x40, 0x00, 1, 2, 3, 4, 5])
                .await
                .expect("partial frame");
            drop(io);
            assert!(server.next().await.is_none());
        }
    }
    for held in [server_held, client_held] {
        for (message, bytes) in held.iter().enumerate() {
            assert!(
                *bytes == payload(id, message),
                "connection {id} message {message} changed while held"
            );
        }
    }
}

/// Leaves every connection holding a buffer with half a frame, then completes them all,
/// so far more buffers are returned at once than the pool may keep.
async fn burst() {
    let mut open = Vec::new();
    for _ in 0..CONNECTIONS_PER_ROUND {
        let (mut client, server_io) = duplex(1024);
        let mut server =
            WebSocket::from_stream(server_io, Role::Server, options()).expect("server");
        client
            .write_all(&[0x82, 0x84, 0, 0, 0, 0, 1, 2])
            .await
            .expect("half a frame");
        assert!(server.next().now_or_never().is_none());
        open.push((client, server));
    }
    for (client, server) in &mut open {
        client.write_all(&[3, 4]).await.expect("other half");
        let frame = server.next().await.expect("server receives");
        assert_eq!(frame.payload().as_ref(), [1, 2, 3, 4]);
        drop(frame);
        assert!(server.next().now_or_never().is_none());
    }
}

async fn churn(rounds: usize, mut after_round: impl FnMut(usize)) {
    for round in 0..rounds {
        let tasks = (0..CONNECTIONS_PER_ROUND)
            .map(|index| tokio::spawn(connection(round * CONNECTIONS_PER_ROUND + index)));
        for result in join_all(tasks).await {
            result.expect("connection");
        }
        // Last, because connections that close while reading take a buffer with them.
        burst().await;
        after_round(round);
    }
}

#[test]
fn churning_connections_keeps_memory_flat() {
    let start = common::live_bytes();

    let runtime = Builder::new_current_thread().build().expect("runtime");
    let mut settled = 0;
    runtime.block_on(churn(40, |round| {
        let live = common::live_bytes() - start;
        if round == 9 {
            settled = live;
        }
        assert!(live < MAX_POOLED_BYTES, "round {round} left {live} bytes");
        assert!(
            round < 10 || live <= settled + CAPACITY as isize * 2,
            "round {round} grew from {settled} to {live} bytes"
        );
    }));
    drop(runtime);

    // Worker threads free their buffers when they exit. Everything runs on them, since
    // this thread stays alive and keeps its own pool.
    let before = common::live_bytes();
    let runtime = Builder::new_multi_thread()
        .worker_threads(4)
        .build()
        .expect("runtime");
    runtime
        .block_on(runtime.spawn(churn(20, |_| {})))
        .expect("churn");
    drop(runtime);
    let left = common::live_bytes() - before;
    assert!(left < CAPACITY as isize, "exited workers left {left} bytes");
}
