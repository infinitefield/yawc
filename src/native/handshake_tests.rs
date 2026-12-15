use std::mem::discriminant;

use hyper::{header, Response, StatusCode};

use super::{HttpRequest, Negotiation, Options, WebSocket};
use crate::{Result, WebSocketError};
use tokio::io::DuplexStream;

const KEY: &str = "dGhlIHNhbXBsZSBub25jZQ==";
const ACCEPT: &str = "s3pPLMBiTxaQ9kYGzzhZRbK+xOo=";

fn upgrade() -> Response<&'static str> {
    Response::builder()
        .status(StatusCode::SWITCHING_PROTOCOLS)
        .header(header::UPGRADE, "WeBsOcKeT")
        .header(header::CONNECTION, "uPgRaDe")
        .header(header::SEC_WEBSOCKET_ACCEPT, ACCEPT)
        .body("")
        .unwrap()
}

fn verify_clients(response: Response<&'static str>, options: Options) -> Vec<Result<Negotiation>> {
    let results = vec![super::verify(&response, KEY, options.clone())];
    #[cfg(feature = "reqwest")]
    let results = {
        let mut results = results;
        let response = reqwest::Response::from(response);
        results.push(super::verify_upgrade(
            response.status(),
            response.headers(),
            KEY,
            &options,
        ));
        results
    };
    results
}

#[test]
fn both_clients_accept_case_insensitive_upgrade_headers() {
    for result in verify_clients(upgrade(), Options::default()) {
        assert!(result.is_ok());
    }
}

#[test]
fn both_clients_accept_connection_token_lists() {
    for lines in [
        &["keep-alive, Upgrade"][..],
        &["keep-alive", "\tUpGrAdE "][..],
    ] {
        let mut response = upgrade();
        response.headers_mut().remove(header::CONNECTION);
        for value in lines {
            response
                .headers_mut()
                .append(header::CONNECTION, value.parse().unwrap());
        }
        for result in verify_clients(response, Options::default()) {
            assert!(result.is_ok());
        }
    }
}

#[test]
fn both_clients_reject_missing_and_invalid_headers() {
    for (name, expected) in [
        (header::UPGRADE, WebSocketError::InvalidUpgradeHeader),
        (header::CONNECTION, WebSocketError::InvalidConnectionHeader),
        (
            header::SEC_WEBSOCKET_ACCEPT,
            WebSocketError::InvalidUpgradeHeader,
        ),
    ] {
        for value in [None, Some(""), Some("invalid")] {
            let mut response = upgrade();
            match value {
                Some(value) => response
                    .headers_mut()
                    .insert(name.clone(), value.parse().unwrap()),
                None => response.headers_mut().remove(&name),
            };
            for result in verify_clients(response, Options::default()) {
                let Err(err) = result else {
                    panic!("invalid headers must fail the handshake");
                };
                assert_eq!(
                    discriminant(&err),
                    discriminant(&expected),
                    "{name}: {value:?}"
                );
            }
        }
    }
}

#[test]
fn both_clients_reject_an_unsuccessful_status_before_checking_headers() {
    let response = Response::builder()
        .status(StatusCode::BAD_REQUEST)
        .body("")
        .unwrap();
    for result in verify_clients(response, Options::default()) {
        assert!(matches!(
            result,
            Err(WebSocketError::InvalidStatusCode(400))
        ));
    }
}

#[test]
fn both_clients_negotiate_compression_and_reject_unoffered_extensions() {
    for offered in [false, true] {
        let mut response = upgrade();
        response.headers_mut().insert(
            header::SEC_WEBSOCKET_EXTENSIONS,
            "permessage-deflate".parse().unwrap(),
        );
        let options = if offered {
            Options::default().with_balanced_compression()
        } else {
            Options::default().without_compression()
        };
        for result in verify_clients(response, options) {
            if offered {
                assert!(result.unwrap().compression.is_some());
            } else {
                assert!(matches!(
                    result,
                    Err(WebSocketError::CompressionNotSupported)
                ));
            }
        }
    }
}

