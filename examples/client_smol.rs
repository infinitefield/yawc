/// Example WebSocket client that connects to Bybit's public trade stream
use std::{sync::Arc, time::Duration};

use futures::{SinkExt, StreamExt};
use futures_rustls::TlsConnector;
use rustls_pki_types::ServerName;
use smol::{net::TcpStream, Timer};
use tokio_util::compat::FuturesAsyncReadCompatExt;
use url::Url;
use yawc::{Frame, OpCode, Options, WebSocket};

async fn connect(
    url: Url,
) -> anyhow::Result<impl futures::Stream<Item = Frame> + futures::Sink<Frame>> {
    let mut root_store = rustls::RootCertStore::empty();
    for cert in rustls_native_certs::load_native_certs().unwrap() {
        root_store.add(cert)?;
    }

    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()?
        .with_root_certificates(root_store)
        .with_no_client_auth();
    let connector = TlsConnector::from(Arc::new(config));
    let host = url.host_str().ok_or(anyhow::anyhow!("no host!!!"))?;
    let stream = TcpStream::connect(format!("{host}:443")).await?;
    let domain = ServerName::try_from(host)?.to_owned();
    let tls_stream = connector.connect(domain, stream).await?;

    let ws = WebSocket::handshake(
        url,
        tls_stream.compat(),
        Options::default().with_balanced_compression(),
    )
    .await?;

    Ok(ws)
}

fn main() {
    // Initialize logging
    simple_logger::init_with_level(log::Level::Debug).expect("log");

    smol::block_on(async move {
        // Connect to the WebSocket server with fast compression enabled
        let mut client = connect("wss://stream.bybit.com/v5/public/linear".parse().unwrap())
            .await
            .expect("connection");

        // JSON-formatted subscription request
        let text = r#"{
            "req_id": "1",
            "op": "subscribe",
            "args": [
                "publicTrade.BTCUSDT"
            ]
        }"#;

        // Send subscription request
        let _ = client.send(Frame::text(text)).await;

        // Set up an interval to send pings every 3 seconds
        let mut timer = Timer::interval(Duration::from_secs(3));

        loop {
            tokio::select! {
                // Send a ping on each tick
                _ = timer.next() => {
                    log::debug!("Tick");
                    let _ = client.send(Frame::ping("idk")).await;
                }
                // Handle incoming frames
                frame = client.next() => {
                    let Some(frame) = frame else {
                        log::debug!("Disconnected");
                        break;
                    };

                    let (opcode, _is_fin, body) = frame.into_parts();
                    match opcode {
                        OpCode::Text => {
                            let text = std::str::from_utf8(&body).expect("utf8");
                            log::info!("{text}");
                            let _: serde_json::Value = serde_json::from_str(text).expect("serde");
                        }
                        OpCode::Pong => {
                            let data = std::str::from_utf8(&body).unwrap();
                            log::debug!("Pong: {data}");
                        }
                        _ => {}
                    }
                }
            }
        }
    });
}
