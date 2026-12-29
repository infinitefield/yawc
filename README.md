# yawc

A WebSocket library for Rust with client and server APIs, compression, and manual frame streaming.

[![Crates.io](https://img.shields.io/crates/v/yawc.svg)](https://crates.io/crates/yawc)
[![Documentation](https://docs.rs/yawc/badge.svg)](https://docs.rs/yawc)
[![License](https://img.shields.io/badge/license-MPL%202.0-blue.svg)](LICENSE)
[![Rust Version](https://img.shields.io/badge/rust-1.82%2B-blue.svg)](https://www.rust-lang.org)

## Contents

- [Features](#features)
- [Quick start](#quick-start)
- [Configuration](#configuration)
- [Examples and guides](#examples-and-guides)
- [Benchmarks](#benchmarks)
- [Development](#development)
- [License](#license)
- [About](#about)
- [Acknowledgments](#acknowledgments)

## Features

- RFC 6455 client and server support, with TLS through `rustls` by default.
- Permessage-deflate compression (RFC 7692), including context takeover controls.
- `WebSocket` for automatic control frames and fragment assembly; `Streaming` for manual frame handling and incremental compression.
- Configurable message limits, fragmentation, backpressure, and UTF-8 validation.
- Browser WebAssembly support. Optional HTTP/2 (RFC 8441), SOCKS5 proxy, Axum, and reqwest integrations.
- `futures::Stream` and `futures::Sink` implementations for async applications.

## Quick start

Add these dependencies to `Cargo.toml`:

```toml
[dependencies]
yawc = "0.4"
futures = { version = "0.3", default-features = false, features = ["std"] }
tokio = { version = "1", features = ["macros", "rt-multi-thread"] }
```

Connect to a WebSocket server, send a text frame, and read a reply. Replace the example URL with your server's URL.

```rust
use futures::SinkExt;
use yawc::{Frame, OpCode, Result, WebSocket};

#[tokio::main]
async fn main() -> Result<()> {
    let mut ws = WebSocket::connect("wss://example.com/socket".parse()?).await?;
    ws.send(Frame::text("Hello")).await?;

    let reply = ws.next_frame().await?;
    if reply.opcode() == OpCode::Text {
        println!("{}", reply.as_str());
    }
    Ok(())
}
```

For a server, see the [Hyper echo server](https://github.com/infinitefield/yawc/blob/master/examples/echo_server.rs) or [Axum server](https://github.com/infinitefield/yawc/blob/master/examples/axum.rs).

## Configuration

Use `Options` on either side of a connection. Compression uses the pure Rust deflate backend by default; the `zlib` feature is needed only for window-bit controls.

```rust
use yawc::{CompressionLevel, Options};

let options = Options::default()
    .with_compression_level(CompressionLevel::fast())
    .server_no_context_takeover()
    .client_no_context_takeover()
    .with_max_fragment_size(64 * 1024)
    .with_backpressure_boundary(128 * 1024);
```

`WebSocket` reassembles incoming fragments. Convert it with `ws.into_streaming()` to send and receive individual fragments or compress a message incrementally. See the [streaming example](https://github.com/infinitefield/yawc/blob/master/examples/streaming.rs). The [SOCKS5 example](https://github.com/infinitefield/yawc/blob/master/examples/socks5.rs) shows proxy setup.

Optional Cargo features:

| Feature | Purpose |
|---|---|
| `axum` | Axum server integration |
| `reqwest` | reqwest HTTP client integration |
| `http2` | WebSocket extended CONNECT over HTTP/2 |
| `wasm` | Browser WebSocket support on WebAssembly targets |
| `buffer-pool` | Shared socket buffers for servers with many connections |
| `simd` | SIMD UTF-8 validation |
| `zlib` | Compression window-bit controls |
| `tls` | TLS client support with a caller-supplied connector |
| `rustls-aws-lc-rs`, `rustls-ring` | Enable TLS, bundled roots, and a fallback crypto provider |

`tls` and `rustls-aws-lc-rs` are enabled by default. Server-only users can disable defaults
to omit the TLS dependencies. If you disable defaults and use `with_connector`, enable `tls`.
Native `WebSocket::connect` calls to `wss://` URLs fail before dialing when TLS is
disabled or no connector or fallback provider is configured. Browser WebSockets and
caller-supplied TLS streams do not require yawc's `tls` feature.

Browser WebSocket support requires the `wasm` feature:

```toml
yawc = { version = "0.6", default-features = false, features = ["wasm"] }
```

Without `wasm`, WebAssembly builds expose the frame and close-code types without
JavaScript dependencies. Random-mask helpers also require `wasm` on WebAssembly.

### Buffer pool

By default each connection keeps its own read and write buffer. With the `buffer-pool` feature, connections on a thread share them: a connection returns its buffers once drained and borrows one when it next has data.

```toml
yawc = { version = "0.6", features = ["buffer-pool"] }
```

Enable it for servers with hundreds of connections or more, above all with large read buffers. It saves memory. With pipelined messages it also saves CPU, because the shared buffers stay in the processor's cache. With a few connections it brings little or no speedup. See the [benchmarks](#many-connections).

- Each thread keeps at most 8 free buffers until it exits: usually 64 KiB in total with default options, and about 2 MiB at most.
- Received payloads never change while you hold them. A buffer that a payload still needs is not reused.
- Connections with a `with_retained_buffer_limit` above 0, or with a read or write buffer capacity above 256 KiB, keep their own buffers.
- Cargo features are shared across a build, so enabling it in one crate enables it for every crate that uses the same yawc version.

## Examples and guides

- [Runnable examples](https://github.com/infinitefield/yawc/tree/master/examples), including HTTP/2, Axum, SOCKS5, streaming, and custom DNS.
- [API documentation](https://docs.rs/yawc).
- [Upgrade guide](https://github.com/infinitefield/yawc/blob/master/UPGRADE_GUIDE.md) for earlier yawc releases.
- [Migration guide](https://github.com/infinitefield/yawc/blob/master/MIGRATION.md) for tokio-tungstenite users.

## Benchmarks

The [benchmark code](benches/comparison/) includes the [runner](benches/comparison/run.py), [Rust servers](benches/comparison/src/bin/server.rs), [load client](benches/comparison/src/bin/load.rs), [Beast server](benches/comparison/beast.cpp), and [uWebSockets server](benches/comparison/uws.cpp). See the [build and run instructions](benches/README.md) to reproduce the results.

Window 1 sends one request per connection before waiting for its reply. Window 16 sends 16 requests before reading their replies. The yawc server batches up to 32 immediately ready messages, then flushes; it adds no timer delay.

Measurements on 2026-10-02 used Unix sockets and four client workers. Values are median messages per second from five randomized repetitions, with 0.5 seconds of warmup and 2 seconds of measurement per sample. All responses were checked. Higher is better. Beast used all 32 available logical CPUs, including client CPUs; other servers used one thread on a separate physical core.

Beast's results and yawc/uWebSockets telemetry were refreshed after the acknowledgement buffer change. Other entries retain the original matched run's measurements.

yawc used a 128 KiB read buffer, a 64 KiB write backpressure threshold, and batches of up to 32 ready messages. Telemetry acknowledgements reuse a per-connection buffer. tokio-tungstenite used its default adapter for window 1 and its batched adapter for window 16. fastwebsockets and Beast completed a write per response; uWebSockets batched writes internally. The tuned buffers increase memory use per connection.

### Echo

| Binary workload | yawc tuned | tokio-tungstenite | fastwebsockets | uWebSockets | Boost.Beast |
|---|---:|---:|---:|---:|---:|
| 20 B, 64 connections, window 1 | 299,871 | 218,543 | 319,369 | 373,675 | 363,812 |
| 1 KiB, 16 connections, window 1 | 269,074 | 205,838 | 282,914 | 323,312 | 210,303 |
| 1 KiB, 16 connections, window 16 | 1,838,982 | 1,466,336 | 566,137 | 2,292,540 | 213,781 |
| 1 KiB in two fragments, 16 connections, window 16 | 1,527,572 | 1,182,136 | 506,162 | 2,200,804 | 170,840 |

### Many connections

These runs compare yawc with and without its [`buffer-pool`](#buffer-pool) feature. They were measured on 2026-12-29 on a shared machine with the settings above, except for nine repetitions of 1 second each. Values are medians. Beast was not included, and the results are not comparable with the tables above.

Messages per second, higher is better:

| 1 KiB binary echo | yawc tuned | yawc tuned, `buffer-pool` | tokio-tungstenite | fastwebsockets | uWebSockets |
|---|---:|---:|---:|---:|---:|
| 16 connections, window 1 | 235,500 | 246,985 | 187,624 | 251,852 | 308,094 |
| 1,000 connections, window 1 | 246,090 | 235,616 | 119,242 | 271,558 | 312,812 |
| 16 connections, window 16 | 1,597,445 | 1,774,883 | 1,385,668 | 502,919 | 1,966,252 |
| 1,000 connections, window 16 | 1,225,461 | 1,839,658 | 933,695 | 410,504 | 1,997,549 |
| 5,000 connections, window 16 | 744,210 | 1,360,270 | 796,095 | 466,977 | 1,476,615 |

Peak server memory in MiB, handshakes included, lower is better:

| 1 KiB binary echo | yawc tuned | yawc tuned, `buffer-pool` | tokio-tungstenite | fastwebsockets | uWebSockets |
|---|---:|---:|---:|---:|---:|
| 16 connections, window 1 | 6 | 4 | 6 | 4 | 4 |
| 1,000 connections, window 1 | 143 | 12 | 135 | 14 | 4 |
| 16 connections, window 16 | 6 | 4 | 6 | 4 | 4 |
| 1,000 connections, window 16 | 173 | 15 | 150 | 26 | 4 |
| 5,000 connections, window 16 | 849 | 59 | 737 | 114 | 5 |

With pipelined messages the pool raises yawc's throughput by 50% at 1,000 connections and 83% at 5,000. With one message at a time throughput stays about the same, and memory still drops. Repeated samples of one case differed by up to a factor of three, so treat small differences as noise.

### Telemetry aggregation

Each binary request carries a sequence number and a batch of 32-bit readings. The server sums the readings, updates a per-connection total, and returns a 24-byte acknowledgement containing the sequence, total, and message count. The client validates every acknowledgement.

20 B holds an 8-byte sequence and three readings, exposing per-message overhead. The 1 KiB cases carry 254 readings per request. Reusing yawc's acknowledgement buffer raised the 20 B result from 2.60M to 2.87M messages/s in a matched before/after run.

| Binary workload | yawc tuned | tokio-tungstenite | fastwebsockets | uWebSockets | Boost.Beast |
|---|---:|---:|---:|---:|---:|
| 1 KiB, 16 connections, window 1 | 273,549 | 207,178 | 289,386 | 313,726 | 220,171 |
| 1 KiB, 16 connections, window 16 | 2,087,904 | 1,636,646 | 607,637 | 2,096,959 | 217,654 |
| 20 B, 16 connections, window 16 | 2,865,171 | 2,026,108 | 719,589 | 4,479,250 | 297,344 |

The allocation benchmark reported zero allocations and reallocations after warmup in all 20 cases: codec, echo, and fragmented echo from 20 B to 64 KiB, plus telemetry at 20 B and 1 KiB with windows 1 and 16. See the [benchmark instructions](https://github.com/infinitefield/yawc/blob/master/benches/README.md) for reproduction commands. These local plaintext results exclude TLS, compression, and application dependencies; hardware and background load affect them.

## Development

Install [`cargo-make`](https://github.com/sagiegurari/cargo-make) and run `cargo make ci` for the repository's format, lint, build, test, documentation, WebAssembly, and Autobahn checks. Individual tasks are defined in [Makefile.toml](https://github.com/infinitefield/yawc/blob/master/Makefile.toml). The full check needs `wasm-pack`, Chrome, Node, Docker, and Deno.

## License

Licensed under [MPL-2.0](LICENSE).

## About

Infinite Field builds performance-sensitive trading systems. [Careers](https://jobs.ashbyhq.com/infinitefield/).

## Acknowledgments

Thanks to the Tungstenite and fastwebsockets projects for ideas, and to the Autobahn test suite for protocol testing.
