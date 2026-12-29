//! Tests for wrapping a stream that was handshaked elsewhere.
//!
//! These cover [`WebSocket::from_stream`] and
//! [`WebSocket::from_stream_with_extensions`], which perform no handshake and take the
//! caller's word for the role and negotiated extensions.

// The wasm build compiles integration tests too, and neither this API nor tokio's duplex
// exists there.
#![cfg(not(target_arch = "wasm32"))]

use std::mem::discriminant;

use bytes::BytesMut;
use futures::{SinkExt, StreamExt};
use tokio::io::{duplex, AsyncReadExt, AsyncWriteExt, DuplexStream};
use tokio_util::codec::{Decoder, Encoder};
use yawc::{
    close::CloseCode, codec, frame::OpCode, Frame, Options, Role, WebSocket, WebSocketError,
};

/// Builds a connected client/server pair over an in-memory duplex.
fn pair(options: Options) -> (WebSocket<DuplexStream>, WebSocket<DuplexStream>) {
    let (client_io, server_io) = duplex(1024 * 1024);

    let client = WebSocket::from_stream(client_io, Role::Client, options.clone()).unwrap();
    let server = WebSocket::from_stream(server_io, Role::Server, options).unwrap();

    (client, server)
}

#[tokio::test]
async fn round_trips_in_both_directions() {
    let (mut client, mut server) = pair(Options::default());

    client.send(Frame::text("ping from client")).await.unwrap();
    let frame = server.next().await.unwrap();
    assert_eq!(frame.opcode(), OpCode::Text);
    assert_eq!(frame.payload().as_ref(), b"ping from client");

    server.send(Frame::binary(vec![9, 8, 7])).await.unwrap();
    let frame = client.next().await.unwrap();
    assert_eq!(frame.opcode(), OpCode::Binary);
    assert_eq!(frame.payload().as_ref(), &[9, 8, 7]);
}

#[tokio::test]
async fn role_client_masks_and_role_server_does_not() {
    // Read the raw bytes off the wire rather than through a peer WebSocket, so the mask
    // bit is observed directly. Getting the role wrong is the main way to misuse this
    // API, so it is worth pinning down.
    let (client_io, mut raw) = duplex(1024);
    let mut client = WebSocket::from_stream(client_io, Role::Client, Options::default()).unwrap();
    client.send(Frame::text("hi")).await.unwrap();

    let mut header = [0u8; 2];
    raw.read_exact(&mut header).await.unwrap();
    assert_eq!(header[0], 0x81, "expected FIN + text opcode");
    assert_eq!(header[1] & 0x80, 0x80, "client frames must be masked");
    assert_eq!(header[1] & 0x7f, 2, "payload length");

    let (server_io, mut raw) = duplex(1024);
    let mut server = WebSocket::from_stream(server_io, Role::Server, Options::default()).unwrap();
    server.send(Frame::text("hi")).await.unwrap();

    let mut header = [0u8; 2];
    raw.read_exact(&mut header).await.unwrap();
    assert_eq!(header[0], 0x81);
    assert_eq!(header[1] & 0x80, 0x00, "server frames must not be masked");
}

#[tokio::test]
async fn honors_negotiated_permessage_deflate() {
    let (client_io, server_io) = duplex(1024 * 1024);
    let options = Options::default().with_balanced_compression();

    let mut client = WebSocket::from_stream_with_extensions(
        client_io,
        Role::Client,
        Some("permessage-deflate"),
        options.clone(),
    )
    .unwrap();

    let mut server = WebSocket::from_stream_with_extensions(
        server_io,
        Role::Server,
        Some("permessage-deflate"),
        options,
    )
    .unwrap();

    let payload = "compress me ".repeat(4096);
    client.send(Frame::text(payload.clone())).await.unwrap();

    let frame = server.next().await.unwrap();
    assert_eq!(frame.payload().as_ref(), payload.as_bytes());
}

/// RFC 6455, Section 5.5.1: an endpoint sends no data frames after a Close frame. The
/// automatic reply to the peer's Close counts too.
#[tokio::test]
async fn no_data_or_second_close_follows_a_close_frame() {
    for (options, answers_peer) in [
        (Options::default(), false),
        (Options::default(), true),
        (Options::default().with_max_fragment_size(2), false),
        (Options::default().with_max_fragment_size(2), true),
    ] {
        let (io, mut peer) = duplex(1024);
        let mut server = WebSocket::from_stream(io, Role::Server, options).unwrap();
        if answers_peer {
            peer.write_all(&[0x88, 0x82, 0, 0, 0, 0, 0x03, 0xe8])
                .await
                .unwrap();
            let close = server.next_frame().await.unwrap();
            assert_eq!(close.opcode(), OpCode::Close);
        } else {
            server
                .send(Frame::close(CloseCode::Normal, ""))
                .await
                .unwrap();
        }

        assert!(matches!(
            server.send(Frame::text("late")).await,
            Err(WebSocketError::ConnectionClosed)
        ));
        // No fragment of the message is left to fail the next call.
        server.flush().await.unwrap();
        // Answering the peer's Close by hand stays harmless.
        let _ = server.send(Frame::close(CloseCode::Normal, "")).await;
        server.close().await.unwrap();
        drop(server);

        let mut wire = Vec::new();
        peer.read_to_end(&mut wire).await.unwrap();
        assert_eq!(wire, [0x88, 0x02, 0x03, 0xe8]);
    }
}

