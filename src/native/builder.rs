//! WebSocket connection builder.

use std::{
    future::Future,
    io,
    net::{IpAddr, SocketAddr},
    pin::Pin,
    task::{Context, Poll},
};

use futures_util::{future::BoxFuture, FutureExt};
use tokio::net::TcpStream;
#[cfg(feature = "tls")]
use tokio_rustls::{rustls::pki_types::ServerName, TlsConnector};
use url::{Host, Url};
#[cfg(feature = "http2")]
use {
    super::{handshake::http1_upgrade, http2, HttpStream, HttpWebSocket, Role},
    bytes::Bytes,
    hyper_util::rt::TokioIo,
};
#[cfg(any(feature = "rustls-ring", feature = "rustls-aws-lc-rs"))]
use {std::sync::Arc, tokio_rustls::rustls};

use super::{
    tcp::connect_tcp, HttpRequest, HttpRequestBuilder, Options, Proxy, TcpWebSocket, WebSocket,
};
use crate::{stream::MaybeTlsStream, Result, WebSocketError};

/// Builder for establishing WebSocket connections with customizable options.
///
/// The `WebSocketBuilder` uses a builder pattern to configure a WebSocket connection
/// before establishing it. This allows for flexible configuration of TLS settings,
/// connection options, and HTTP request customization.
///
/// # Example
/// ```no_run
/// use yawc::{WebSocket, Options};
///
/// async fn connect_example() -> yawc::Result<()> {
///     let ws = WebSocket::connect("ws://example.com/socket".parse()?)
///         .with_options(Options::default().with_utf8())
///         .await?;
///
///     // Use the WebSocket
///     Ok(())
/// }
/// ```
/// The `S` parameter is the stream the finished connection runs on, and it defaults to
/// the plain or TLS socket that [`WebSocket::connect`] produces, so `WebSocketBuilder`
/// keeps meaning what it always did.
///
/// Only [`http_version`](Self::http_version) changes it, to
/// [`HttpStream`](super::HttpStream): an HTTP/2 WebSocket lives on one stream of a
/// multiplexed connection, so there is no socket to hand back. The builder methods are
/// shared, and only the `Future` impls differ.
pub struct WebSocketBuilder<S = MaybeTlsStream<TcpStream>> {
    opts: Option<WsBuilderOpts>,
    future: Option<BoxFuture<'static, Result<WebSocket<S>>>>,
}

/// Internal options structure for WebSocketBuilder.
///
/// Holds all the configuration options needed to establish a WebSocket connection,
/// including the target URL, TLS connector, connection options, and HTTP request builder.
struct WsBuilderOpts {
    url: Url,
    tcp_address: Option<SocketAddr>,
    local_address: Option<IpAddr>,
    #[cfg(feature = "tls")]
    connector: Option<TlsConnector>,
    proxy: Option<Proxy>,
    establish_options: Options,
    http_builder: HttpRequestBuilder,
    #[cfg(feature = "http2")]
    version: HttpVersion,
}

impl<S> WebSocketBuilder<S> {
    /// Changes the options. Once the builder has been polled the connection is under way
    /// with the options it had, and later changes are ignored.
    fn set(mut self, change: impl FnOnce(&mut WsBuilderOpts)) -> Self {
        if let Some(opts) = &mut self.opts {
            change(opts);
        }
        self
    }

    /// Starts the connection on the first poll, then drives it.
    fn poll_with<F>(
        &mut self,
        cx: &mut Context<'_>,
        connect: impl FnOnce(WsBuilderOpts) -> F,
    ) -> Poll<Result<WebSocket<S>>>
    where
        F: Future<Output = Result<WebSocket<S>>> + Send + 'static,
    {
        if let Some(opts) = self.opts.take() {
            self.future = Some(Box::pin(connect(opts)));
        }

        match &mut self.future {
            Some(future) => future.poll_unpin(cx),
            // Only a builder whose HTTP version changed after its first poll has neither.
            None => Poll::Ready(Err(io::Error::other(
                "the HTTP version changed after the connection started",
            )
            .into())),
        }
    }

