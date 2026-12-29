# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.6.0] - 2026-12-30

### Breaking

- `WebSocketError` gains `HttpBuildError`, returned when a request cannot be
  built, for example from an invalid header on the caller's request builder.
- Sending a frame with FIN unset through `WebSocket` while automatic
  fragmentation is on returns `WebSocketError::InvalidFragment` instead of
  panicking.
- `WebSocketError` gains `MaskedFrame`. Exhaustive matches need an arm for it.
- `Options` gains `retained_buffer_limit`. Struct literals that list every
  field need it or `..Default::default()`.
- `rustls-aws-lc-rs` replaces `rustls-ring` as the default crypto provider, and is
  used when both are enabled. It adds post-quantum key exchange, which `ring`
  lacks. To keep `ring`, disable the default features and enable `rustls-ring`.
  An application that lets rustls pick its provider, and enables only `ring`
  itself, must now install one with `CryptoProvider::install_default`.
- `CloseCode` gains `BadGateway` for code 1014. Exhaustive matches need an arm
  for it.

### Added

- **`Options::with_retained_buffer_limit(size)`**: the read, fragment assembly,
  deflate output and write buffers keep their allocation for messages up to
  `size`, so large messages handled one at a time stop allocating. Default
  `None` keeps the previous behavior.
- **`buffer-pool` feature**, off by default: connections on a thread share their
  socket buffers. Each returns its read and write buffer once drained, and
  borrows one when it next has data. Idle connections use less memory, and
  servers with many busy connections use less CPU. A thread keeps at most 8 free
  buffers. Connections with a `with_retained_buffer_limit` above 0, or with a
  read or write buffer capacity above 256 KiB, keep their own.

### Changed

- `Cargo.lock` is committed, so CI and contributors build with the dependency
  versions the tests last passed with. Downstream crates are not affected.

### Fixed

- Invalid request headers and missing hosts now return errors. An explicit
  Host header still works with a hostless URL on an existing stream.
- `WebSocket::connect` reaches `wss://` URLs with an IPv6 address, such as
  `wss://[::1]/`. It used to fail with "invalid dnsname".
- Builder setters after the first poll are ignored. Changing the HTTP version
  after that poll returns an error when awaited.
- The default read buffer limit saturates for large payload limits.
- With `with_max_fragment_size`, closing a `WebSocket` sends queued fragments
  before initiating Close. If Close is already underway or a fragment cannot
  be written, unsent fragments are discarded and the close continues.
- With `with_max_fragment_size`, Ping, Pong and Close frames go out whole. A
  control frame larger than the limit used to be split, which RFC 6455 forbids
  and peers reject.
- `with_max_fragment_size(0)` turns automatic fragmentation off. It used to
  loop forever on the first message.
- A client fails the connection with `WebSocketError::MaskedFrame` and queues
  Close code 1002 when the server sends a masked frame, as RFC 6455 requires. It used
  to accept the frame and hand back the payload still masked.
- With the `smol` feature, HTTP/2 (RFC 8441) client handshakes no longer fail
  with `DispatchGone`. hyper's HTTP/2 tasks were spawned with `tokio::spawn`,
  which has no runtime to run on under smol.
- A connection sends a Close frame before failing on a message that breaks the
  protocol across frames: a continuation frame with no message to continue, a
  new message before the previous one ends, an expired fragment timeout, or text
  that is not UTF-8 with `with_utf8`. It used to return the error and send
  nothing, unlike errors in a single frame, which already close with a code.
- A read that fails on a single frame, such as one that is too large or has a
  reserved bit set, tries to write the Close frame before it returns the error.
  The Close used to stay queued until the next read, so a caller that dropped
  the connection on the error never sent it.
- With the `zlib` backend and context takeover, sending an empty message right
  after another message no longer hangs.