#[test]
fn hyper_preserves_redirect_details() {
    let response = Response::builder()
        .status(StatusCode::FOUND)
        .header(header::LOCATION, "/next")
        .body("")
        .unwrap();
    assert!(matches!(
        super::verify(&response, KEY, Options::default()),
        Err(WebSocketError::Redirected { status_code: 302, location }) if location == "/next"
    ));
    #[cfg(feature = "reqwest")]
    {
        let response = reqwest::Response::from(response);
        assert!(matches!(
            super::verify_upgrade(
                response.status(),
                response.headers(),
                KEY,
                &Options::default()
            ),
            Err(WebSocketError::InvalidStatusCode(302))
        ));
    }
}

/// Key/accept pair from RFC 6455 1.3.
const RFC_KEY: &str = "dGhlIHNhbXBsZSBub25jZQ==";
const RFC_ACCEPT: &str = "s3pPLMBiTxaQ9kYGzzhZRbK+xOo=";

#[test]
fn accept_matching_the_key_is_verified() {
    super::verify_accept(Some(RFC_ACCEPT.as_bytes()), RFC_KEY).expect("rfc vector");
}

#[test]
fn accept_is_rejected_when_wrong_or_absent() {
    // hash of a different key: what a 101 replayed from elsewhere looks like
    let other = super::sec_websocket_protocol(b"AAAAAAAAAAAAAAAAAAAAAA==");
    assert!(super::verify_accept(Some(other.as_bytes()), RFC_KEY).is_err());

    // right length, wrong bytes
    assert!(super::verify_accept(Some(&[b'x'; 28]), RFC_KEY).is_err());
    // header omitted entirely
    assert!(super::verify_accept(None, RFC_KEY).is_err());
    // empty value
    assert!(super::verify_accept(Some(b""), RFC_KEY).is_err());
}

#[test]
fn generated_keys_round_trip_through_the_accept_hash() {
    for _ in 0..16 {
        let key = super::generate_key();
        let accept = super::sec_websocket_protocol(key.as_bytes());
        super::verify_accept(Some(accept.as_bytes()), &key).expect("round trip");
        // and the same accept must not validate a different key
        assert!(super::verify_accept(Some(accept.as_bytes()), RFC_KEY).is_err());
    }
}