    /// Creates a new WebSocketBuilder with the specified URL.
    ///
    /// Initializes a builder with default settings that can be customized
    /// before establishing the connection.
    ///
    /// # Parameters
    /// - `url`: The WebSocket URL to connect to (ws:// or wss://)
    fn new(url: Url) -> Self {
        Self {
            opts: Some(WsBuilderOpts {
                url,
                tcp_address: None,
                local_address: None,
                #[cfg(feature = "tls")]
                connector: None,
                proxy: None,
                establish_options: Options::default(),
                http_builder: HttpRequest::builder(),
                #[cfg(feature = "http2")]
                version: HttpVersion::Http1,
            }),
            future: None,
        }
    }

    /// Sets a custom TLS connector for secure WebSocket connections.
    ///
    /// This allows for customized TLS settings when connecting to wss:// URLs,
    /// such as custom certificate validation, client certificates, or specific
    /// cipher suites.
    /// With defaults disabled, enable `tls` to use this method. A custom connector
    /// does not require either of yawc's `rustls-*` provider features.
    ///
    /// # Parameters
    /// - `connector`: The TLS connector to use for secure connections
    ///
    /// # Returns
    /// The builder for method chaining
    #[cfg(feature = "tls")]
    #[cfg_attr(docsrs, doc(cfg(feature = "tls")))]
    pub fn with_connector(self, connector: TlsConnector) -> Self {
        self.set(|opts| opts.connector = Some(connector))
    }

    /// Sets a custom TCP address for the WebSocket connection.
    ///
    /// This allows connecting to a specific IP address or alternate hostname
    /// rather than resolving the hostname from the URL. This is useful for
    /// testing, connecting through proxies, or when DNS resolution should
    /// be handled differently.
    ///
    /// # Parameters
    /// - `address`: The socket address to connect to
    ///
    /// # Returns
    /// The builder for method chaining
    pub fn with_tcp_address(self, address: SocketAddr) -> Self {
        self.set(|opts| opts.tcp_address = Some(address))
    }

    /// Binds the TCP socket to a local address before connecting.
    ///
    /// Only resolved target addresses of the same kind, IPv4 or IPv6, as the local address
    /// are tried; a socket bound to one kind cannot reach the other. With
    /// [`with_proxy`](Self::with_proxy), the connection to the proxy is bound instead.
    ///
    /// # Parameters
    /// - `address`: The local IP address to bind to; the port is chosen by the OS
    ///
    /// # Returns
    /// The builder for method chaining
    pub fn with_local_address(self, address: IpAddr) -> Self {
        self.set(|opts| opts.local_address = Some(address))
    }

    /// Dials through a SOCKS5 proxy instead of connecting to the host directly.
    ///
    /// The proxy is asked to open a tunnel to the URL's host, and everything above that
    /// runs through the tunnel unchanged, so a `wss://` connection still negotiates TLS
    /// end to end and the proxy sees only ciphertext.
    ///
    /// # Parameters
    /// - `proxy`: The proxy to dial through, from [`Proxy::socks5`]
    ///
    /// # Returns
    /// The builder for method chaining
    ///
    /// # Example
    /// ```no_run
    /// use yawc::{Proxy, WebSocket};
    ///
    /// async fn connect() -> yawc::Result<()> {
    ///     let ws = WebSocket::connect("wss://example.com/socket".parse()?)
    ///         .with_proxy(Proxy::socks5("socks5h://127.0.0.1:1080".parse()?)?)
    ///         .await?;
    ///
    ///     // Use WebSocket...
    ///     Ok(())
    /// }
    /// ```
    pub fn with_proxy(self, proxy: Proxy) -> Self {
        self.set(|opts| opts.proxy = Some(proxy))
    }

    /// Sets WebSocket connection options.
    ///
    /// Configures settings like compression, maximum payload size, and UTF-8 validation
    /// for the WebSocket connection.
    ///
    /// # Parameters
    /// - `options`: Configuration options for the WebSocket connection
    ///
    /// # Returns
    /// The builder for method chaining
    pub fn with_options(self, options: Options) -> Self {
        self.set(|opts| opts.establish_options = options)
    }