- A server negotiates permessage-deflate with a client that offers it several
  times, lists other extensions beside it, quotes a parameter value or splits
  `Sec-WebSocket-Extensions` across header lines. It used to turn compression
  off; it now answers the first offer it can honor.
- A server declines a permessage-deflate offer that RFC 7692 has it decline: a
  parameter the RFC does not define, a parameter given twice, a value the
  parameter does not allow, or a server window smaller than its compressor can
  use (8 bits with `zlib`, anything below 15 without it). Without `zlib` it used
  to accept a smaller window and compress with the full 32 KiB one anyway.
- Sending a message after a Close frame, including the automatic reply to the
  peer's Close, returns `WebSocketError::ConnectionClosed`. The message used to
  go out, which RFC 6455 forbids. A second Close frame is no longer sent.
- A server no longer sends `client_max_window_bits` to a client that did not
  offer it, which RFC 7692 forbids, so `with_client_max_window_bits` no longer
  limits such a client. An 8-bit window is written as `=8` instead of without
  its value.
- A client completes the handshake when the server's `Connection` header lists
  other options beside `Upgrade`, such as `keep-alive, Upgrade`, or is split
  across header lines, as RFC 6455 allows. It used to fail with
  `InvalidConnectionHeader`.
- At most 16 Pongs wait to be sent when the peer does not read them, and the
  oldest is dropped first, as RFC 6455, Section 5.5.3 allows. The queue used to
  grow with every Ping.
- A compressed message whose payload contains the deflate flush marker
  (`00 00 ff ff`) is no longer cut short, with the rest sent in the next message.
- Close and Pong frames over 125 bytes, RSV1 on control and continuation frames,
  and 64-bit lengths with the most significant bit set are rejected. A server
  rejects an unmasked frame before it reads the payload.
- The fragment timeout also applies when a control frame arrives between
  fragments.
- The Close frame sent after an error cuts the error text to the 123 bytes that
  fit. A long I/O error used to produce an oversized Close frame.
- An endpoint that has sent a Close frame no longer sends a second one when the
  peer's Close arrives. RFC 6455, Section 5.5.1 has only an endpoint that did
  not send a Close frame answer one.
- A Close frame with code 1014 (Bad Gateway) is accepted. It used to fail with
  `InvalidCloseCode`.

## [0.5.0] - 2026-10-22

Cuts the memory an idle connection holds. A server that imposes no context
takeover, shares a `DeflatePool` and uses 1 KiB buffers keeps about 2.5 KiB per
connection after one message each way, down from about 374 KiB with deflate.
See `benches/connection_memory.rs`.

### Breaking

- `DeflateOptions` gains `compression_threshold` and `pool`, and `Options` gains
  `write_buffer_capacity`. Struct literals that list every field need the new
  fields or `..Default::default()`.

### Added

- **`DeflatePool`** (`Options::with_deflate_pool`): directions that negotiated no
  context takeover borrow deflate state for one message and return it reset.
  Directions with context takeover never use the pool. Adds the
  `crossbeam-queue` dependency.
- **`Options::with_compression_threshold(size)`**: messages sent as one frame
  below `size` bytes go out uncompressed. Fragmented messages are always
  compressed. Default 0 keeps the previous behavior.
- **`Options::with_write_buffer_capacity(size)`**: initial size of the socket
  write buffer.

### Changed

- Deflate state is built on first use instead of at the handshake.
- `read_buffer_capacity` is now exact, so it can be set below 8 KiB.
- Read, write, fragment and deflate output buffers return to their usual size
  after a large message instead of keeping the largest size for the life of the
  connection.

## [0.4.x] - Previous Releases

### Added

- Native TLS client support is gated by `tls`, enabled by default alongside
  `rustls-ring`. Users with defaults disabled must enable `tls` to use
  `with_connector`. A native `wss://` connection without TLS or a connector now
  returns `TlsDisabled` or `MissingTlsConnector` before dialing.

#### Binding the client to a local address