/// Checks a response whose `Connection` header lines are `lines`.
fn lists_upgrade(lines: &[&'static str]) -> bool {
    let mut headers = hyper::HeaderMap::new();
    for &line in lines {
        headers.append(
            hyper::header::CONNECTION,
            hyper::header::HeaderValue::from_static(line),
        );
    }
    super::connection_lists_upgrade(&headers)
}

#[test]
fn connection_may_list_upgrade_among_other_options() {
    assert!(lists_upgrade(&["Upgrade"]));
    // tokens compare case-insensitively
    assert!(lists_upgrade(&["upgrade"]));
    // other options before or after it, with or without spaces
    assert!(lists_upgrade(&["keep-alive, Upgrade"]));
    assert!(lists_upgrade(&["Upgrade,Keep-Alive"]));
    // tabs, and empty elements, which a recipient skips (RFC 7230, Section 7)
    assert!(lists_upgrade(&[",\tUpgrade ,"]));
    // the list split across header lines
    assert!(lists_upgrade(&["keep-alive", "Upgrade"]));
}

#[test]
fn connection_without_upgrade_is_rejected() {
    // header omitted entirely
    assert!(!lists_upgrade(&[]));
    // empty value
    assert!(!lists_upgrade(&[""]));
    assert!(!lists_upgrade(&["keep-alive"]));
    assert!(!lists_upgrade(&["keep-alive", "close"]));
    // a different option that starts with the word
    assert!(!lists_upgrade(&["upgraded"]));
}

/// A server must not be able to switch compression on for a client that never
/// offered it. This reached an unwrap and panicked the client task before the
/// negotiation was resolved in one place.
///
/// RFC 6455, Section 4.1: a client must fail the connection when the response
/// indicates an extension that was not present in its handshake.
/// Answers one opening handshake with a `101` carrying `headers` beside the upgrade
/// and accept headers, then holds the connection open. Returns the client's end.
fn serve_upgrade(headers: &'static str) -> DuplexStream {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let (client_io, mut peer) = tokio::io::duplex(4096);
    tokio::spawn(async move {
        let mut request = Vec::new();
        let mut byte = [0u8; 1];
        while !request.ends_with(b"\r\n\r\n") {
            match peer.read(&mut byte).await {
                Ok(0) | Err(_) => return,
                Ok(_) => request.push(byte[0]),
            }
        }

        let request = String::from_utf8_lossy(&request);
        let key = request
            .lines()
            .find_map(|line| line.strip_prefix("sec-websocket-key: "))
            .expect("client sent a key");
        let accept = super::sec_websocket_protocol(key.as_bytes());

        let handshake = format!(
            "HTTP/1.1 101 Switching Protocols\r\n\
             upgrade: websocket\r\n\
             sec-websocket-accept: {accept}\r\n\
             {headers}\
             \r\n"
        );
        let _ = peer.write_all(handshake.as_bytes()).await;
        // Hold the connection open so the outcome comes from the handshake alone.
        std::future::pending::<()>().await;
    });

    client_io
}

#[tokio::test]
async fn test_unoffered_compression_fails_handshake() {
    let client_io = serve_upgrade(
        "connection: upgrade\r\n\
         sec-websocket-extensions: permessage-deflate\r\n",
    );

    // Compression is not enabled on this side.
    let options = Options::default();
    assert!(options.compression.is_none());

    let result =
        WebSocket::handshake("ws://localhost/".parse().expect("url"), client_io, options).await;

    assert!(
        matches!(result, Err(WebSocketError::CompressionNotSupported)),
        "expected the handshake to fail, got a different outcome"
    );
}

/// RFC 6455, Section 4.1 asks only that the response's `Connection` header contain the
/// `Upgrade` token, so a server or proxy may list other options beside it.
#[tokio::test]
async fn test_connection_header_listing_other_options_completes_handshake() {
    WebSocket::handshake(
        "ws://localhost/".parse().expect("url"),
        serve_upgrade("connection: keep-alive, Upgrade\r\n"),
        Options::default(),
    )
    .await
    .expect("handshake");
}

#[tokio::test]
async fn explicit_host_allows_a_url_with_only_a_path() {
    WebSocket::handshake_with_request(
        "file:///chat".parse().unwrap(),
        serve_upgrade("connection: upgrade\r\n"),
        Options::default(),
        HttpRequest::builder().header("host", "example.com"),
    )
    .await
    .expect("caller supplied the Host header");
}

/// An invalid header on the caller's request builder is an error, not a panic.
#[tokio::test]
async fn invalid_request_header_is_an_error() {
    let (client_io, _peer) = tokio::io::duplex(64);
    let result = WebSocket::handshake_with_request(
        "ws://localhost/".parse().unwrap(),
        client_io,
        Options::default(),
        HttpRequest::builder().header("x-bad", "a\nb"),
    )
    .await;
    assert!(matches!(result, Err(WebSocketError::HttpBuildError(_))));
}

/// A URL with no host is an error, not a panic.
#[tokio::test]
async fn url_without_host_is_an_error() {
    let (client_io, _peer) = tokio::io::duplex(64);
    let result = WebSocket::handshake(
        "mailto:someone".parse().unwrap(),
        client_io,
        Options::default(),
    )
    .await;
    assert!(matches!(
        result,
        Err(WebSocketError::UrlParseError(url::ParseError::EmptyHost))
    ));
}
