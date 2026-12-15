use bytes::Bytes;
use futures::{SinkExt, StreamExt};
use http_body_util::Empty;
use hyper::{body::Incoming, server::conn::http1, service::service_fn, Request, Response};
use hyper_util::rt::TokioIo;
use std::{
    convert::Infallible,
    net::{IpAddr, Ipv4Addr, SocketAddr},
};
use tokio::net::TcpListener;
use yawc::{OpCode, Options, WebSocket};

#[derive(Clone, Copy)]
enum Protocol {
    Http1,
    #[cfg(feature = "http2")]
    Http2 {
        extended_connect: bool,
    },
}

pub async fn http1() -> SocketAddr {
    http1_at(Ipv4Addr::LOCALHOST.into()).await
}

pub async fn http1_at(ip: IpAddr) -> SocketAddr {
    spawn(ip, Protocol::Http1, Options::default()).await
}

#[cfg(feature = "http2")]
pub async fn http2(options: Options, extended_connect: bool) -> SocketAddr {
    spawn(
        Ipv4Addr::LOCALHOST.into(),
        Protocol::Http2 { extended_connect },
        options,
    )
    .await
}

async fn spawn(ip: IpAddr, protocol: Protocol, options: Options) -> SocketAddr {
    let listener = TcpListener::bind((ip, 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let options = options.clone();
            tokio::spawn(async move {
                let io = TokioIo::new(stream);
                let service = service_fn(move |req| handle(req, options.clone()));
                match protocol {
                    Protocol::Http1 => {
                        let _ = http1::Builder::new()
                            .serve_connection(io, service)
                            .with_upgrades()
                            .await;
                    }
                    #[cfg(feature = "http2")]
                    Protocol::Http2 { extended_connect } => {
                        let mut builder = hyper::server::conn::http2::Builder::new(
                            hyper_util::rt::TokioExecutor::new(),
                        );
                        if extended_connect {
                            builder.enable_connect_protocol();
                        }
                        let _ = builder.serve_connection(io, service).await;
                    }
                }
            });
        }
    });
    addr
}

async fn handle(
    mut req: Request<Incoming>,
    options: Options,
) -> Result<Response<Empty<Bytes>>, Infallible> {
    let (response, fut) = WebSocket::upgrade_with_options(&mut req, options).unwrap();

    tokio::spawn(async move {
        let mut ws = fut.await.unwrap();
        // Keep polling after Close to write the automatic reply.
        while let Some(frame) = ws.next().await {
            if matches!(frame.opcode(), OpCode::Text | OpCode::Binary)
                && ws.send(frame).await.is_err()
            {
                break;
            }
        }
    });

    Ok(response)
}