- **`WebSocket::connect(url).with_local_address(ip)`**: Binds the TCP socket to a local
  address before connecting. Only resolved target addresses of the same kind, IPv4 or IPv6,
  as the local address are tried; a target with none of them fails with `AddrNotAvailable`.
  With `with_proxy`, the connection to the proxy is bound instead.

#### SOCKS5 proxy support (RFC 1928)

- **`WebSocket::connect(url).with_proxy(proxy)`**: Dials a SOCKS5 proxy and asks it to
  tunnel to the WebSocket host. Everything above the tunnel is unchanged, so a `wss://`
  connection still negotiates TLS with the target and the proxy sees only ciphertext.
  Works with the HTTP/1.1 and the HTTP/2 handshake alike.
- **`Proxy::socks5(url)`**: Builds the proxy from a URL. `socks5h://` sends the target
  hostname for the proxy to resolve, `socks5://` resolves it locally and sends an
  address, and `user:pass@` in the URL turns on RFC 1929 username/password
  authentication. A URL without a port uses 1080.
- **`WebSocketError::Socks5`**: A refusal from the proxy arrives as a typed
  `Socks5Error`, with the RFC 1928 reply code in `ReplyCode`, rather than as an opaque
  I/O error.
- No new feature flag and no new runtime dependency: the handshake is part of the native
  client.

#### WebSockets over HTTP/2 (RFC 8441)

- **New `http2` feature**: Carries WebSocket connections over a single HTTP/2 stream
  using extended CONNECT instead of the HTTP/1.1 `Upgrade` handshake. Only the handshake
  changes; framing, masking and permessage-deflate are unchanged.
  - Client: `WebSocket::connect(url).http_version(HttpVersion::Http2)`. HTTP/1.1 stays
    the default, so existing code is unaffected. There is no automatic negotiation:
    agreeing on `h2` over ALPN says the peer speaks HTTP/2, not that it implements RFC
    8441, and most deployments serve `h2` for ordinary requests while accepting
    WebSockets over HTTP/1.1 only. Asking for HTTP/2 against such a peer fails rather
    than silently downgrading.
  - Server: `WebSocket::upgrade` and `WebSocket::upgrade_with_options` detect extended
    CONNECT and take the HTTP/2 path, so one handler serves both versions. The hyper
    HTTP/2 server builder must have `enable_connect_protocol()` set.
  - The axum `IncomingUpgrade` extractor accepts both handshakes.
  - New error `ExtendedConnectNotSupported`.
  - See the `http2_client` and `http2_server` examples.

- **New `WebSocket::from_stream` and `WebSocket::from_stream_with_extensions`**: Wrap a
  stream that has already completed a handshake elsewhere. Available regardless of
  feature flags.

#### Streaming API

- **New `Streaming` type**: Low-level WebSocket API with manual fragment control
  - Provides direct access to WebSocket frames without automatic reassembly
  - Enables memory-efficient streaming of large messages
  - Supports streaming compression with partial flushes
  - Convert from `WebSocket` using `.into_streaming()`
  - See documentation for `Streaming` type for usage examples

#### Compression Enhancements

- **Streaming compression support**: Compress data incrementally without buffering entire messages
  - New `compress_streaming()` method on `Compressor` for partial flushes
  - Enables real-time compression of large payloads
  - Reduces memory usage for large messages

- **No-context-takeover support for streaming**: Reset compression context after each message in streaming mode
  - Ensures consistent memory usage across long-lived connections
  - Available for both `Compressor` and `Decompressor`

#### Configuration Options

- **`with_max_fragment_size(size)`**: Configure automatic fragmentation of outgoing messages
  - Messages exceeding this size are automatically split into fragments
  - Useful for controlling memory usage and latency

- **`with_backpressure_boundary(size)`**: Set backpressure boundary for write buffer
  - Prevents unbounded memory growth when sending large amounts of data
  - Enables flow control for high-throughput applications

