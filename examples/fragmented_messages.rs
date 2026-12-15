//! Example demonstrating how to send large data as fragmented WebSocket messages.
//!
//! Message fragmentation allows you to:
//! - Send large messages in smaller chunks without loading everything into memory
//! - Start sending data before knowing the total size
//! - Implement backpressure and flow control
//!
//! According to RFC 6455, a fragmented message consists of:
//! 1. An initial frame with FIN=0 and an opcode (Text or Binary)
//! 2. Zero or more continuation frames with FIN=0 and opcode=Continuation
//! 3. A final continuation frame with FIN=1 and opcode=Continuation

mod common;

use anyhow::Context;
use futures::{SinkExt, StreamExt};
use yawc::{Frame, OpCode, Options, WebSocket};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    simple_logger::init_with_level(log::Level::Info).expect("Failed to initialize logger");

    // Start echo server
    let server_handle = tokio::spawn(run_server());

    // Wait for server to start
    tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;

    // Connect to server
    let client = WebSocket::connect("ws://localhost:9003".parse()?)
        .with_options(
            Options::default()
                .with_high_compression()
                .with_max_fragment_size(1024),
        )
        .await?;

    log::info!("Streaming large text in fragments");

    // Generate large text (e.g., a novel or large document)
    let large_text = common::generate_large_text();
    let fragment_size = 4096;
    let fragments = common::fragments(&large_text, fragment_size);
    let count = fragments.len();

    log::info!("Total data size: {} bytes", large_text.len());
    log::info!("Fragment size: {} bytes", fragment_size);
    log::info!("Number of fragments: {}", count);

    // Split the WebSocket for concurrent read/write
    let (mut write, mut read) = client.split();

    // Spawn a task to receive the echo
    let read_task = tokio::spawn(async move {
        if let Some(frame) = read.next().await {
            log::info!(
                "Received reassembled message: {} bytes",
                frame.payload().len()
            );
            log::info!(
                "First 100 chars: {}",
                std::str::from_utf8(&frame.payload()[..100]).unwrap()
            );
        }
    });

    for (i, frame) in fragments.enumerate() {
        log::info!(
            "Sending fragment {}/{}: {} bytes (FIN={})",
            i + 1,
            count,
            frame.payload().len(),
            frame.is_fin()
        );

        write.send(frame).await.context("client")?;
    }

    log::info!("Sent all fragments");

    // Wait for the echo to be received
    read_task.await.unwrap();

    // Close connection
    write
        .send(Frame::close(yawc::close::CloseCode::Normal, b"Done"))
        .await?;

    server_handle.abort();
    Ok(())
}

async fn run_server() -> yawc::Result<()> {
    use tokio::net::TcpListener;

    let listener = TcpListener::bind("0.0.0.0:9003").await?;

    common::serve(listener, handle_client).await
}

async fn handle_client(fut: yawc::UpgradeFut) -> yawc::Result<()> {
    let mut ws = fut.await?;

    // The WebSocket reassembles fragments before echoing the message.
    while let Some(frame) = ws.next().await {
        match frame.opcode() {
            OpCode::Text | OpCode::Binary => {
                log::info!(
                    "[Server] Received complete message: {} bytes",
                    frame.payload().len()
                );
                ws.send(frame).await?;
            }
            _ => {}
        }
    }

    log::warn!("User closed connection");

    Ok(())
}
