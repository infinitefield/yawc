//! WebSocket upgrade handling for server-side connections.

use std::{
    borrow::BorrowMut,
    pin::Pin,
    task::{ready, Context, Poll},
};

use bytes::Bytes;
use http_body_util::Empty;
use hyper::{
    header, http::Extensions, upgrade::OnUpgrade, HeaderMap, Method, Request, Response, StatusCode,
};
use hyper_util::rt::TokioIo;
use pin_project_lite::pin_project;

use super::{
    handshake::sec_websocket_protocol, options::Negotiation, HttpStream, Options, Role, WebSocket,
};
use crate::{compression::WebSocketExtensions, Result, WebSocketError};

/// Type alias for HTTP responses used during WebSocket upgrade.
///
/// This alias represents the HTTP response sent back to clients during a WebSocket handshake.
/// It encapsulates a response with empty body content, which is standard for WebSocket upgrades
/// as the connection transitions from HTTP to the WebSocket protocol after handshake completion.
///
/// Used in conjunction with the [`UpgradeResult`] type to provide the necessary response headers
/// for protocol switching during the WebSocket handshake process.
pub type HttpResponse = Response<Empty<Bytes>>;

/// The result type returned by WebSocket upgrade operations.
///
/// This type represents the result of a server-side WebSocket upgrade attempt, containing:
/// - An HTTP response with the appropriate WebSocket upgrade headers to send to the client
/// - A future that will resolve to a WebSocket connection once the protocol switch is complete
///
/// Both components must be handled for a successful upgrade:
/// 1. Send the HTTP response to the client
/// 2. Await the future to obtain the WebSocket connection
pub type UpgradeResult = Result<(HttpResponse, UpgradeFut)>;

impl WebSocket<HttpStream> {
    /// Upgrades an HTTP connection to a WebSocket one.
    pub fn upgrade<B>(request: impl BorrowMut<Request<B>>) -> UpgradeResult {
        Self::upgrade_with_options(request, Options::default())
    }

    /// Attempts to upgrade an incoming `hyper::Request` to a WebSocket connection with customizable options.
    ///
    /// Handles both the HTTP/1.1 `Upgrade` handshake and, with the `http2` feature, the
    /// RFC 8441 extended CONNECT handshake. The protocol is picked from the request, so
    /// the same handler serves both.
    ///
    /// Accepting extended CONNECT also requires calling `enable_connect_protocol()` on
    /// the hyper HTTP/2 server builder. Without it hyper never delivers the request.
    pub fn upgrade_with_options<B>(
        mut request: impl BorrowMut<Request<B>>,
        options: Options,
    ) -> UpgradeResult {
        let request = request.borrow_mut();

        let accept = accept_for(request.method(), request.extensions(), request.headers())?;
        let offers = WebSocketExtensions::offers(request.headers());

        respond(accept, &offers, hyper::upgrade::on(request), &options)
    }
}

/// Represents an incoming WebSocket upgrade request that can be converted into a WebSocket connection.
///
/// Available when the `axum` feature is enabled, this struct integrates with the axum web framework
/// to handle WebSocket upgrades in axum route handlers.
///
/// # Example
/// ```rust
/// use axum::{
///     routing::get,
///     response::IntoResponse,
/// };
/// use yawc::{IncomingUpgrade, CompressionLevel, Options};
///
/// struct AppState;
///
/// async fn ws_handler(
///     ws: IncomingUpgrade,
///     state: AppState,
/// ) -> impl IntoResponse {
///     let options = Options::default()
///         .with_compression_level(CompressionLevel::best());
///
///     let (response, fut) = ws.upgrade(options).unwrap();
///
///     // Spawn handler for upgraded WebSocket connection
///     tokio::spawn(async move {
///         let ws = fut.await.unwrap();
///         // Handle WebSocket connection
///     });
///
///     response
/// }
/// ```
///
/// # Compression Support
/// Supports per-message compression via the `permessage-deflate` extension when enabled.
/// The compression settings can be configured through `Options` during upgrade.
///
/// # Protocol
/// - Handles `Sec-WebSocket-Key` validation
/// - Manages protocol switching from HTTP to WebSocket
/// - Negotiates extensions like compression
/// - Returns response headers for upgrade handshake
#[cfg_attr(docsrs, doc(cfg(feature = "axum")))]
#[cfg(feature = "axum")]
pub struct IncomingUpgrade {
    /// The pre-computed `Sec-WebSocket-Accept` value derived from the client's
    /// `Sec-WebSocket-Key`. `None` for RFC 8441 extended CONNECT requests, which carry no
    /// key and are answered with `200` rather than `101`.
    key: Option<String>,

    /// The Hyper upgrade future used to complete the protocol switch from HTTP to WebSocket.
    /// This handles the low-level protocol transition after handshake is complete.
    on_upgrade: OnUpgrade,