#[tokio::test]
async fn compression_stays_off_when_not_negotiated() {
    // Compression is enabled locally but the handshake agreed on nothing, so frames must
    // go out uncompressed. A peer with no inflate context has to be able to read them.
    let (client_io, server_io) = duplex(1024 * 1024);
    let with_compression = Options::default().with_balanced_compression();

    let mut client =
        WebSocket::from_stream(client_io, Role::Client, with_compression.clone()).unwrap();
    let mut server = WebSocket::from_stream(server_io, Role::Server, Options::default()).unwrap();

    let payload = "plain ".repeat(1024);
    client.send(Frame::text(payload.clone())).await.unwrap();

    let frame = server.next().await.unwrap();
    assert_eq!(frame.payload().as_ref(), payload.as_bytes());
}

#[tokio::test]
async fn rejects_extensions_that_were_never_offered() {
    // The peer agreed on permessage-deflate but this side has no compression configured,
    // so there is no way to decode what arrives. Better to fail here than at read time.
    let (io, _peer) = duplex(1024);

    let result = WebSocket::from_stream_with_extensions(
        io,
        Role::Client,
        Some("permessage-deflate"),
        Options::default().without_compression(),
    );

    let err = match result {
        Ok(_) => panic!("expected the unoffered extension to be rejected"),
        Err(err) => err,
    };

    assert!(
        matches!(err, WebSocketError::CompressionNotSupported),
        "unexpected error: {err:?}"
    );
}

#[tokio::test]
async fn ignores_an_unparseable_extensions_header() {
    // Garbage in the header is treated as "nothing negotiated" rather than an error, so a
    // caller passing through an odd header still gets a working connection.
    let (client_io, server_io) = duplex(1024);

    let mut client = WebSocket::from_stream_with_extensions(
        client_io,
        Role::Client,
        Some("!!! not an extension !!!"),
        Options::default(),
    )
    .unwrap();
    let mut server = WebSocket::from_stream(server_io, Role::Server, Options::default()).unwrap();

    client.send(Frame::text("still works")).await.unwrap();
    assert_eq!(
        server.next().await.unwrap().payload().as_ref(),
        b"still works"
    );
}

#[tokio::test]
async fn control_frames_work_over_a_wrapped_stream() {
    let (mut client, mut server) = pair(Options::default());

    client
        .send(Frame::ping(&b"are you there"[..]))
        .await
        .unwrap();

    let frame = server.next().await.unwrap();
    assert_eq!(frame.opcode(), OpCode::Ping);

    // The pong is queued as an obligated send and is only written when the server is
    // polled again, so the server has to be driven alongside the client's read. Awaiting
    // the client alone deadlocks. `biased` polls the server first so the pong is flushed
    // before the client is checked.
    let frame = tokio::select! {
        biased;
        unexpected = server.next() => {
            panic!("server yielded an extra {:?} frame", unexpected.map(|f| f.opcode()))
        }
        frame = client.next() => frame.unwrap(),
    };

    assert_eq!(frame.opcode(), OpCode::Pong);
    assert_eq!(frame.payload().as_ref(), b"are you there");
}

#[tokio::test]
async fn reads_a_frame_written_by_hand() {
    // Nothing in this path came from a yawc peer, which is the point: the stream is
    // opaque and only has to carry well-formed RFC 6455 frames.
    let (server_io, mut raw) = duplex(1024);
    let mut server = WebSocket::from_stream(server_io, Role::Server, Options::default()).unwrap();

    // FIN + text, masked, 5 bytes, mask key 0x01020304, "hello" masked with it.
    let mask = [0x01, 0x02, 0x03, 0x04];
    let mut frame = vec![0x81, 0x85];
    frame.extend_from_slice(&mask);
    frame.extend(b"hello".iter().zip(mask.iter().cycle()).map(|(b, m)| b ^ m));

    raw.write_all(&frame).await.unwrap();

    let received = server.next().await.unwrap();
    assert_eq!(received.opcode(), OpCode::Text);
    assert_eq!(received.payload().as_ref(), b"hello");
}

#[tokio::test]
async fn accepts_bad_gateway_close_code() {
    let (mut client, mut server) = pair(Options::default());
    server
        .send(Frame::close(CloseCode::BadGateway, "Bad Gateway"))
        .await
        .unwrap();

    let close = client.next_frame().await.unwrap();
    assert_eq!(close.opcode(), OpCode::Close);
    assert_eq!(close.close_code(), Some(CloseCode::BadGateway));
    assert_eq!(&close.payload()[..2], 1014u16.to_be_bytes());
}