- **Fragment timeout configuration**: Control timeout for incomplete fragmented message assembly
  - Protects against partial messages that never complete
  - Configurable via `with_fragment_timeout(duration)`

### Changed

- **Improved compression handling**: Compression now only applies to complete messages (FIN frames)
  - Fragmented messages handle compression at the message level, not per-fragment
  - More efficient and RFC-compliant behavior

- **WriteHalf simplification**: Removed role handling and compression from WriteHalf
  - Compression is now handled at the WebSocket layer
  - Cleaner separation of concerns

### Fixed

- **Compression context management**: Fixed issues with compression state across multiple messages
- **Autobahn test coverage**: Expanded test cases for better protocol compliance verification

## [0.3.1]

### Changed

- **Simplified WriteHalf**: Removed role parameter from WriteHalf implementation
- **Compression handling moved to WebSocket layer**: Compression now only applies to FIN text/binary frames
  - Fragment-level compression is managed at the message level
  - More efficient and correct implementation

### Fixed

- **Compression state management**: Fixed compression context handling for complete messages

### Documentation

- Updated upgrade guide with compression best practices
- Enhanced README with clearer compression examples

## [0.3.0]

### Added

#### Generic Stream Support

- **Generic `AsyncRead + AsyncWrite` support**: WebSocket now accepts any stream implementing tokio's async traits
  - Enables integration with other runtimes via adapters
  - Better flexibility for custom transport layers
  - Examples: `client_smol.rs`, `echo_server_smol.rs`

#### New Examples

- `examples/client_smol.rs`: Using yawc with the smol runtime
- `examples/echo_server_smol.rs`: Echo server with smol runtime
- `examples/streaming.rs`: Streaming large payloads efficiently
- `examples/auth_client.rs`: Authentication flow with custom headers

#### Configuration & Features

- **Fragment timeout support**: Configurable timeout for incomplete fragmented messages
  - New error: `WebSocketError::FragmentTimeout`
  - Configure via `Options::with_fragment_timeout()`

- **TCP_NODELAY support**: Disable Nagle's algorithm for lower latency
  - Configure via `Options::with_no_delay()`
  - Improves latency for small, frequent messages

- **Custom DNS resolution**: Support for custom DNS resolvers and TCP address override
  - Useful for testing and custom networking scenarios
  - See `examples/custom_dns.rs`

#### Compression Improvements

- **Improved compression context handling**: Better management of deflate compression contexts
  - Fixed edge cases in compression negotiation
  - Better handling of window bits with and without values
  - Improved zlib support with `zlib` feature flag

- **Compression test suite**: Extensive tests for compression edge cases
  - Tests for context takeover behavior
  - Fragmented compression tests
  - Stress tests with various data patterns

### Changed

#### Architecture Improvements

- **Fragment handling moved from ReadHalf to WebSocket**: More intuitive and RFC-compliant
  - Transparent fragmentation at the WebSocket level
  - Better separation of concerns
  - Improved testability

- **Simplified codec layer**: More efficient frame encoding/decoding
  - Proper role-based masking enforcement
  - Better buffer management
  - Reduced allocations

- **WebSocket layering improvements**: Cleaner separation between layers
  - Codec → ReadHalf → WebSocket hierarchy
  - Each layer has well-defined responsibilities
  - Better documentation of data flow

#### Code Quality

- **Removed FrameView dependency**: Unified on `Frame` type
  - Simpler API surface
  - Better performance
  - Less confusion about frame ownership

- **Buffer optimizations**: Reduced buffer allocations and copies
  - Payload stored as `Bytes` instead of `BytesMut`
  - Better use of zero-copy operations
  - Improved memory efficiency

#### WASM Improvements

- **Binary mode support for WASM**: Full support for binary WebSocket messages in WebAssembly
  - Previously only text mode was supported
  - Feature parity with native targets

### Breaking Changes