    /// The client's permessage-deflate offers, most preferred first.
    /// [`IncomingUpgrade::upgrade`] answers one of them once it knows the server's options.
    offers: Vec<WebSocketExtensions>,
}

#[cfg_attr(docsrs, doc(cfg(feature = "axum")))]
#[cfg(feature = "axum")]
impl IncomingUpgrade {
    /// Upgrades an HTTP request to a WebSocket connection with the given options
    ///
    /// Creates an HTTP response for the upgrade and constructs the upgrade future
    /// that will complete the protocol switch. Handles negotiation of extensions
    /// like compression between client and server capabilities.
    ///
    /// # Parameters
    /// - `options`: Configuration options for the WebSocket connection like compression settings
    ///
    /// # Returns
    /// A tuple containing:
    /// - The HTTP upgrade response to send to the client
    /// - An upgrade future that completes into a WebSocket connection
    ///
    /// # Examples
    /// ```rust
    /// use axum::{response::IntoResponse, extract::State};
    /// use yawc::{IncomingUpgrade, Options};
    ///
    /// async fn handler(
    ///     ws: IncomingUpgrade,
    ///     State(state): State<()>,
    /// ) -> impl IntoResponse {
    ///     let options = Options::default();
    ///     let (response, upgrade) = ws.upgrade(options).unwrap();
    ///
    ///     tokio::spawn(async move {
    ///         let websocket = upgrade.await.unwrap();
    ///         // Handle WebSocket connection
    ///     });
    ///
    ///     response
    /// }
    /// ```
    ///
    /// # Protocol Details
    /// The upgrade process:
    /// 1. Creates upgrade response with standard WebSocket headers
    /// 2. Negotiates any extensions like compression
    /// 3. Returns response to be sent to client
    /// 4. UpgradeFut completes after response sent
    ///
    /// When compression is enabled:
    /// - Client and server negotiate compression settings
    /// - Per-message compression parameters are synchronized
    /// - Compression context is initialized after upgrade
    pub fn upgrade(self, options: Options) -> Result<(Response<Empty<Bytes>>, UpgradeFut)> {
        respond(self.key, &self.offers, self.on_upgrade, &options)
    }
}

/// Implementation of extracting a WebSocket upgrade from an Axum request.
///
/// This implementation allows the `IncomingUpgrade` to be used as an extractor in axum route handlers,
/// performing the necessary validations and setup for a WebSocket upgrade. It verifies required headers
/// like `Sec-WebSocket-Key` and `Sec-WebSocket-Version`, and extracts any offered WebSocket extensions.
///
/// # Errors
/// Returns `StatusCode::BAD_REQUEST` if:
/// - The `Sec-WebSocket-Key` header is missing
/// - The `Sec-WebSocket-Version` is not "13"
/// - The request is not an upgrade request
///
/// # Example
/// ```rust
/// use axum::routing::get;
/// use axum::response::IntoResponse;
/// use yawc::IncomingUpgrade;
///
/// async fn ws_upgrade(ws: yawc::IncomingUpgrade) -> impl IntoResponse {
///     // handle
/// }
///
/// let app: axum::Router<()> = axum::Router::new()
///     .route("/ws", get(ws_upgrade));
/// ```
#[cfg(feature = "axum")]
#[cfg_attr(docsrs, doc(cfg(feature = "axum")))]
impl<S> axum_core::extract::FromRequestParts<S> for IncomingUpgrade
where
    S: Sync,
{
    type Rejection = hyper::StatusCode;

    /// Extracts WebSocket upgrade parameters from HTTP request parts
    ///
    /// Validates WebSocket protocol requirements and extracts:
    /// - The client's Sec-WebSocket-Key
    /// - The protocol version (must be 13)
    /// - Any extension offers from the client
    /// - The upgrade future from Hyper
    async fn from_request_parts(
        parts: &mut http::request::Parts,
        _state: &S,
    ) -> std::result::Result<Self, Self::Rejection> {
        let key = accept_for(&parts.method, &parts.extensions, &parts.headers)
            .map_err(|_| StatusCode::BAD_REQUEST)?;

        let offers = WebSocketExtensions::offers(&parts.headers);

        let on_upgrade = parts
            .extensions
            .remove::<OnUpgrade>()
            .ok_or(StatusCode::BAD_REQUEST)?;

        Ok(Self {
            on_upgrade,
            offers,
            key,
        })
    }
}

