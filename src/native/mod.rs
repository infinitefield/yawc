//! Native WebSocket connections and handshakes.

mod buffer_pool;
mod builder;
mod handshake;
#[cfg(feature = "http2")]
pub mod http2;
mod options;
mod socket;
mod socks5;
mod split;
pub mod streaming;
mod tcp;
mod upgrade;

pub use crate::compression::DeflatePool;
pub use crate::frame::{Frame, OpCode};
pub use crate::stream::{HttpStream, MaybeTlsStream};
#[cfg(feature = "http2")]
pub use builder::HttpVersion;
pub use builder::WebSocketBuilder;
pub use handshake::{HttpRequest, HttpRequestBuilder};
pub use options::{
    CompressionLevel, DeflateOptions, Fragmentation, Options, Role, MAX_PAYLOAD_READ,
    MAX_READ_BUFFER,
};
pub use socket::{HttpWebSocket, TcpWebSocket, WebSocket};
pub use socks5::{Proxy, ReplyCode, Socks5Error};
pub use split::{ReadHalf, WriteHalf};
#[cfg(feature = "axum")]
pub use upgrade::IncomingUpgrade;
pub use upgrade::{HttpResponse, UpgradeFut, UpgradeResult};