#[tokio::test]
async fn invalid_close_frames_receive_one_error_reply() {
    struct InvalidClose {
        payload: &'static [u8],
        error: WebSocketError,
        close_code: CloseCode,
    }

    let cases = [
        InvalidClose {
            payload: &[0x03, 0xed],
            error: WebSocketError::InvalidCloseCode,
            close_code: CloseCode::Protocol,
        },
        InvalidClose {
            payload: &[0x03],
            error: WebSocketError::InvalidCloseFrame,
            close_code: CloseCode::Protocol,
        },
        InvalidClose {
            payload: &[0x03, 0xe8, 0xff],
            error: WebSocketError::InvalidUTF8,
            close_code: CloseCode::Invalid,
        },
    ];
    for case in cases {
        for role in [Role::Client, Role::Server] {
            let peer_role = match role {
                Role::Client => Role::Server,
                Role::Server => Role::Client,
            };
            let (io, mut peer) = duplex(4096);
            let mut receiver = WebSocket::from_stream(io, role, Options::default()).unwrap();
            let mut bytes = BytesMut::new();
            let mut close = Frame::close(CloseCode::Normal, "");
            *close.payload_mut() = case.payload.into();
            codec::Encoder::new(peer_role)
                .encode(close, &mut bytes)
                .unwrap();
            peer.write_all(&bytes).await.unwrap();
            let error = match receiver.next_frame().await {
                Err(error) => error,
                Ok(_) => panic!("an invalid close frame must be rejected"),
            };
            assert_eq!(discriminant(&error), discriminant(&case.error));
            assert!(matches!(
                receiver.next_frame().await,
                Err(WebSocketError::ConnectionClosed)
            ));

            bytes.clear();
            bytes.reserve(4096);
            peer.read_buf(&mut bytes).await.unwrap();
            let mut decoder = codec::Decoder::new(peer_role, 4096);
            let reply = decoder.decode(&mut bytes).unwrap().unwrap();
            assert_eq!(reply.opcode(), OpCode::Close);
            assert_eq!(reply.close_code(), Some(case.close_code));
            assert!(decoder.decode(&mut bytes).unwrap().is_none());
            assert!(bytes.is_empty());
        }
    }
}

#[tokio::test]
async fn auto_fragmentation_rejects_non_final_control_frames() {
    let (mut client, _peer) = pair(Options::default().with_max_fragment_size(1));
    for frame in [
        Frame::ping("ab"),
        Frame::pong("ab"),
        Frame::close(CloseCode::Normal, ""),
    ] {
        assert!(matches!(
            client.send(frame.with_fin(false)).await,
            Err(WebSocketError::InvalidFragment)
        ));
    }
}

#[tokio::test]
async fn closing_never_writes_queued_fragments_after_a_close_reply() {
    for flush_reply in [false, true] {
        let (io, mut peer) = duplex(1024);
        let options = Options::default().with_max_fragment_size(1);
        let mut server = WebSocket::from_stream(io, Role::Server, options).unwrap();
        server.feed(Frame::binary("ab")).await.unwrap();
        peer.write_all(b"\x88\x82\0\0\0\0\x03\xe9").await.unwrap();
        assert_eq!(server.next_frame().await.unwrap().opcode(), OpCode::Close);
        if flush_reply {
            assert!(matches!(
                server.next_frame().await,
                Err(WebSocketError::ConnectionClosed)
            ));
        }
        server.close().await.unwrap();
        let mut bytes = Vec::new();
        peer.read_to_end(&mut bytes).await.unwrap();
        assert_eq!(bytes, b"\x88\x02\x03\xe9");
    }
}

/// A write error on a fragment left in the queue does not stop the close, as with a write
/// error on the Close frame.
#[tokio::test]
async fn closing_succeeds_when_queued_fragments_cannot_be_written() {
    let (io, peer) = duplex(64);
    let options = Options::default()
        .with_max_fragment_size(16)
        .with_backpressure_boundary(16);
    let mut client = WebSocket::from_stream(io, Role::Client, options).unwrap();
    client.feed(Frame::binary(vec![0; 1024])).await.unwrap();
    drop(peer);
    client.close().await.unwrap();
    client.close().await.unwrap();
}

#[tokio::test]
async fn automatic_fragments_keep_the_mask_and_only_the_last_finishes() {
    let (io, mut peer) = duplex(128);
    let options = Options::default().with_max_fragment_size(2);
    let mut client = WebSocket::from_stream(io, Role::Client, options).unwrap();
    client
        .send(Frame::text("abcdef").with_mask([1, 2, 3, 4]))
        .await
        .unwrap();
    drop(client);
    let mut wire = Vec::new();
    peer.read_to_end(&mut wire).await.unwrap();
    assert_eq!(
        wire,
        [
            0x01,
            0x82,
            1,
            2,
            3,
            4,
            b'a' ^ 1,
            b'b' ^ 2,
            0x00,
            0x82,
            1,
            2,
            3,
            4,
            b'c' ^ 1,
            b'd' ^ 2,
            0x80,
            0x82,
            1,
            2,
            3,
            4,
            b'e' ^ 1,
            b'f' ^ 2,
        ]
    );
}
