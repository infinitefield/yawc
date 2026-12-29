#![cfg(all(not(target_arch = "wasm32"), feature = "tls"))]

//! Many connections echo pipelined messages over TLS on several threads, and every
//! message arrives as it was sent, including those the application still holds.

use std::{convert::Infallible, net::SocketAddr, sync::Arc, time::Duration};

use futures::{future::try_join_all, SinkExt, StreamExt};
use hyper::{body::Incoming, server::conn::http1, service::service_fn, Request};
use hyper_util::rt::TokioIo;
use rustls::{crypto::aws_lc_rs, ClientConfig, RootCertStore, ServerConfig};
use rustls_pki_types::PrivatePkcs8KeyDer;
use tokio::net::TcpListener;
use tokio_rustls::{TlsAcceptor, TlsConnector};
use yawc::{CompressionLevel, Frame, OpCode, Options, WebSocket};

const CLIENTS: usize = 32;
const BATCHES: usize = 3;
const WINDOW: usize = 16;
/// Around the frame header forms, the buffer capacities and the TLS record size.
const SIZES: [usize; 9] = [0, 20, 125, 126, 1024, 8 * 1024, 16 * 1024, 65_536, 200_000];

/// Bytes that differ between connections and messages, and partly compress.
fn payload(client: usize, message: usize) -> Vec<u8> {
    let mut state = (client * 1_000_003 + message) as u32 | 1;
    (0..SIZES[(client + message) % SIZES.len()])
        .map(|index| {
            if index % 3 == 0 {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
            }
            state as u8
        })
        .collect()
}

fn tls(name: &str) -> (TlsAcceptor, TlsConnector) {
    let provider = Arc::new(aws_lc_rs::default_provider());
    let identity = rcgen::generate_simple_self_signed([name.to_owned()]).unwrap();
    let cert = identity.cert.der().clone();
    let key = PrivatePkcs8KeyDer::from(identity.signing_key.serialize_der());

    let server = ServerConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![cert.clone()], key.into())
        .unwrap();
    let mut roots = RootCertStore::empty();
    roots.add(cert).unwrap();
    let client = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    (Arc::new(server).into(), Arc::new(client).into())
}

async fn serve(listener: TcpListener, acceptor: TlsAcceptor, options: Options) {
    loop {
        let (tcp, _) = listener.accept().await.unwrap();
        let (acceptor, options) = (acceptor.clone(), options.clone());
        tokio::spawn(async move {
            // Something else on the machine may connect without TLS.
            let Ok(stream) = acceptor.accept(tcp).await else {
                return;
            };
            let service = service_fn(move |mut request: Request<Incoming>| {
                let (response, upgrade) =
                    WebSocket::upgrade_with_options(&mut request, options.clone()).unwrap();
                tokio::spawn(async move {
                    let mut socket = upgrade.await.unwrap();
                    while let Some(frame) = socket.next().await {
                        if frame.opcode() == OpCode::Binary && socket.send(frame).await.is_err() {
                            break;
                        }
                    }
                });
                async { Ok::<_, Infallible>(response) }
            });
            let _ = http1::Builder::new()
                .serve_connection(TokioIo::new(stream), service)
                .with_upgrades()
                .await;
        });
    }
}

async fn client(id: usize, address: SocketAddr, connector: TlsConnector, options: Options) {
    let socket = WebSocket::connect("wss://example.com/".parse().unwrap())
        .with_tcp_address(address)
        .with_connector(connector)
        .with_options(options)
        .await
        .expect("connect");
    let (mut sender, mut receiver) = socket.split();
    let mut held = Vec::new();
    for batch in 0..BATCHES {
        let messages = batch * WINDOW..(batch + 1) * WINDOW;
        let send = async {
            for message in messages.clone() {
                let frame = Frame::binary(payload(id, message));
                sender.feed(frame).await.expect("send");
            }
            sender.flush().await.expect("flush");
        };
        let receive = async {
            for message in messages.clone() {
                let frame = receiver.next().await.expect("reply");
                assert!(
                    frame.payload()[..] == payload(id, message),
                    "client {id} got the wrong message {message}"
                );
                if message % 5 == 0 {
                    held.push((message, frame));
                }
            }
        };
        tokio::join!(send, receive);
    }
    for (message, frame) in held {
        assert!(
            frame.payload()[..] == payload(id, message),
            "client {id} message {message} changed while held"
        );
    }
}

async fn echo(options: Options) {
    let (acceptor, connector) = tls("example.com");
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(serve(listener, acceptor, options.clone()));
    let clients = (0..CLIENTS)
        .map(|id| tokio::spawn(client(id, address, connector.clone(), options.clone())));
    tokio::time::timeout(Duration::from_secs(120), try_join_all(clients))
        .await
        .expect("the echo stalled")
        .expect("client");
    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn echoes_plain_messages() {
    echo(Options::default().without_compression()).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn echoes_plain_messages_with_large_buffers() {
    let options = Options::default()
        .without_compression()
        .with_read_buffer_capacity(128 * 1024)
        .with_backpressure_boundary(64 * 1024);
    echo(options).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn echoes_compressed_messages() {
    echo(Options::default().with_compression_level(CompressionLevel::fast())).await;
}

#[tokio::test]
async fn connects_to_ip_address_urls() {
    // An IPv6 address is in brackets in the URL.
    for (name, host) in [("127.0.0.1", "127.0.0.1"), ("::1", "[::1]")] {
        let (acceptor, connector) = tls(name);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(serve(listener, acceptor, Options::default()));

        // Dial the IPv4 listener for both, since not every machine has IPv6.
        let mut socket = WebSocket::connect(format!("wss://{host}/").parse().unwrap())
            .with_tcp_address(address)
            .with_connector(connector)
            .await
            .unwrap_or_else(|err| panic!("{host}: {err}"));
        socket.send(Frame::binary("hello")).await.unwrap();
        assert_eq!(socket.next_frame().await.unwrap().payload(), "hello");
        server.abort();
    }
}