    /// Sets a custom HTTP request builder for the WebSocket handshake.
    ///
    /// Allows customization of the initial HTTP upgrade request, enabling addition
    /// of headers, cookies, or other request properties needed for the connection.
    ///
    /// # Parameters
    /// - `builder`: A custom HTTP request builder for the handshake
    ///
    /// # Returns
    /// The builder for method chaining
    ///
    /// # Example
    /// ```no_run
    /// use yawc::WebSocket;
    ///
    /// async fn connect() -> yawc::Result<()> {
    ///     let ws = WebSocket::connect("wss://example.com/socket".parse()?)
    ///         .with_request(
    ///             yawc::HttpRequestBuilder::new()
    ///                 .header("Host", "custom-host.example.com")
    ///         )
    ///         .await?;
    ///
    ///     // Use WebSocket...
    ///     Ok(())
    /// }
    /// ```
    pub fn with_request(self, builder: HttpRequestBuilder) -> Self {
        self.set(|opts| opts.http_builder = builder)
    }
}

#[cfg(feature = "http2")]
impl WebSocketBuilder {
    /// Selects the HTTP version used for the handshake.
    ///
    /// Reaching for this switches the connection to the RFC 8441 machinery and changes
    /// what the builder resolves to: [`HttpWebSocket`](super::HttpWebSocket) instead of
    /// [`TcpWebSocket`](super::TcpWebSocket). An HTTP/2 WebSocket lives on one stream of
    /// a multiplexed connection, so there is no underlying socket to hand back.
    ///
    /// Leaving this alone keeps the HTTP/1.1 handshake and the existing return type,
    /// which is what almost every peer wants: RFC 8441 support is rare enough that
    /// HTTP/2 is worth asking for only when the server is known to implement it.
    ///
    /// Every other builder method is available before or after this call.
    ///
    /// # Example
    ///
    /// ```no_run
    /// use yawc::{HttpVersion, WebSocket};
    ///
    /// # async fn example() -> yawc::Result<()> {
    /// let ws = WebSocket::connect("wss://example.com/chat".parse()?)
    ///     .http_version(HttpVersion::Http2)
    ///     .await?;
    /// # Ok(())
    /// # }
    /// ```
    #[cfg_attr(docsrs, doc(cfg(feature = "http2")))]
    pub fn http_version(self, version: HttpVersion) -> WebSocketBuilder<super::HttpStream> {
        let this = self.set(|opts| opts.version = version);

        WebSocketBuilder {
            opts: this.opts,
            future: None,
        }
    }
}

/// The HTTP version used to carry a WebSocket connection.
///
/// HTTP/1.1 uses the RFC 6455 `Upgrade` handshake. HTTP/2 uses the RFC 8441 extended
/// CONNECT handshake, which puts the connection on a single stream of a multiplexed
/// HTTP/2 connection.
#[cfg(feature = "http2")]
#[cfg_attr(docsrs, doc(cfg(feature = "http2")))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum HttpVersion {
    /// Always use the HTTP/1.1 `Upgrade` handshake.
    #[default]
    Http1,

    /// Use the HTTP/2 extended CONNECT handshake.
    ///
    /// Over `wss://` this offers only the `h2` ALPN protocol, so a server that cannot
    /// speak HTTP/2 fails the TLS handshake rather than silently falling back. Over
    /// `ws://` it assumes HTTP/2 prior knowledge, which only works against a server
    /// configured to expect it.
    ///
    /// This is an explicit choice because RFC 8441 support is rare: negotiating `h2` only
    /// means the peer speaks HTTP/2, and most deployments serve `h2` for ordinary
    /// requests while accepting WebSockets over HTTP/1.1 only. Against such a peer this
    /// fails rather than downgrading, so use it when the server is known to implement
    /// RFC 8441. Everything else should stay on the default HTTP/1.1 handshake.
    ///
    /// # Trying HTTP/2 first
    ///
    /// There is no built-in negotiation, because ALPN cannot answer whether the peer
    /// implements RFC 8441 and guessing wrong costs a wasted connection. A caller who
    /// wants to try anyway can ask for it and fall back:
    ///
    /// ```no_run
    /// use yawc::{HttpVersion, WebSocket};
    ///
    /// # async fn example(url: url::Url) -> yawc::Result<()> {
    /// let ws = match WebSocket::connect(url.clone())
    ///     .http_version(HttpVersion::Http2)
    ///     .await
    /// {
    ///     Ok(ws) => ws,
    ///     // The peer answered, but not with a WebSocket. Nothing on this connection is
    ///     // salvageable, and ALPN has already committed it to HTTP/2, so the retry has
    ///     // to dial again.
    ///     Err(err) if err.is_handshake_error() => {
    ///         WebSocket::connect(url)
    ///             .http_version(HttpVersion::Http1)
    ///             .await?
    ///     }
    ///     Err(err) => return Err(err),
    /// };
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// Written out this way the cost is visible: against a peer without RFC 8441, which
    /// is most of them, every connection pays a full TCP and TLS handshake before the
    /// one that works. Worth it when the peer is genuinely unknown, not when it is not.
    Http2,
}