- **Reqwest updated to 0.13**: If using the `reqwest` feature, update your dependency
- **Removed `json` feature flag**: Add `serde_json` directly to dependencies if needed

### Fixed

- **Close frame handling**: Better validation and propagation of close frames
  - Distinguish between empty and malformed close reasons
  - Proper error propagation in `poll_next_frame`
  - Close frames are now exposed to users for custom handling

- **Compression bugs**: Fixed several issues with permessage-deflate
  - Fixed deflate stream suffix handling
  - Improved sync flush behavior
  - Better context takeover management

- **Windows compatibility**: Various fixes for Windows platform support
- **WASM test compatibility**: Tests properly skip on WASM targets
- **Masking bugs**: Fixed role-based frame masking for client/server

### Development

- **Improved Autobahn testing**: Better test scripts and coverage
  - More comprehensive fuzzing
  - Improved test reporting
  - Environment configuration support

- **Better benchmarking infrastructure**: Enhanced performance testing
  - See `benches/` directory for comparative benchmarks

### Documentation

- Enhanced inline documentation throughout the codebase
- Better examples covering common use cases
- Improved architecture documentation in README
- Migration guides updated

## [0.2.0]

### Breaking Changes

#### API Changes

- **Removed `FrameView` type**: The `FrameView` struct has been removed. All frame operations now use the unified `Frame` type.
  - **Migration**: Replace all `FrameView` usage with `Frame`. The API is mostly compatible.
  - See [UPGRADE_GUIDE.md](UPGRADE_GUIDE.md) for detailed migration steps.

- **Frame fields are now private**: Direct field access on `Frame` is no longer possible.
  - **Migration**: Use accessor methods instead:
    - `frame.opcode()` instead of `frame.opcode`
    - `frame.payload()` instead of `frame.payload`
    - `frame.is_fin()` instead of `frame.fin`
    - `frame.into_parts()` to destructure into `(OpCode, bool, Bytes)`

- **Removed `logging` feature flag**: Logging is now always available via the `log` crate.
  - **Migration**: Remove `logging` from your feature flags. The `log` dependency is now unconditional.

- **Removed `json` feature flag**: JSON support via `serde_json` is no longer a built-in feature.
  - **Migration**: Add `serde_json` directly to your dependencies if needed. The feature didn't provide significant value over direct usage.

#### Dependency Updates

- **Updated `reqwest` to 0.13** (from 0.12)
  - **Migration**: If using the `reqwest` feature, update your `reqwest` dependency to 0.13.x
  - Note: reqwest 0.13 has its own breaking changes; consult their changelog if you use reqwest directly.

### Added

#### Runtime Support

- **Multi-runtime support**: yawc can now work with async runtimes other than tokio (smol, async-std, etc.)
  - Added `smol` feature flag for smol runtime examples
  - Provided adapter pattern for integrating with other runtimes
  - See new examples: `client_smol.rs`, `echo_server_smol.rs`

#### New Examples

- `examples/client_smol.rs`: Complete example of using yawc with the smol runtime
- `examples/echo_server_smol.rs`: Echo server implementation using smol runtime
- `examples/fragmented_messages.rs`: Demonstration of handling fragmented WebSocket messages
- `examples/streaming.rs`: Example of streaming large payloads efficiently
- `examples/auth_client.rs`: Authentication flow example with custom headers

#### Performance & Benchmarking

- **New benchmarking suite** in `benches/` directory
  - Comparative benchmarks against fastwebsockets, uWebSockets, and tokio-tungstenite
  - Load testing tool (`load_test.c`) for stress testing
  - Automated benchmark runner with visualization (`run.js`)
  - See `benches/README.md` for usage instructions

- **SIMD optimizations for masking operations**
  - Improved performance for frame masking/unmasking using SIMD when available
  - Automatic fallback to scalar implementation

#### New Features

- **Fragment timeout support**: Configurable timeout for fragmented message assembly
  - Protects against incomplete fragmented messages that never complete
  - New error: `WebSocketError::FragmentTimeout`

