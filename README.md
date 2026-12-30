# yawc

[![Crates.io](https://img.shields.io/crates/v/yawc.svg)](https://crates.io/crates/yawc)
[![Documentation](https://docs.rs/yawc/badge.svg)](https://docs.rs/yawc)
[![Tests](https://github.com/infinitefield/yawc/actions/workflows/tests.yaml/badge.svg?branch=master)](https://github.com/infinitefield/yawc/actions/workflows/tests.yaml)
[![License](https://img.shields.io/badge/license-MPL%202.0-blue.svg)](LICENSE)
[![Rust Version](https://img.shields.io/badge/rust-1.82%2B-blue.svg)](https://www.rust-lang.org)

A fast WebSocket client and server for Rust, with built-in compression.

- **Fast:** about twice the messages per second of tokio-tungstenite with 1,000 connections and the buffer pool. See the [benchmarks](#benchmarks).
- **Compressed:** permessage-deflate (RFC 7692), with control over context takeover and memory.
- **Light on memory:** connections can share buffers. A server with 1,000 busy connections peaked at 15 MiB, against 150 MiB for tokio-tungstenite.
- **Correct:** every push runs the client and server [Autobahn](https://github.com/crossbario/autobahn-testsuite) suites.
- **Works where you do:** Axum, hyper, reqwest, HTTP/2, SOCKS5 proxies, smol and WebAssembly in the browser.

![Throughput and memory of yawc and other WebSocket libraries with 1,000 connections](.github/benchmark.svg)

## Quick start

### Client

```toml
[dependencies]
yawc = "0.6"
futures = { version = "0.3", default-features = false, features = ["std"] }
tokio = { version = "1", features = ["macros", "rt-multi-thread"] }
```

```rust
use futures::SinkExt;
use yawc::{Frame, OpCode, Options, WebSocket};

#[tokio::main]
async fn main() -> yawc::Result<()> {
    let mut ws = WebSocket::connect("wss://example.com/socket".parse()?)
        .with_options(Options::default().with_utf8().with_balanced_compression())
        .await?;

    ws.send(Frame::text("Hello")).await?;

    loop {
        let frame = ws.next_frame().await?;
        match frame.opcode() {
            OpCode::Text => println!("{}", frame.as_str()),
            OpCode::Binary => println!("{} bytes", frame.payload().len()),
            OpCode::Close => return Ok(()),
            // yawc answers pings for you.
            _ => {}
        }
    }
}
```

### Server

An echo server with [Axum](https://github.com/tokio-rs/axum):

```toml
[dependencies]
yawc = { version = "0.6", features = ["axum"] }
axum = "0.8"
futures = { version = "0.3", default-features = false, features = ["std"] }
tokio = { version = "1", features = ["macros", "net", "rt-multi-thread"] }
```

```rust
use axum::{http::StatusCode, response::IntoResponse, routing::get, Router};
use futures::SinkExt;
use yawc::{IncomingUpgrade, OpCode, Options, UpgradeFut};

async fn handler(ws: IncomingUpgrade) -> Result<impl IntoResponse, StatusCode> {
    let options = Options::default().with_utf8().with_balanced_compression();
    let (response, upgrade) = ws.upgrade(options).map_err(|_| StatusCode::BAD_REQUEST)?;
    tokio::spawn(async move {
        if let Err(err) = echo(upgrade).await {
            eprintln!("connection ended: {err}");
        }
    });
    Ok(response)
}

async fn echo(upgrade: UpgradeFut) -> yawc::Result<()> {
    let mut ws = upgrade.await?;
    loop {
        let frame = ws.next_frame().await?;
        match frame.opcode() {
            OpCode::Text | OpCode::Binary => ws.send(frame).await?,
            OpCode::Close => return Ok(()),
            _ => {}
        }
    }
}

#[tokio::main]
async fn main() {
    let app = Router::new().route("/", get(handler));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:3000").await.unwrap();
    axum::serve(listener, app).await.unwrap();
}
```

### More examples

| I want to | Example |
|---|---|
| Serve with plain hyper | [echo_server.rs](https://github.com/infinitefield/yawc/blob/master/examples/echo_server.rs) |
| Send headers or authenticate | [auth_client.rs](https://github.com/infinitefield/yawc/blob/master/examples/auth_client.rs) |
| Send and receive a message in pieces | [streaming.rs](https://github.com/infinitefield/yawc/blob/master/examples/streaming.rs) |
| Connect through a SOCKS5 proxy | [socks5.rs](https://github.com/infinitefield/yawc/blob/master/examples/socks5.rs) |
| Use HTTP/2 | [client](https://github.com/infinitefield/yawc/blob/master/examples/http2_client.rs), [server](https://github.com/infinitefield/yawc/blob/master/examples/http2_server.rs) |
| Use smol instead of Tokio | [client_smol.rs](https://github.com/infinitefield/yawc/blob/master/examples/client_smol.rs) |

See [all examples](https://github.com/infinitefield/yawc/tree/master/examples) and the [API documentation](https://docs.rs/yawc).

## How it compares

What each library has built in, checked against yawc 0.6, tokio-tungstenite 0.30 and fastwebsockets 0.10:

| | yawc | tokio-tungstenite | fastwebsockets |
|---|:---:|:---:|:---:|
| Client and server | Yes | Yes | Yes |
| permessage-deflate compression | Yes | No | No |
| WebSocket over HTTP/2 (RFC 8441) | Yes | No | No |
| SOCKS5 proxy | Yes | No | No |
| Shared buffers between connections | Yes | No | No |
| Browser WebAssembly client | Yes | No | No |

fastwebsockets is a little faster when a connection waits for each reply before it sends again. yawc is much faster when messages arrive in bursts. Coming from tokio-tungstenite? Read the [migration guide](https://github.com/infinitefield/yawc/blob/master/MIGRATION.md).

## Benchmarks

Messages per second echoing 1 KiB binary messages, higher is better:

| Connections, messages in flight on each | yawc | yawc, `buffer-pool` | tokio-tungstenite | fastwebsockets | uWebSockets (C++) |
|---|---:|---:|---:|---:|---:|
| 16, one at a time | 235,500 | 246,985 | 187,624 | 251,852 | 308,094 |
| 1,000, one at a time | 246,090 | 235,616 | 119,242 | 271,558 | 312,812 |
| 16, 16 in flight | 1,597,445 | 1,774,883 | 1,385,668 | 502,919 | 1,966,252 |
| 1,000, 16 in flight | 1,225,461 | 1,839,658 | 933,695 | 410,504 | 1,997,549 |
| 5,000, 16 in flight | 744,210 | 1,360,270 | 796,095 | 466,977 | 1,476,615 |

Peak server memory in MiB, lower is better:

| Connections, messages in flight on each | yawc | yawc, `buffer-pool` | tokio-tungstenite | fastwebsockets | uWebSockets (C++) |
|---|---:|---:|---:|---:|---:|
| 1,000, 16 in flight | 173 | 15 | 150 | 26 | 4 |
| 5,000, 16 in flight | 849 | 59 | 737 | 114 | 5 |

Measured on 2026-12-29, shortly before 0.6.0, on a shared machine: one server thread, Unix sockets, no TLS or compression, median of nine runs. yawc used a 128 KiB read buffer and sent replies in batches of up to 32. The default read buffer is 8 KiB, which uses less memory and was not measured here. Single runs varied by up to a factor of three, so treat small differences as noise.

[More results, the method and how to run them yourself](https://github.com/infinitefield/yawc/blob/master/benches/README.md), including Boost.Beast, fragmented messages and a telemetry workload.

## Running in production

**Limit what a peer can send.** A frame must be smaller than 1 MiB and a whole message can use up to 2 MiB by default. Lower both if your messages are small:

```rust
use std::time::Duration;
use yawc::Options;

let options = Options::default()
    .with_limits(64 * 1024, 128 * 1024)
    .with_fragment_timeout(Duration::from_secs(30))
    .with_utf8();
```

**Check text before you read it.** `Frame::as_str()` panics on text that is not valid UTF-8. `with_utf8()` makes yawc reject such messages first. It is off by default.

**Set your own idle timeout.** yawc does not close quiet connections. Wrap reads in `tokio::time::timeout`, and send pings if you need to notice dead peers. The fragment timeout is only checked when another frame arrives.

**Serve many connections.** Turn on the `buffer-pool` feature, and share compression state between connections:

```rust
use yawc::{DeflatePool, Options};

let options = Options::default()
    .with_low_latency_compression()
    .server_no_context_takeover()
    .client_no_context_takeover()
    .with_deflate_pool(DeflatePool::new(64))
    .with_compression_threshold(64);
```

Clone these options for every connection. Compression gets a little weaker, because messages no longer refer to earlier ones.

**Send bursts together.** `send()` flushes every message. For several messages at once, call `feed()` for each and `flush()` at the end.

## Cargo features

| Feature | Purpose |
|---|---|
| `tls` (default) | `wss://` clients with your own TLS connector |
| `rustls-aws-lc-rs` (default) | TLS with bundled root certificates, using aws-lc-rs |
| `rustls-ring` | The same, using ring. Disable the default features to use it |
| `axum` | Axum extractor |
| `reqwest` | Connect with a reqwest client |
| `http2` | WebSocket over HTTP/2 |
| `smol` | Run connection tasks on smol |
| `wasm` | Browser WebSockets on WebAssembly |
| `buffer-pool` | Share socket buffers between the connections of a thread |
| `zlib` | Use zlib-rs, with control over the compression window size |
| `simd` | Faster UTF-8 validation |

A server that does not dial `wss://` can disable the default features to drop the TLS dependencies.

For the browser:

```toml
yawc = { version = "0.6", default-features = false, features = ["wasm"] }
```

### Buffer pool

By default each connection keeps its own read and write buffer. With `buffer-pool`, a connection returns its buffers once they are empty and borrows one when it next has data. This helps servers with hundreds of connections or more. With a few connections it makes little difference.

- Each thread keeps at most 8 free buffers: usually 64 KiB in total with the default options, and about 2 MiB at most.
- A buffer is not reused while you still hold a payload from it.
- Connections with a `with_retained_buffer_limit` above 0, or a buffer capacity above 256 KiB, keep their own buffers.
- Cargo turns the feature on for every crate in your build that uses the same yawc version.

## Upgrading

Breaking changes are listed in the [changelog](https://github.com/infinitefield/yawc/blob/master/CHANGELOG.md). To upgrade from 0.2, see the [upgrade guide](https://github.com/infinitefield/yawc/blob/master/UPGRADE_GUIDE.md).

## Command line client

[`yawcc`](https://github.com/infinitefield/yawc/tree/master/yawcc) connects to a WebSocket server from your terminal:

```sh
cargo install yawcc
```

## Contributing

Install [cargo-make](https://github.com/sagiegurari/cargo-make) and run `cargo make ci` before you open a pull request. It needs `wasm-pack`, Chrome, Node, Docker and Deno. [Makefile.toml](https://github.com/infinitefield/yawc/blob/master/Makefile.toml) lists the individual tasks.

## License

[MPL-2.0](LICENSE)

yawc is built by [Infinite Field](https://jobs.ashbyhq.com/infinitefield/), where we make performance-sensitive trading systems. Thanks to Tungstenite and fastwebsockets for ideas, and to Autobahn for its protocol tests.