#[cfg(feature = "http2")]
impl Future for WebSocketBuilder<super::HttpStream> {
    type Output = Result<super::HttpWebSocket>;

    /// Polls the future to establish the WebSocket connection.
    ///
    /// Mirrors the default builder's poll, but resolves to an
    /// [`HttpWebSocket`](super::HttpWebSocket): the HTTP/2 handshake hands back a stream
    /// of a multiplexed connection rather than the socket underneath it.
    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        self.get_mut().poll_with(cx, connect_versioned)
    }
}

impl Future for WebSocketBuilder {
    type Output = Result<WebSocket<MaybeTlsStream<TcpStream>>>;

    /// Polls the future to establish the WebSocket connection.
    ///
    /// When first called, initializes the connection process with the configured
    /// options. Subsequent calls poll the underlying connection future until
    /// the connection is established or fails.
    ///
    /// # Returns
    /// - `Poll::Ready(Ok(WebSocket))` when connection is successfully established
    /// - `Poll::Ready(Err(_))` when connection fails
    /// - `Poll::Pending` when connection is still in progress
    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        self.get_mut().poll_with(cx, WebSocket::connect_priv)
    }
}

/// The only ALPN protocol the RFC 6455 handshake can run over.
const HTTP1_ALPN: &[&[u8]] = &[b"http/1.1"];

impl WebSocket<MaybeTlsStream<TcpStream>> {
    /// Establishes a WebSocket connection to the specified `url`.
    ///
    /// This asynchronous function supports both `ws://` (non-secure) and `wss://` (secure) schemes.
    /// `wss://` requires `tls`, enabled by default alongside `rustls-aws-lc-rs`. Without a
    /// `rustls-*` provider feature, supply a connector with `with_connector`.
    ///
    /// # Parameters
    /// - `url`: The WebSocket URL to connect to.
    ///
    /// # Returns
    /// A `WebSocketBuilder` that can be further configured before establishing the connection.
    ///
    /// # Examples
    /// ```no_run
    /// use yawc::WebSocket;
    ///
    /// #[tokio::main]
    /// async fn main() -> yawc::Result<()> {
    ///    let ws = WebSocket::connect("wss://echo.websocket.org".parse()?).await?;
    ///    Ok(())
    /// }
    /// ```
    pub fn connect(url: Url) -> WebSocketBuilder {
        WebSocketBuilder::new(url)
    }

    async fn connect_priv(opts: WsBuilderOpts) -> Result<TcpWebSocket> {
        let stream = connect_stream(&opts, HTTP1_ALPN).await?;

        WebSocket::handshake_with_request(
            opts.url,
            stream,
            opts.establish_options,
            opts.http_builder,
        )
        .await
    }
}