- **Improved Frame API**:
  - `Frame::with_fin(bool)` - Builder method to set FIN bit
  - `Frame::continuation(payload)` - Create continuation frames
  - `frame.as_str()` - Safe conversion to &str for text frames
  - `frame.close_code()` - Extract close code from close frames
  - `frame.close_reason()` - Extract close reason from close frames
  - `frame.into_parts()` - Destructure into `(OpCode, bool, Bytes)`

- **Enhanced documentation**:
  - Added comprehensive `MIGRATION.md` guide for migrating from tokio-tungstenite
  - Expanded API documentation with more examples
  - Added architecture diagrams in README
  - Better inline documentation for complex operations

#### WASM Improvements

- **Binary mode support for WebAssembly**: WASM target now supports both text and binary messages
  - Previously only text (UTF-8) mode was supported
  - Full feature parity with native targets for message types

### Changed

#### Architecture Improvements

- **Refactored native module** into cleaner sub-modules:
  - `native/builder.rs` - Connection builder pattern
  - `native/mod.rs` - Core WebSocket implementation
  - `native/options.rs` - Configuration options
  - `native/split.rs` - Split read/write implementation
  - `native/upgrade.rs` - HTTP upgrade handling
  - Total: ~2,900 lines moved from single file to organized modules

- **Improved layered architecture**:
  - Clearer separation between codec, fragment assembly, and protocol layers
  - Better documentation of data flow through layers
  - See README.md for architecture diagram

- **Fragment handling moved from ReadHalf to WebSocket**:
  - More intuitive API - fragmentation is now transparent at the WebSocket level
  - Better alignment with RFC 6455 specification
  - Improved testability

#### Code Quality

- **Simplified decoder implementation**:
  - More efficient frame parsing
  - Better error messages
  - Reduced allocations

- **Enhanced UTF-8 validation**:
  - Optional SIMD-accelerated UTF-8 validation with `simd` feature
  - Better error reporting for invalid UTF-8 sequences

- **Improved compression handling**:
  - More robust permessage-deflate implementation
  - Better handling of context takeover settings
  - Fixed edge cases in compression negotiation

### Fixed

- **Windows compatibility issues**: Various fixes for Windows platform support
- **WASM test handling**: Properly skip platform-specific tests on WASM targets
- **Close frame validation**: Better validation of close codes and reasons
- **Compression edge cases**: Fixed issues with compressed fragmented messages
- **Connection upgrade robustness**: More reliable HTTP upgrade handshake handling

### Development

- **Added development dependencies**:
  - `console-subscriber` for tokio-console debugging
  - `criterion` for benchmarking
  - `anyhow` for better error handling in examples
  - Additional dependencies for comprehensive testing

- **Improved CI/CD**:
  - Updated GitHub Actions workflows
  - Better test coverage
  - Autobahn test suite integration

### Documentation

- Added `MIGRATION.md` with comprehensive migration guide from tokio-tungstenite
- Enhanced README with:
  - Runtime support section
  - Architecture diagram
  - Performance considerations
  - Better feature flag documentation
- Improved inline documentation throughout the codebase
- Added more examples covering common use cases

### Removed

- `FrameView` type (see Breaking Changes)
- `logging` feature flag (now always enabled via `log` crate)
- `json` feature flag (use `serde_json` directly instead)
- Dead code and unused internal utilities
- Backwards compatibility shims from earlier versions

---

## [0.1.x] - Previous Releases

For changes in 0.1.x releases, please see the git history. The 0.2.0 release represents a significant refactoring and improvement of the codebase.

---

## Migration Guide

For detailed migration instructions from 0.1.x to 0.2.0, see [UPGRADE_GUIDE.md](UPGRADE_GUIDE.md).

For migration from tokio-tungstenite, see [MIGRATION.md](MIGRATION.md).
