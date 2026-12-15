use futures::{SinkExt, StreamExt};
use http_body_util::Empty;
use hyper::body::{Bytes, Incoming};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Request, Response};
use hyper_util::rt::TokioIo;
use smol::net::TcpListener;
use tokio_util::compat::FuturesAsyncReadCompatExt;
use yawc::{OpCode, WebSocket};

async fn handle_websocket(req: Request<Incoming>) -> Result<Response<Empty<Bytes>>, hyper::Error> {
    let (response, upgrade_fut) = match WebSocket::upgrade(req) {
        Ok(result) => result,
        Err(e) => {
            log::error!("WebSocket upgrade failed: {e}");
            return Ok(Response::builder().status(400).body(Empty::new()).unwrap());
        }
    };

    // Spawn a task to handle the WebSocket connection
    smol::spawn(async move {
        match upgrade_fut.await {
            Ok(mut ws) => {
                while let Some(frame) = ws.next().await {
                    if matches!(frame.opcode(), OpCode::Text | OpCode::Binary)
                        && ws.send(frame).await.is_err()
                    {
                        break;
                    }
                }
            }
            Err(e) => {
                log::error!("WebSocket upgrade error: {e}");
            }
        }
    })
    .detach();

    Ok(response)
}

fn main() {
    // Initialize logging
    simple_logger::init_with_level(log::Level::Debug).expect("Failed to initialize logger");

    smol::block_on(async {
        let listener = TcpListener::bind("127.0.0.1:9002")
            .await
            .expect("Failed to bind to address");

        loop {
            let (stream, addr) = match listener.accept().await {
                Ok(result) => result,
                Err(e) => {
                    log::error!("Failed to accept connection: {e}");
                    continue;
                }
            };

            // Spawn a task to handle this connection
            smol::spawn(async move {
                // Adapt the smol stream to tokio's IO traits, then wrap with TokioIo for hyper
                let stream = TokioIo::new(stream.compat());

                if let Err(e) = http1::Builder::new()
                    .serve_connection(stream, service_fn(handle_websocket))
                    .with_upgrades()
                    .await
                {
                    log::error!("Error serving connection from {addr}: {e}");
                }
            })
            .detach();
        }
    });
}