/// Checks an opening request and returns the `Sec-WebSocket-Accept` value to answer with.
///
/// RFC 8441 drops the key exchange, so an extended CONNECT has none.
#[cfg_attr(not(feature = "http2"), allow(unused_variables))]
fn accept_for(
    method: &Method,
    extensions: &Extensions,
    headers: &HeaderMap,
) -> Result<Option<String>> {
    #[cfg(feature = "http2")]
    let is_extended_connect = super::http2::is_extended_connect(method, extensions);
    #[cfg(not(feature = "http2"))]
    let is_extended_connect = false;

    let accept = if is_extended_connect {
        None
    } else {
        let key = headers
            .get(header::SEC_WEBSOCKET_KEY)
            .ok_or(WebSocketError::MissingSecWebSocketKey)?;
        Some(sec_websocket_protocol(key.as_bytes()))
    };

    if headers
        .get(header::SEC_WEBSOCKET_VERSION)
        .map(|v| v.as_bytes())
        != Some(b"13")
    {
        return Err(WebSocketError::InvalidSecWebsocketVersion);
    }

    Ok(accept)
}

/// Builds the handshake response and the future that resolves to the WebSocket.
fn respond(
    accept: Option<String>,
    offers: &[WebSocketExtensions],
    on_upgrade: OnUpgrade,
    options: &Options,
) -> UpgradeResult {
    // RFC 8441 answers 200 with no Upgrade, Connection or Accept headers; RFC 6455
    // answers 101 with all three.
    let builder = match accept {
        Some(accept) => Response::builder()
            .status(StatusCode::SWITCHING_PROTOCOLS)
            .header(header::CONNECTION, "upgrade")
            .header(header::UPGRADE, "websocket")
            .header(header::SEC_WEBSOCKET_ACCEPT, accept),
        None => Response::builder().status(StatusCode::OK),
    };

    let extensions = WebSocketExtensions::agree(options.compression.as_ref(), offers);

    let builder = match extensions.as_ref() {
        Some(offer) => builder.header(header::SEC_WEBSOCKET_EXTENSIONS, offer.to_string()),
        None => builder,
    };

    let response = builder.body(Empty::new())?;

    let stream = UpgradeFut {
        inner: on_upgrade,
        negotiation: Some(Negotiation::new(extensions, options, Role::Server)?),
    };

    Ok((response, stream))
}

pin_project! {
    /// Future that completes the WebSocket upgrade process on a server, returning a WebSocket stream.
    ///
    /// This future is returned by the [`WebSocket::upgrade`](super::WebSocket::upgrade) and
    /// [`WebSocket::upgrade_with_options`](super::WebSocket::upgrade_with_options) functions after initiating
    /// a WebSocket protocol upgrade. It manages completion of the HTTP upgrade handshake and initializes
    /// a WebSocket connection with the negotiated parameters.
    ///
    /// # Important
    /// The associated HTTP upgrade response must be sent to the client before polling this future.
    /// The future will not complete until the response is sent and the HTTP connection is upgraded
    /// to the WebSocket protocol.
    ///
    /// # Example
    /// ```no_run
    /// use hyper::{
    ///     body::{Bytes, Incoming},
    ///     server::conn::http1,
    ///     service::service_fn,
    ///     Request, Response,
    /// };
    /// use http_body_util::Empty;
    /// use yawc::{Result, WebSocket, UpgradeFut, Options};
    ///
    /// async fn handle_client(fut: UpgradeFut) -> yawc::Result<()> {
    ///     let ws = fut.await?;
    ///     // use `ws`
    ///     Ok(())
    /// }
    ///
    /// async fn server_upgrade(mut req: Request<Incoming>) -> yawc::Result<Response<Empty<Bytes>>> {
    ///     let (response, fut) = WebSocket::upgrade_with_options(
    ///         &mut req,
    ///         Options::default()
    ///     )?;
    ///
    ///     tokio::task::spawn(async move {
    ///         if let Err(e) = handle_client(fut).await {
    ///             eprintln!("Error in websocket connection: {}", e);
    ///         }
    ///     });
    ///
    ///     Ok(response)
    /// }
    /// ```
    ///
    /// # Fields
    /// - `inner`: The underlying hyper upgrade future that completes the protocol switch
    /// - `negotiation`: Parameters negotiated during the upgrade, like compression settings
    #[derive(Debug)]
    pub struct UpgradeFut {
        #[pin]
        inner: OnUpgrade,
        negotiation: Option<Negotiation>,
    }
}

impl std::future::Future for UpgradeFut {
    type Output = hyper::Result<WebSocket<HttpStream>>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context) -> Poll<Self::Output> {
        let this = self.project();
        let io = TokioIo::new(ready!(this.inner.poll(cx))?);
        // Only a future polled again after it completed finds this empty, and hyper's
        // upgrade future has already panicked by then.
        let Some(negotiation) = this.negotiation.take() else {
            return Poll::Pending;
        };

        Poll::Ready(Ok(WebSocket::new(
            Role::Server,
            HttpStream::from(io),
            Bytes::new(),
            negotiation,
        )))
    }
}