/// Connects and handshakes using the HTTP version selected on the builder.
///
/// Unlike [`WebSocket::connect_priv`] this always resolves to an [`HttpWebSocket`],
/// because an HTTP/2 WebSocket is one stream of a multiplexed connection and there is no
/// socket to hand back. Both versions therefore produce the same type.
#[cfg(feature = "http2")]
async fn connect_versioned(opts: WsBuilderOpts) -> Result<HttpWebSocket> {
    // Over plaintext there is no ALPN to negotiate with, so HTTP/2 means prior knowledge.
    let stream = connect_stream(&opts, alpn_for(opts.version)).await?;
    let (url, options, builder) = (opts.url, opts.establish_options, opts.http_builder);

    // Whatever the caller asked for is what runs. There is nothing to negotiate: a peer
    // that speaks h2 usually still wants WebSockets over HTTP/1.1, so picking HTTP/2 on
    // the strength of ALPN alone would be wrong more often than right. That is why the
    // HTTP/2 handshake is opt-in and why it fails here rather than quietly downgrading.
    match opts.version {
        HttpVersion::Http2 => http2::handshake(url, stream, options, builder).await,
        // `handshake_with_request` recovers the original stream type so callers get their
        // socket back. This path keeps hyper's upgraded stream instead, since it has to
        // produce the same type whichever HTTP version was asked for.
        HttpVersion::Http1 => {
            let (upgraded, negotiated) = http1_upgrade(url, stream, options, builder).await?;

            Ok(WebSocket::new(
                Role::Client,
                HttpStream::from(TokioIo::new(upgraded)),
                Bytes::new(),
                negotiated,
            ))
        }
    }
}

/// Opens the transport the handshake runs over.
///
/// This is the whole of what the two client entry points share: a TCP connection, dialled
/// through a SOCKS5 proxy when one is configured, wrapped in TLS for a `wss://` URL. The
/// tunnel is transparent by then, so TLS is negotiated with the target either way and the
/// proxy never sees inside it.
async fn connect_stream(opts: &WsBuilderOpts, alpn: &[&[u8]]) -> Result<MaybeTlsStream<TcpStream>> {
    let secure = match opts.url.scheme() {
        "ws" => false,
        "wss" => true,
        _ => return Err(WebSocketError::InvalidHttpScheme),
    };
    #[cfg(not(any(feature = "rustls-ring", feature = "rustls-aws-lc-rs")))]
    let _ = alpn;

    #[cfg(not(feature = "tls"))]
    if secure {
        return Err(WebSocketError::TlsDisabled);
    }

    #[cfg(feature = "tls")]
    let connector = if secure {
        Some(match opts.connector.clone() {
            Some(connector) => connector,
            #[cfg(any(feature = "rustls-ring", feature = "rustls-aws-lc-rs"))]
            None => tls_connector_with_alpn(alpn)?,
            #[cfg(not(any(feature = "rustls-ring", feature = "rustls-aws-lc-rs")))]
            None => return Err(WebSocketError::MissingTlsConnector),
        })
    } else {
        None
    };

    let tcp_stream = dial(opts).await?;
    let _ = tcp_stream.set_nodelay(opts.establish_options.no_delay);

    #[cfg(feature = "tls")]
    if let Some(connector) = connector {
        let domain = match opts.url.host().ok_or(url::ParseError::EmptyHost)? {
            Host::Domain(domain) => ServerName::try_from(domain.to_owned())
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid dnsname"))?,
            // Displaying an IPv6 host adds brackets, which `ServerName` does not parse.
            Host::Ipv4(ip) => IpAddr::from(ip).into(),
            Host::Ipv6(ip) => IpAddr::from(ip).into(),
        };

        return Ok(MaybeTlsStream::Tls(
            connector.connect(domain, tcp_stream).await?,
        ));
    }

    Ok(MaybeTlsStream::Plain(tcp_stream))
}

/// Opens the TCP connection, either straight to the target or to a SOCKS5 proxy that is
/// then asked to tunnel to it.
async fn dial(opts: &WsBuilderOpts) -> Result<TcpStream> {
    let local = opts.local_address;
    if let Some(proxy) = opts.proxy.as_ref() {
        return proxy.connect_from(&opts.url, opts.tcp_address, local).await;
    }
    if let Some(address) = opts.tcp_address {
        return Ok(connect_tcp(local, address).await?);
    }

    // `connect_stream` only lets `ws` and `wss` through, and both have a default port.
    let port = opts
        .url
        .port_or_known_default()
        .ok_or(WebSocketError::InvalidHttpScheme)?;
    Ok(match opts.url.host().ok_or(url::ParseError::EmptyHost)? {
        Host::Domain(domain) => connect_tcp(local, (domain, port)).await?,
        Host::Ipv4(ip) => connect_tcp(local, (ip, port)).await?,
        Host::Ipv6(ip) => connect_tcp(local, (ip, port)).await?,
    })
}

