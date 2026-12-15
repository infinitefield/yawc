//! Example demonstrating streaming WebSocket data directly to disk using `split_stream`.
//!
//! This example shows how to use the low-level `split_stream` API to process individual
//! fragments as they arrive, without waiting for the complete message to be reassembled.
//!
//! This is useful for:
//! - Streaming large files to disk without loading them entirely in memory
//! - Processing data incrementally as it arrives
//! - Implementing custom backpressure and flow control
//! - Real-time data processing pipelines
//!
//! **Warning**: `split_stream()` is an unsafe, low-level API. For most use cases,
//! prefer the high-level `futures::StreamExt::split()` which handles protocol details
//! automatically.

mod common;

use futures::{SinkExt, StreamExt};
use std::fs::File;
use std::io::Write;
use yawc::{OpCode, Options, WebSocket};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    simple_logger::init_with_level(log::Level::Info).expect("Failed to initialize logger");

    // Start server
    let server_handle = tokio::spawn(run_server());

    // Wait for server to start
    tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;

    // Connect to server
    let ws = WebSocket::connect("ws://localhost:9004".parse()?)
        .with_options(Options::default().with_high_compression())
        .await?;
    let mut stream = ws.into_streaming();

    log::info!("Connected to streaming server");

    // Open file for writing
    let mut file = File::create("received_stream.txt")?;
    log::info!("Created output file: received_stream.txt");

    let mut total_bytes = 0;
    let mut fragment_count = 0;

    log::info!("Waiting for fragmented message...");

    // Process fragments as they arrive
    while let Some(frame) = stream.next().await {
        let (opcode, is_fin, payload) = frame.into_parts();

        fragment_count += 1;

        match opcode {
            OpCode::Text | OpCode::Binary | OpCode::Continuation => {
                log::info!(
                    "Received fragment {}: {} bytes (FIN={})",
                    fragment_count,
                    payload.len(),
                    is_fin
                );

                // Write directly to disk without accumulating in memory
                file.write_all(&payload[..])?;
                total_bytes += payload.len();

                if is_fin {
                    log::info!("Message complete");
                    break;
                }
            }
            _ => {}
        }
    }

    file.flush()?;
    log::info!(
        "Streaming complete: {} fragments, {} total bytes written to disk",
        fragment_count,
        total_bytes
    );

    server_handle.abort();

    Ok(())
}

async fn run_server() -> yawc::Result<()> {
    use tokio::net::TcpListener;

    let listener = TcpListener::bind("0.0.0.0:9004").await?;

    common::serve(listener, handle_client).await
}

async fn handle_client(fut: yawc::UpgradeFut) -> yawc::Result<()> {
    let ws = fut.await?;
    let mut stream = ws.into_streaming();

    log::info!("[Server] Ssending fragmented message");

    // Generate large text to send in fragments
    let large_text = common::generate_large_text();
    let fragments = common::fragments(&large_text, 4096);
    log::info!("[Server] Sending {} fragments", fragments.len());

    for frame in fragments {
        stream.send(frame).await?;

        // Simulate network delay
        tokio::time::sleep(tokio::time::Duration::from_millis(50)).await;
    }

    log::info!("[Server] All fragments sent");

    Ok(())
}