/// Returns the ALPN protocols to offer for a given HTTP version preference.
#[cfg(feature = "http2")]
fn alpn_for(version: HttpVersion) -> &'static [&'static [u8]] {
    match version {
        HttpVersion::Http1 => HTTP1_ALPN,
        HttpVersion::Http2 => &[b"h2"],
    }
}

/// Creates a TLS connector offering the given ALPN protocols.
#[cfg(any(feature = "rustls-ring", feature = "rustls-aws-lc-rs"))]
fn tls_connector_with_alpn(alpn_protocols: &[&[u8]]) -> io::Result<TlsConnector> {
    let root_cert_store =
        rustls::RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());

    let maybe_provider = rustls::crypto::CryptoProvider::get_default().cloned();

    let provider = maybe_provider.unwrap_or_else(|| {
        // aws-lc-rs has post-quantum key exchange, so it wins when both are enabled.
        #[cfg(feature = "rustls-aws-lc-rs")]
        return Arc::new(rustls::crypto::aws_lc_rs::default_provider());

        // rustls deprecated ring for its lack of post-quantum algorithms. It stays
        // available to those who choose it.
        #[cfg(not(feature = "rustls-aws-lc-rs"))]
        #[allow(deprecated)]
        return Arc::new(rustls::crypto::ring::default_provider());
    });

    let mut config = rustls::ClientConfig::builder_with_provider(provider)
        // Fails only for an installed default provider that supports no TLS version.
        .with_protocol_versions(rustls::ALL_VERSIONS)
        .map_err(io::Error::other)?
        .with_root_certificates(root_cert_store)
        .with_no_client_auth();
    config.alpn_protocols = alpn_protocols.iter().map(|proto| proto.to_vec()).collect();

    Ok(TlsConnector::from(Arc::new(config)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{Ipv4Addr, Ipv6Addr};
    use tokio::net::TcpListener;
    /// Setting an option on a builder that was already polled does not panic.
    #[tokio::test]
    async fn builder_setters_after_polling_do_not_panic() {
        let mut builder = WebSocket::connect("ws://127.0.0.1:1/".parse().unwrap());
        // Poll once so the connection starts.
        std::future::poll_fn(|cx| {
            let _ = std::future::Future::poll(std::pin::Pin::new(&mut builder), cx);
            std::task::Poll::Ready(())
        })
        .await;
        let _ = builder
            .with_options(Options::default())
            .with_local_address(Ipv4Addr::LOCALHOST.into())
            .await;
    }

    /// `localhost` usually also resolves to `::1`, which an IPv4 local address must skip.
    #[tokio::test]
    async fn dial_picks_the_target_of_the_local_address_kind() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://localhost:{}/", listener.local_addr().unwrap().port());
        let opts = WebSocket::connect(url.parse().unwrap())
            .with_local_address(Ipv4Addr::LOCALHOST.into())
            .opts
            .unwrap();

        let accept = tokio::spawn(async move { listener.accept().await });
        dial(&opts).await.unwrap();
        assert_eq!(accept.await.unwrap().unwrap().1.ip(), Ipv4Addr::LOCALHOST);
    }

    #[tokio::test]
    async fn dial_reaches_an_ipv6_literal_url() {
        let listener = TcpListener::bind("[::1]:0").await.unwrap();
        let url = format!("ws://{}/", listener.local_addr().unwrap());
        let opts = WebSocket::connect(url.parse().unwrap()).opts.unwrap();

        let accept = tokio::spawn(async move { listener.accept().await });
        dial(&opts).await.unwrap();
        accept.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn dial_from_an_address_of_the_other_kind_fails() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}/", listener.local_addr().unwrap());
        let opts = WebSocket::connect(url.parse().unwrap())
            .with_local_address(Ipv6Addr::LOCALHOST.into())
            .opts
            .unwrap();

        let err = dial(&opts).await.expect_err("IPv6 socket, IPv4 listener");
        assert_eq!(
            err.as_io_error().map(io::Error::kind),
            Some(io::ErrorKind::AddrNotAvailable)
        );
    }
}
