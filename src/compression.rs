use std::io;

use bytes::{BufMut, Bytes, BytesMut};
use flate2::{FlushCompress, FlushDecompress, Status};

use nom::{
    bytes::complete::{tag, take_while1},
    character::complete::{digit1, space0},
    combinator::opt,
    sequence::{pair, preceded},
    IResult, Parser,
};

use crate::{frame::take_output, CompressionLevel, DeflateOptions, Role, WebSocketError};

mod offer;
mod pool;

pub use pool::DeflatePool;

static PERMESSAGE_DEFLATE: &str = "permessage-deflate";

/// Handler for permessage-deflate negotiation in WebSocket connections.
///
/// `WebSocketExtensions` facilitates the negotiation of compression parameters between
/// the client and server during a WebSocket handshake. Compression parameters are negotiated
/// based on compatibility with the other party's settings, where:
/// - A server will typically accept the client’s parameters if compatible with its own settings.
/// - A client will accept the server's parameters as specified.
///
/// The permessage-deflate extension provides options such as window size and context takeover
/// for both server and client. By default, these values are unset or set to conservative defaults,
/// and can be modified through [`DeflateOptions`].
#[derive(Debug, Clone, Default)]
pub struct WebSocketExtensions {
    pub(super) server_max_window_bits: Option<Option<u8>>,
    pub(super) client_max_window_bits: Option<Option<u8>>,
    pub(super) server_no_context_takeover: bool,
    pub(super) client_no_context_takeover: bool,
}

impl WebSocketExtensions {
    /// Reads the `Sec-WebSocket-Extensions` header out of a handshake response.
    ///
    /// A missing header and one that fails to parse are both treated as "nothing
    /// negotiated": the peer offered nothing this side can act on, and the connection
    /// proceeds without extensions rather than failing. Both client handshake paths,
    /// HTTP/1.1 and HTTP/2, read the server's answer this way. A server reads the client's
    /// offers with [`WebSocketExtensions::offers`] instead, which takes every offer.
    pub(crate) fn from_headers(headers: &hyper::HeaderMap) -> Option<Self> {
        headers
            .get(hyper::header::SEC_WEBSOCKET_EXTENSIONS)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.parse().ok())
    }

    /// Resolves what a server should answer with, given the client's offers, most
    /// preferred first.
    ///
    /// Compression is only negotiated when both sides want it: a client that offered
    /// nothing gets nothing, and a server with compression disabled ignores whatever was
    /// offered. Otherwise the server answers the first offer it can honor, merged with its
    /// own settings, and declines the rest.
    ///
    /// An offer may limit the window the server compresses with, and accepting it means
    /// keeping to that limit (RFC 7692, Section 7.1.2.1). zlib's raw deflate has no 8-bit
    /// window and the default backend always uses the full 32 KiB one, so an offer asking
    /// for less than this side's compressor can do is declined.
    pub(crate) fn agree(server: Option<&DeflateOptions>, offers: &[Self]) -> Option<Self> {
        #[cfg(feature = "zlib")]
        let smallest_window = *WINDOW_BITS.start();
        #[cfg(not(feature = "zlib"))]
        let smallest_window = *WINDOW_BITS.end();

        let server = server?;
        offers
            .iter()
            .find(|offer| {
                !matches!(offer.server_max_window_bits, Some(Some(bits)) if bits < smallest_window)
            })
            .map(|offer| server.merge(offer))
    }
}

impl<'a> From<&'a DeflateOptions> for WebSocketExtensions {
    /// Converts [`DeflateOptions`] into `WebSocketExtensions`, configuring the extensions
    /// for negotiation based on the specified compression settings.
    fn from(value: &'a DeflateOptions) -> Self {
        Self {
            #[cfg(feature = "zlib")]
            server_max_window_bits: value.server_max_window_bits.map(Some),
            #[cfg(not(feature = "zlib"))]
            server_max_window_bits: None,
            #[cfg(feature = "zlib")]
            client_max_window_bits: value.client_max_window_bits.map(Some),
            #[cfg(not(feature = "zlib"))]
            client_max_window_bits: None,
            server_no_context_takeover: value.server_no_context_takeover,
            client_no_context_takeover: value.client_no_context_takeover,
        }
    }
}

impl std::fmt::Display for WebSocketExtensions {
    /// Formats the `WebSocketExtensions` parameters as a permessage-deflate string
    /// for use in the WebSocket handshake headers.
    ///
    /// The output string includes any applicable `server_max_window_bits`, `client_max_window_bits`,
    /// `server_no_context_takeover`, and `client_no_context_takeover` options.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{PERMESSAGE_DEFLATE}")?;

        for (name, bits) in [
            ("server_max_window_bits", self.server_max_window_bits),
            ("client_max_window_bits", self.client_max_window_bits),
        ] {
            match bits {
                Some(Some(bits)) if NEGOTIABLE_WINDOW_BITS.contains(&bits) => {
                    write!(f, "; {name}={bits}")?;
                }
                Some(_) => write!(f, "; {name}")?,
                None => {}
            }
        }

        if self.server_no_context_takeover {
            write!(f, "; server_no_context_takeover")?;
        }
        if self.client_no_context_takeover {
            write!(f, "; client_no_context_takeover")?;
        }

        Ok(())
    }
}

impl WebSocketExtensions {
    /// Parses a permessage-deflate extension string to configure `WebSocketExtensions`.
    ///
    /// This method takes an input string from a WebSocket handshake header and parses it
    /// to set parameters for `client_no_context_takeover`, `server_no_context_takeover`,
    /// `server_max_window_bits`, and `client_max_window_bits`. It will ignore unrecognized
    /// keys.
    fn parse(input: &str) -> Result<Self, nom::Err<nom::error::Error<&str>>> {
        let mut this = Self::default();
        let (mut input, _) = tag(PERMESSAGE_DEFLATE)(input)?;

        while !input.is_empty() {
            let (remaining, (key, value)) = Self::parse_extension(input)?;
            match key {
                "client_no_context_takeover" => {
                    this.client_no_context_takeover = true;
                }
                "server_no_context_takeover" => {
                    this.server_no_context_takeover = true;
                }
                "server_max_window_bits" => {
                    this.server_max_window_bits = Some(value.and_then(|v| v.parse().ok()));
                }
                "client_max_window_bits" => {
                    this.client_max_window_bits = Some(value.and_then(|v| v.parse().ok()));
                }
                _ => {}
            }

            input = remaining;
        }

        Ok(this)
    }

    /// Parses a single extension parameter from the input string.
    ///
    /// This method identifies key-value pairs in the form `key=value` and returns both
    /// the key and an optional value if it exists. The method handles spaces around
    /// both the semicolon separator and equals sign.
    fn parse_extension(input: &str) -> IResult<&str, (&str, Option<&str>)> {
        // ; server_no_context_takeover
        let mut parser = preceded(
            // allow strings preceded by spaces
            preceded(space0, tag(";")),
            preceded(
                space0,
                pair(
                    take_while1(|c: char| c.is_alphanumeric() || c == '_'),
                    opt(preceded(
                        // allow space precedence before the `=`
                        preceded(space0, tag("=")),
                        preceded(space0, opt(digit1)),
                    )),
                ),
            ),
        );

        parser
            .parse(input)
            .map(|(key, (key2, value))| (key, (key2, value.flatten())))
    }
}

/// Parses the permessage-deflate extension from the `Sec-WebSocket-Extensions` header.
///
/// This implementation of `FromStr` for `WebSocketExtensions` enables parsing directly from
/// a header string to configure compression settings for WebSocket connections.
impl std::str::FromStr for WebSocketExtensions {
    type Err = String;

    fn from_str(input: &str) -> Result<Self, Self::Err> {
        Self::parse(input).map_err(|err| err.to_string())
    }
}

/// Deflate settings for one direction of a connection.
///
/// Which of the negotiated `client_*`/`server_*` values end up here depends on the role,
/// and that mapping is applied once in [`CompressionConfig::resolve`], so nothing
/// downstream has to reason about it again.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct HalfConfig {
    /// Reset the dictionary after every message.
    no_context_takeover: bool,
    /// LZ77 window size, already clamped to the range deflate accepts.
    window_bits: Option<u8>,
}

/// The window sizes deflate accepts. Peers may negotiate values outside this range, and
/// the RFC 7692 lower bound of 8 is not usable with every backend.
pub(crate) const WINDOW_BITS: std::ops::RangeInclusive<u8> = 9..=15;

/// The window sizes RFC 7692 lets an offer or a response name (Section 7.1.2).
pub(crate) const NEGOTIABLE_WINDOW_BITS: std::ops::RangeInclusive<u8> = 8..=15;

/// Resolved permessage-deflate configuration for a connection.
///
/// Built once at handshake time from the negotiated extension parameters, with the role
/// already applied, so the read and write paths just use `incoming`/`outgoing`.
#[derive(Clone, Debug)]
pub(crate) struct CompressionConfig {
    level: CompressionLevel,
    /// Settings for the direction we compress.
    outgoing: HalfConfig,
    /// Settings for the direction we decompress.
    incoming: HalfConfig,
    /// Shared state for directions without context takeover.
    pool: Option<DeflatePool>,
    /// Output up to this size is split off and its buffer reused.
    retained_output: usize,
}

impl CompressionConfig {
    /// Resolves the negotiated extension parameters into per-direction settings.
    ///
    /// Returns `Ok(None)` when permessage-deflate was not negotiated.
    ///
    /// # Errors
    ///
    /// Returns [`WebSocketError::CompressionNotSupported`] when the peer negotiated the
    /// extension but this side never offered compression. For a client that is the
    /// RFC 6455, Section 4.1 case of a server returning an extension the client did not
    /// ask for, which the client must fail on.
    pub(crate) fn resolve(
        extensions: Option<&WebSocketExtensions>,
        options: Option<&DeflateOptions>,
        retained: Option<usize>,
        role: Role,
    ) -> crate::Result<Option<Self>> {
        let Some(extensions) = extensions else {
            return Ok(None);
        };

        let Some(options) = options else {
            return Err(WebSocketError::CompressionNotSupported);
        };

        let clamp = |bits: Option<Option<u8>>| {
            bits.flatten()
                .map(|bits| bits.clamp(*WINDOW_BITS.start(), *WINDOW_BITS.end()))
        };

        let client = HalfConfig {
            no_context_takeover: extensions.client_no_context_takeover,
            window_bits: clamp(extensions.client_max_window_bits),
        };
        let server = HalfConfig {
            no_context_takeover: extensions.server_no_context_takeover,
            window_bits: clamp(extensions.server_max_window_bits),
        };

        // A peer compresses with its own settings and decompresses with the other side's.
        let (outgoing, incoming) = match role {
            Role::Client => (client, server),
            Role::Server => (server, client),
        };

        Ok(Some(Self {
            level: options.level,
            outgoing,
            incoming,
            pool: options.pool.clone(),
            retained_output: retained.unwrap_or(0).max(OUTPUT_CAPACITY),
        }))
    }

    /// Builds the compressor for the direction this side writes.
    pub(crate) fn compressor(&self) -> Compressor {
        let mut compressor = Compressor::new(self.level, self.outgoing);
        compressor.retained_output = self.retained_output;
        if self.outgoing.no_context_takeover {
            compressor.pool = self.pool.clone();
        }
        compressor
    }

    /// Builds the decompressor for the direction this side reads.
    pub(crate) fn decompressor(&self) -> Decompressor {
        let mut decompressor = Decompressor::new(self.incoming);
        decompressor.retained_output = self.retained_output;
        if self.incoming.no_context_takeover {
            decompressor.pool = self.pool.clone();
        }
        decompressor
    }
}

/// Compresses WebSocket payloads with permessage-deflate.
///
/// In no-context-takeover mode the dictionary is reset after each message, lowering
/// memory use at the cost of compression ratio.
///
/// The deflate state is built on the first call to [`Compressor::compress`], so a
/// connection that never sends a compressed message never pays for it. With a pool,
/// it is borrowed for each message instead and returned once the message is done.
pub struct Compressor {
    deflate: Option<Deflate>,
    level: CompressionLevel,
    config: HalfConfig,
    pool: Option<DeflatePool>,
    retained_output: usize,
}

impl Compressor {
    /// Creates a compressor for one direction of a connection.
    fn new(level: CompressionLevel, config: HalfConfig) -> Self {
        Self {
            deflate: None,
            level,
            config,
            pool: None,
            retained_output: OUTPUT_CAPACITY,
        }
    }

    /// Compresses the given input data and returns the compressed output.
    ///
    /// # Parameters
    /// - `input`: The data slice to compress.
    /// - `flush`: Whether to flush the compressor (typically true for final frames).
    pub fn compress(&mut self, input: &[u8], flush: bool) -> io::Result<Bytes> {
        let deflate = self.deflate.get_or_insert_with(|| {
            self.pool
                .as_ref()
                .and_then(|pool| pool.take_deflate(self.level, self.config.window_bits))
                .unwrap_or_else(|| Deflate::new(self.level, self.config.window_bits))
        });
        deflate.retained_output = self.retained_output;
        let res = deflate.compress(input, flush);
        if flush && self.config.no_context_takeover {
            deflate.reset();
            // State that failed mid-message is not handed to another connection.
            if let Some(pool) = self.pool.as_ref().filter(|_| res.is_ok()) {
                if let Some(deflate) = self.deflate.take() {
                    pool.put_deflate(self.config.window_bits, deflate);
                }
            }
        }
        res
    }
}

/// A Deflate compressor for WebSocket payloads, supporting both contextual and no-context-takeover compression.
///
/// `Deflate` wraps around the `flate2` library, providing efficient compression with configurable compression levels
/// and optional window bits (when `zlib` feature is enabled). It maintains an internal output buffer and handles
/// streaming compression, allowing for both contextual compression (where the compression dictionary is retained across frames)
/// and no-context-takeover mode (where the dictionary is reset after each frame).
struct Deflate {
    output: BytesMut,
    compress: flate2::Compress,
    /// The level `compress` was built with, so a pool only reuses matching state.
    level: CompressionLevel,
    /// See [`take_output`].
    retained_output: usize,
}

impl Deflate {
    /// Creates a new `Deflate` compressor with the specified compression level.
    ///
    /// Only the `zlib` backends take a window size; the default backend always uses
    /// 15 bits.
    fn new(level: CompressionLevel, window_bits: Option<u8>) -> Self {
        let compress = match window_bits {
            #[cfg(feature = "zlib")]
            Some(window_bits) => flate2::Compress::new_with_window_bits(level, false, window_bits),
            #[cfg(not(feature = "zlib"))]
            Some(_) => flate2::Compress::new(level, false),
            None => flate2::Compress::new(level, false),
        };
        Self {
            output: BytesMut::with_capacity(OUTPUT_CAPACITY),
            compress,
            level,
            retained_output: OUTPUT_CAPACITY,
        }
    }

    /// Resets the compression dictionary, for no-context-takeover mode.
    fn reset(&mut self) {
        self.compress.reset();
    }

    /// Compresses input data while maintaining compression context across frames.
    fn compress(&mut self, mut input: &[u8], flush: bool) -> io::Result<Bytes> {
        while !input.is_empty() {
            let consumed = self.write(input)?;
            input = &input[consumed..];
        }

        if flush {
            self.flush()
        } else {
            // Return buffered data without flushing
            Ok(take_output(&mut self.output, self.retained_output))
        }
    }

    /// Writes a chunk of data to the output buffer during compression.
    fn write(&mut self, input: &[u8]) -> io::Result<usize> {
        let output = &mut self.output;
        let compressor = &mut self.compress;

        let dst = chunk(output);

        let before_out = compressor.total_out();
        let before_in = compressor.total_in();

        // partially flush the buffer
        let status = compressor.compress(input, dst, flate2::FlushCompress::Partial);

        let written = (compressor.total_out() - before_out) as usize;
        let consumed = (compressor.total_in() - before_in) as usize;

        unsafe { output.advance_mut(written) };

        match status {
            Ok(Status::Ok) => Ok(consumed),
            Ok(Status::StreamEnd | Status::BufError) | Err(..) => {
                Err(invalid_input("corrupt deflate stream"))
            }
        }
    }

    /// Flushes the compressor, syncing any pending data and returning the accumulated output buffer.
    ///
    /// A payload can contain the flush marker, so the end of the output does not tell
    /// whether the flush is done. The compressor has more to write only when it filled
    /// the space it was given.
    fn flush(&mut self) -> io::Result<Bytes> {
        loop {
            // A sync flush may only write out what the compressor still holds, without
            // reaching the marker, so empty it first. This also lets zlib write a
            // marker for an empty message, which it skips right after another sync flush.
            while self.fills_output(FlushCompress::None)? {}

            if !self.fills_output(FlushCompress::Sync)? {
                break;
            }
        }

        // RFC 7692, Section 7.2.1: the marker that ends the message is not sent.
        let output = &mut self.output;
        if !output.ends_with(&FLUSH_MARKER) {
            return Err(invalid_input("deflate flush ended without its marker"));
        }
        output.truncate(output.len() - FLUSH_MARKER.len());

        Ok(take_output(output, self.retained_output))
    }

    /// Runs the compressor without input. Returns whether it filled the space it was
    /// given, in which case it may hold more output.
    fn fills_output(&mut self, flush: FlushCompress) -> io::Result<bool> {
        let dst = chunk(&mut self.output);
        let available = dst.len();
        let before_out = self.compress.total_out();

        self.compress
            .compress(&[], dst, flush)
            .map_err(|err| invalid_input(format!("Compression error: {err}")))?;

        let written = (self.compress.total_out() - before_out) as usize;
        // SAFETY: The compressor initialized `written` bytes in the spare capacity.
        unsafe { self.output.advance_mut(written) };
        Ok(written == available)
    }
}

/// The end of the empty stored block that a sync flush writes.
const FLUSH_MARKER: [u8; 4] = [0x0, 0x0, 0xff, 0xff];

fn invalid_input(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message.into())
}

/// The output buffer a compressor or decompressor starts with.
const OUTPUT_CAPACITY: usize = 1024;

/// Returns a mutable slice to the next available chunk of memory in the BytesMut buffer.
///
/// This function ensures that there's always at least 1024 bytes available in the returning byte slice.
fn chunk(output: &mut BytesMut) -> &mut [u8] {
    // always ensure there's 1024 bytes available
    if output.capacity() - output.len() < 1024 {
        output.reserve(1024);
    }

    let uninitbuf = output.spare_capacity_mut();
    unsafe { &mut *(uninitbuf as *mut [std::mem::MaybeUninit<u8>] as *mut [u8]) }
}

fn inflate_chunk(output: &mut BytesMut, max_output_size: usize) -> crate::Result<&mut [u8]> {
    if output.len() >= max_output_size {
        return Err(WebSocketError::FrameTooLarge);
    }
    let remaining = max_output_size - output.len();
    let dst = chunk(output);
    let len = dst.len().min(remaining);
    Ok(&mut dst[..len])
}

/// Decompresses WebSocket payloads compressed with permessage-deflate.
///
/// In no-context-takeover mode the dictionary is reset after each message, matching a
/// peer that compresses the same way.
///
/// The inflate state is built on the first call to [`Decompressor::decompress`], so a
/// connection that never receives a compressed frame never pays for it.
pub struct Decompressor {
    inflate: Option<Inflate>,
    config: HalfConfig,
    pool: Option<DeflatePool>,
    retained_output: usize,
}

impl Decompressor {
    /// Creates a decompressor for one direction of a connection.
    fn new(config: HalfConfig) -> Self {
        Self {
            inflate: None,
            config,
            pool: None,
            retained_output: OUTPUT_CAPACITY,
        }
    }

    /// Decompresses a compressed data frame.
    ///
    /// `stream_end` marks the final frame of a message, which triggers the handling
    /// permessage-deflate requires (the 4-byte suffix, and the dictionary reset in
    /// no-context-takeover mode).
    /// `max_output_size` is an exclusive bound on this frame's decompressed output.
    pub fn decompress(
        &mut self,
        input: &[u8],
        stream_end: bool,
        max_output_size: usize,
    ) -> crate::Result<Bytes> {
        let inflate = self.inflate.get_or_insert_with(|| {
            self.pool
                .as_ref()
                .and_then(|pool| pool.take_inflate(self.config.window_bits))
                .unwrap_or_else(|| Inflate::new(self.config.window_bits))
        });
        inflate.retained_output = self.retained_output;
        let res = inflate.decompress(input, stream_end, max_output_size);
        if res.is_err() {
            inflate.output = BytesMut::new();
        }
        if stream_end && self.config.no_context_takeover {
            inflate.reset();
            // State that failed mid-message is not handed to another connection.
            if let Some(pool) = self.pool.as_ref().filter(|_| res.is_ok()) {
                if let Some(inflate) = self.inflate.take() {
                    pool.put_inflate(self.config.window_bits, inflate);
                }
            }
        }
        res
    }
}

/// An inflater for decompressing WebSocket payloads using the Deflate algorithm.
///
/// `Inflate` is designed for WebSocket permessage-deflate decompression, supporting both contextual
/// decompression and no-context-takeover mode. It utilizes the `flate2` crate to handle the decompression
/// process and provides internal buffering for efficient streaming decompression.
struct Inflate {
    output: BytesMut,
    decompress: flate2::Decompress,
    /// Set when the peer terminated the deflate stream with a final block (BFINAL=1).
    ///
    /// Once that happens the inflater cannot consume any more input, so the remaining
    /// bytes are dropped and the context is reset before the next message.
    stream_ended: bool,
    /// See [`take_output`].
    retained_output: usize,
}

impl Inflate {
    /// Creates a new `Inflate` instance.
    ///
    /// Only the `zlib` backends take a window size; the default backend always uses
    /// 15 bits.
    fn new(window_bits: Option<u8>) -> Self {
        let decompress = match window_bits {
            #[cfg(feature = "zlib")]
            Some(window_bits) => flate2::Decompress::new_with_window_bits(false, window_bits),
            #[cfg(not(feature = "zlib"))]
            Some(_) => flate2::Decompress::new(false),
            None => flate2::Decompress::new(false),
        };
        Self {
            output: BytesMut::with_capacity(OUTPUT_CAPACITY),
            decompress,
            stream_ended: false,
            retained_output: OUTPUT_CAPACITY,
        }
    }

    /// Resets the decompression dictionary, for no-context-takeover mode.
    fn reset(&mut self) {
        self.decompress.reset(false);
        self.stream_ended = false;
    }

    /// Decompresses input data while maintaining decompression context across frames.
    fn decompress(
        &mut self,
        input: &[u8],
        stream_end: bool,
        max_output_size: usize,
    ) -> crate::Result<Bytes> {
        if max_output_size == 0 {
            return Err(WebSocketError::FrameTooLarge);
        }
        self.write(input, max_output_size)?;

        if stream_end {
            // Add the required 4-byte suffix as per RFC 7692, Section 7.2.2.
            // A peer that already closed the stream with a final block does not need it,
            // and feeding it would be rejected by the inflater anyway.
            if !self.stream_ended {
                self.write(&[0x0, 0x0, 0xff, 0xff], max_output_size)?;
            }

            let out = self.flush(max_output_size)?;

            // The stream is unusable once the peer sent a final block, so start fresh.
            // Such a peer is effectively running with no context takeover.
            if self.stream_ended {
                self.reset();
            }

            Ok(out)
        } else {
            Ok(take_output(&mut self.output, self.retained_output))
        }
    }

    /// Writes compressed input data to the output buffer during decompression.
    fn write(&mut self, mut input: &[u8], max_output_size: usize) -> crate::Result<()> {
        let output = &mut self.output;
        let decompressor = &mut self.decompress;
        let mut stream_ended = false;

        while !input.is_empty() {
            let dst = inflate_chunk(output, max_output_size)?;

            let before_out = decompressor.total_out();
            let before_in = decompressor.total_in();

            let status = decompressor.decompress(input, dst, FlushDecompress::None);

            let read = (decompressor.total_out() - before_out) as usize;
            let consumed = (decompressor.total_in() - before_in) as usize;

            // SAFETY: The decompressor initialized `read` bytes in the spare capacity.
            unsafe { output.advance_mut(read) };
            if output.len() >= max_output_size {
                return Err(WebSocketError::FrameTooLarge);
            }

            input = &input[consumed..];

            match status {
                // The peer closed the deflate stream with a final block. Nothing after it can
                // be consumed, so stop instead of looping forever over the leftover bytes.
                Ok(Status::StreamEnd) => {
                    stream_ended = true;
                    break;
                }
                Ok(Status::Ok | Status::BufError) => {}
                Err(..) => return Err(invalid_input("corrupt deflate stream").into()),
            }

            // Guard against any other state where the inflater makes no progress:
            // without this the loop would spin on the CPU until the process is killed.
            if consumed == 0 && read == 0 {
                return Err(invalid_input("deflate stream made no progress").into());
            }
        }

        self.stream_ended |= stream_ended;

        Ok(())
    }

    /// Flushes the decompressed data to the output buffer.
    fn flush(&mut self, max_output_size: usize) -> crate::Result<Bytes> {
        let output = &mut self.output;
        let decompressor = &mut self.decompress;
        let mut flush = FlushDecompress::Sync;

        loop {
            let dst = inflate_chunk(output, max_output_size)?;

            let before_out = decompressor.total_out();
            decompressor
                .decompress(&[], dst, flush)
                .map_err(|err| invalid_input(format!("Decompression error: {err}")))?;

            let written = (decompressor.total_out() - before_out) as usize;
            if written == 0 && flush == FlushDecompress::None {
                break Ok(take_output(output, self.retained_output));
            }

            // SAFETY: The decompressor initialized `written` bytes in the spare capacity.
            unsafe { output.advance_mut(written) };
            flush = FlushDecompress::None;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;

    use bytes::Bytes;
    use flate2::Compression;

    use crate::compression::{
        CompressionConfig, Compressor, Decompressor, Deflate, HalfConfig, Inflate, WINDOW_BITS,
    };
    use crate::{CompressionLevel, DeflateOptions, Role, WebSocketError};

    use super::WebSocketExtensions;

    const NO_CONTEXT: HalfConfig = HalfConfig {
        no_context_takeover: true,
        window_bits: None,
    };

    const CSV_ROW: &str = "timestamp,user_id,action,data,more_data,even_more_data,field1,field2,field3,field4,field5,field6,field7,field8,field9,field10";

    /// Sends each message through one compressor and decompressor pair.
    fn round_trip(config: HalfConfig, messages: &[&[u8]]) {
        let mut compressor = Compressor::new(Compression::default(), config);
        let mut decompressor = Decompressor::new(config);

        for (i, message) in messages.iter().enumerate() {
            let compressed = compressor.compress(message, true).unwrap();
            assert!(!compressed.is_empty(), "message {i}");
            let decompressed = decompressor
                .decompress(&compressed, true, usize::MAX)
                .unwrap();
            assert_eq!(decompressed.as_ref(), *message, "message {i}");
        }
    }

    /// Sends `fragments` as one message, flushing on the last, and returns what each
    /// fragment decompressed to.
    fn round_trip_fragments(
        compressor: &mut Compressor,
        decompressor: &mut Decompressor,
        fragments: &[&[u8]],
    ) -> Vec<Bytes> {
        let mut outputs = Vec::new();
        for (i, fragment) in fragments.iter().enumerate() {
            let is_final = i + 1 == fragments.len();
            let compressed = compressor.compress(fragment, is_final).unwrap();
            let decompressed = decompressor
                .decompress(&compressed, is_final, usize::MAX)
                .unwrap();
            outputs.push(decompressed);
        }
        assert_eq!(outputs.concat(), fragments.concat());
        outputs
    }

    /// Ends the deflate stream with a final block (BFINAL=1).
    fn finished(mut encoder: flate2::Compress, data: &[u8]) -> Vec<u8> {
        let mut out = vec![0u8; 256];
        encoder
            .compress(data, &mut out, flate2::FlushCompress::Finish)
            .expect("compression failed");
        out.truncate(encoder.total_out() as usize);
        out
    }

    #[test]
    fn test_parse_extensions() {
        // Input, then the server and client window bits, then the server and client
        // no-context-takeover flags.
        let cases = [
            (
                "permessage-deflate; client_no_context_takeover; server_max_window_bits=7; client_max_window_bits=2; server_no_context_takeover",
                Some(Some(7)),
                Some(Some(2)),
                true,
                true,
            ),
            (
                "permessage-deflate; client_max_window_bits",
                None,
                Some(None),
                false,
                false,
            ),
            (
                "permessage-deflate; server_max_window_bits=",
                Some(None),
                None,
                false,
                false,
            ),
            (
                "permessage-deflate ; server_no_context_takeover",
                None,
                None,
                true,
                false,
            ),
            (
                "permessage-deflate  ; server_no_context_takeover  ;    server_max_window_bits  =    12",
                Some(Some(12)),
                None,
                true,
                false,
            ),
            (
                "permessage-deflate    ;     client_no_context_takeover    ;    server_max_window_bits    =    10",
                Some(Some(10)),
                None,
                false,
                true,
            ),
            (
                "permessage-deflate;client_no_context_takeover ;server_max_window_bits=10; client_max_window_bits = 15",
                Some(Some(10)),
                Some(Some(15)),
                false,
                true,
            ),
        ];

        for (input, server_bits, client_bits, server_no_context, client_no_context) in cases {
            let extensions = WebSocketExtensions::from_str(input).unwrap();
            assert_eq!(extensions.server_max_window_bits, server_bits, "{input}");
            assert_eq!(extensions.client_max_window_bits, client_bits, "{input}");
            assert_eq!(
                extensions.server_no_context_takeover, server_no_context,
                "{input}"
            );
            assert_eq!(
                extensions.client_no_context_takeover, client_no_context,
                "{input}"
            );
        }
    }

    #[test]
    fn test_parse_extensions_fail() {
        let res = WebSocketExtensions::from_str("foo, bar; baz=1");
        assert!(res.is_err());
        let res = WebSocketExtensions::from_str(
            "permessage-deflate; client_no_context_takeover server_max_window_bits=7",
        );
        assert!(res.is_err());
        let res = WebSocketExtensions::from_str(
            "permessage-deflate; server_max_window_bits=; client_no_context_takeover",
        );
        assert!(res.is_ok());
    }

    #[test]
    fn test_websocket_extensions_to_string() {
        let mut extensions = WebSocketExtensions {
            client_no_context_takeover: true,
            ..Default::default()
        };
        extensions.server_max_window_bits = Some(Some(15));
        let formatted = extensions.to_string();
        assert_eq!(
            formatted,
            "permessage-deflate; server_max_window_bits=15; client_no_context_takeover"
        );
    }

    /// Without `zlib` the window size is ignored, so every case runs in both builds.
    #[test]
    fn test_initial_output_capacity() {
        let deflate = Deflate::new(Compression::default(), Some(15));
        assert_eq!(deflate.output.capacity(), 1024);
        assert_eq!(Inflate::new(None).output.capacity(), 1024);
        assert_eq!(Inflate::new(Some(15)).output.capacity(), 1024);
    }

    #[test]
    fn test_decompress_with_context() {
        let mut deflate = Deflate::new(Compression::default(), None);
        let data = b"test data";
        let compressed = deflate.compress(data, true).expect("Compression failed");
        assert!(!compressed.is_empty());

        let mut inflate = Inflate::new(None);
        let decompressed = inflate
            .decompress(&compressed, true, usize::MAX)
            .expect("Decompression failed");
        assert_eq!(decompressed.as_ref(), &data[..]);
    }

    #[test]
    fn test_decompress_no_context() {
        let mut deflate = Deflate::new(Compression::default(), None);
        let data = b"test data";
        let compressed = deflate.compress(data, true).expect("Compression failed");
        deflate.reset();
        assert!(!compressed.is_empty());

        let mut inflate = Inflate::new(None);
        let decompressed = inflate
            .decompress(&compressed, true, usize::MAX)
            .expect("Decompression failed");
        assert_eq!(decompressed.as_ref(), &data[..]);
    }

    #[test]
    fn test_decompressor_no_context_takeover() {
        round_trip(NO_CONTEXT, &[b"sample data"]);
    }

    #[test]
    fn test_large_data_compression_and_decompression() {
        let large_data = vec![1u8; 1024 * 1024]; // 1 MB of data
        round_trip(HalfConfig::default(), &[&large_data]);
    }

    /// GitHub issue #7: compression failed after 2-5 messages with long repeated data.
    #[test]
    fn test_multiple_large_messages_compression_issue_reproduction() {
        let data = CSV_ROW.repeat(100);
        round_trip(HalfConfig::default(), &[data.as_bytes(); 10]);
    }

    #[test]
    fn test_no_context_takeover_multiple_messages() {
        let data = CSV_ROW.repeat(100);
        round_trip(NO_CONTEXT, &[data.as_bytes(); 10]);
    }

    #[test]
    fn test_no_context_takeover_multiple_messages_large() {
        let data = CSV_ROW.repeat(100_000);
        round_trip(NO_CONTEXT, &[data.as_bytes(); 10]);
    }

    #[test]
    fn test_detailed_compression_with_suffix_inspection() {
        let data = CSV_ROW.repeat(50);
        round_trip(HalfConfig::default(), &[data.as_bytes(); 5]);
    }

    #[test]
    fn test_random_data_compression_and_decompression() {
        // Generate pseudo-random data deterministically for repeatable tests
        let data_len = 10_000i32;
        let data: Vec<u8> = (0..data_len)
            .map(|i| ((i.wrapping_mul(1234567).wrapping_add(987654321)) % 256) as u8)
            .collect();
        round_trip(HalfConfig::default(), &[&data]);
    }

    /// Same as the tests above, without the `Compressor` and `Decompressor` wrappers.
    #[test]
    fn test_raw_deflate_compression_sequence() {
        let data = CSV_ROW.repeat(50);
        let mut deflate = Deflate::new(Compression::default(), None);
        let mut inflate = Inflate::new(None);

        for i in 1..=5 {
            let compressed = deflate.compress(data.as_bytes(), true).unwrap();
            let decompressed = inflate.decompress(&compressed, true, usize::MAX).unwrap();
            assert_eq!(decompressed.as_ref(), data.as_bytes(), "message {i}");
        }
    }

    /// The data pattern from GitHub issue #7, which failed after 2-5 messages.
    #[test]
    fn test_github_issue_7_exact_reproduction() {
        let data = "long repeated string of CSV-like data".repeat(500);
        round_trip(HalfConfig::default(), &[data.as_bytes(); 7]);
    }

    #[test]
    fn test_extremely_repetitive_data() {
        let data = "A".repeat(10000);
        round_trip(HalfConfig::default(), &[data.as_bytes(); 8]);
    }

    /// Mixed data patterns, five messages of each over one connection.
    #[test]
    fn test_stress_compression_with_mixed_data() {
        let patterns = [
            "A".repeat(1000),
            "AB".repeat(500),
            "ABC".repeat(333),
            "Hello, World! ".repeat(100),
            (0u8..=255)
                .cycle()
                .take(1000)
                .map(|b| b as char)
                .collect::<String>(),
        ];
        let messages: Vec<&[u8]> = patterns
            .iter()
            .flat_map(|pattern| [pattern.as_bytes(); 5])
            .collect();
        round_trip(HalfConfig::default(), &messages);
    }

    /// A message split into frames of 500 bytes, flushed only on the final frame.
    #[test]
    fn test_fragmented_compressed_frames() {
        let test_data =
            "This is a test message that will be fragmented across multiple frames. ".repeat(100);
        let fragments: Vec<&[u8]> = test_data.as_bytes().chunks(500).collect();

        let mut compressor = Compressor::new(Compression::default(), HalfConfig::default());
        let mut decompressor = Decompressor::new(HalfConfig::default());
        let outputs = round_trip_fragments(&mut compressor, &mut decompressor, &fragments);

        assert!(outputs.iter().all(|output| !output.is_empty()));
    }

    /// Three messages of three fragments each, with the context kept between them.
    #[test]
    fn test_fragmented_frames_with_context() {
        let messages = [
            "First message with repetitive data: ".repeat(50),
            "Second message also repetitive: ".repeat(50),
            "Third message continues the pattern: ".repeat(50),
        ];

        let mut compressor = Compressor::new(Compression::default(), HalfConfig::default());
        let mut decompressor = Decompressor::new(HalfConfig::default());

        for message in &messages {
            let third = message.len() / 3;
            let (first, rest) = message.as_bytes().split_at(third);
            let (second, last) = rest.split_at(third);
            round_trip_fragments(&mut compressor, &mut decompressor, &[first, second, last]);
        }
    }

    /// Without context takeover the state is reset after every message, so the same
    /// message always compresses to the same size.
    #[test]
    fn test_no_context_takeover_behavior() {
        let message = "This is a repeated message. ".repeat(100);
        round_trip(HalfConfig::default(), &[message.as_bytes(); 5]);
        let mut compressor = Compressor::new(Compression::default(), NO_CONTEXT);
        let mut decompressor = Decompressor::new(NO_CONTEXT);

        let mut sizes = Vec::new();
        for _ in 0..5 {
            let compressed = compressor.compress(message.as_bytes(), true).unwrap();
            sizes.push(compressed.len());
        }
        assert!(sizes.iter().all(|&size| size == sizes[0]), "{sizes:?}");

        for round in 0..5 {
            let compressed = compressor.compress(message.as_bytes(), true).unwrap();
            let decompressed = decompressor
                .decompress(&compressed, true, usize::MAX)
                .unwrap();
            assert_eq!(decompressed.as_ref(), message.as_bytes(), "round {round}");
        }
    }

    /// A peer may finish its deflate stream with a final block (BFINAL=1) and append
    /// trailing bytes the inflater can never consume. The inflate loop used to spin on
    /// those bytes forever, pinning a core.
    ///
    /// See https://github.com/infinitefield/yawc/issues/40
    #[test]
    fn test_decompress_final_block_does_not_spin() {
        let data = b"the quick brown fox jumps over the lazy dog";
        let encoder = || flate2::Compress::new(Compression::default(), false);

        let mut inflate = Inflate::new(None);
        for _ in 0..3 {
            let mut compressed = finished(encoder(), data);
            // Trailing bytes after the final block, as seen in the wild.
            compressed.extend_from_slice(&[0xde, 0xad, 0xbe, 0xef]);

            let decompressed = inflate
                .decompress(&compressed, true, usize::MAX)
                .expect("decompression failed");
            assert_eq!(decompressed.as_ref(), &data[..]);
            assert!(!inflate.stream_ended);
        }

        // The context is reset, so the next message decompresses too.
        let compressed = finished(encoder(), data);
        let decompressed = inflate
            .decompress(&compressed, true, usize::MAX)
            .expect("decompression failed");
        assert_eq!(decompressed.as_ref(), &data[..]);
    }

    /// The compressed payload from the issue report: an OCPP client whose deflate
    /// stream ends with a final block plus four trailing bytes.
    const ISSUE_40_PAYLOAD: &[u8] = &[
        0x9d, 0x51, 0x3d, 0x6f, 0xc2, 0x30, 0x10, 0xfd, 0x2f, 0xb7, 0x36, 0x89, 0x9c, 0xef, 0x90,
        0x0d, 0x2a, 0x86, 0x0c, 0x2d, 0x12, 0x44, 0xed, 0x80, 0x3a, 0xb8, 0xc9, 0x25, 0x44, 0x10,
        0x9b, 0xda, 0x4e, 0x54, 0x8a, 0xf2, 0xdf, 0x7b, 0x86, 0x4a, 0x30, 0x74, 0x69, 0xe5, 0xe5,
        0xfc, 0xfc, 0xee, 0xbd, 0x77, 0xe7, 0x6d, 0xe0, 0x40, 0x18, 0x87, 0x49, 0xd4, 0x04, 0x89,
        0x5b, 0x21, 0xf7, 0xdd, 0x28, 0x41, 0xee, 0x72, 0xe4, 0xa9, 0x1b, 0xb1, 0xf7, 0x30, 0xce,
        0x66, 0x59, 0xd2, 0x64, 0x08, 0x0e, 0x94, 0x8a, 0x0b, 0xcd, 0x2b, 0xd3, 0x49, 0xb1, 0x1c,
        0x51, 0x18, 0x70, 0xce, 0x80, 0xb6, 0x28, 0x4f, 0x47, 0x84, 0x1c, 0x36, 0x86, 0x2b, 0x83,
        0x35, 0x31, 0x71, 0xd4, 0x04, 0x9c, 0xa1, 0xab, 0x21, 0xf7, 0x1d, 0xa8, 0xa4, 0x10, 0x58,
        0x19, 0xa9, 0x0a, 0x7b, 0x9f, 0x1c, 0x30, 0x5d, 0x8f, 0xda, 0xf0, 0xfe, 0x48, 0x5d, 0x01,
        0x23, 0x63, 0x96, 0xba, 0x41, 0x56, 0xfa, 0x71, 0x1e, 0xcf, 0x72, 0x96, 0x78, 0x8c, 0xb1,
        0x07, 0x96, 0xe5, 0x8c, 0x91, 0x96, 0x51, 0x5d, 0xdb, 0xa2, 0x5a, 0x23, 0xd7, 0x52, 0x10,
        0x7f, 0x3e, 0x98, 0x9d, 0x54, 0xdd, 0xd7, 0xc5, 0x48, 0xe3, 0xc7, 0xb3, 0x24, 0xcd, 0x24,
        0x9d, 0x39, 0xe4, 0x56, 0xca, 0x3d, 0x8a, 0xab, 0xf1, 0x4f, 0x09, 0x61, 0x18, 0x2e, 0x96,
        0x91, 0x3f, 0xb7, 0x4a, 0xd7, 0x98, 0xc5, 0x66, 0xe5, 0x47, 0x51, 0x14, 0x82, 0x0d, 0x72,
        0x1b, 0xa9, 0x10, 0x8d, 0xb4, 0xad, 0xf7, 0x10, 0xc5, 0x05, 0x3f, 0xb5, 0xc4, 0x1e, 0x0d,
        0xaa, 0x17, 0x7e, 0x18, 0x48, 0x61, 0x7b, 0xfe, 0xd3, 0x00, 0x9a, 0x68, 0x07, 0xac, 0x6f,
        0xcd, 0xe3, 0xb5, 0x62, 0x97, 0xc5, 0x18, 0xfc, 0x34, 0x24, 0x72, 0xb7, 0x5b, 0x6f, 0x81,
        0x6d, 0x27, 0xc0, 0x7a, 0x72, 0x3d, 0x10, 0x6e, 0x53, 0x2c, 0x05, 0xaa, 0xf6, 0xe4, 0xcd,
        0x89, 0x31, 0xa2, 0x57, 0xf4, 0x47, 0xa9, 0x8c, 0xb7, 0x26, 0xa2, 0xa6, 0x5c, 0xc4, 0x3d,
        0xc8, 0x8a, 0xdb, 0x66, 0xa2, 0x2e, 0x64, 0x7d, 0x22, 0x64, 0x10, 0x9d, 0x59, 0x35, 0x4f,
        0x17, 0x8d, 0xcb, 0x67, 0x58, 0x80, 0x9e, 0xf7, 0xaf, 0x3b, 0x98, 0x26, 0xe7, 0x7f, 0x31,
        0x36, 0xf2, 0xf1, 0x17, 0xb3, 0xe9, 0xcd, 0x9e, 0x6f, 0x0b, 0x5b, 0xb9, 0x68,
    ];

    /// Exact payload from the issue report: an OCPP client whose deflate stream ends with
    /// a final block plus four trailing bytes.
    #[test]
    fn test_decompress_issue_40_payload() {
        let mut inflate = Inflate::new(None);
        let decompressed = inflate
            .decompress(ISSUE_40_PAYLOAD, true, usize::MAX)
            .expect("decompression failed");
        assert!(decompressed
            .starts_with(b"[2,\"35364f26-cea1-46ea-aea7-40b358986f8e\",\"TransactionEvent\""));
        assert_eq!(decompressed.len(), 586);
    }

    /// A final block arriving on a non-final fragment leaves the flag set until the
    /// message completes, and must not spin on the remaining fragments either.
    #[test]
    fn test_decompress_final_block_mid_fragment() {
        let data = b"the quick brown fox jumps over the lazy dog";
        let encoder = flate2::Compress::new(Compression::default(), false);
        let compressed = finished(encoder, data);

        let mut inflate = Inflate::new(None);
        let first = inflate
            .decompress(&compressed, false, usize::MAX)
            .expect("decompression failed");
        assert!(inflate.stream_ended);

        let last = inflate
            .decompress(&[0xde, 0xad], true, usize::MAX)
            .expect("decompression failed");
        assert_eq!([first, last].concat(), &data[..]);
        assert!(!inflate.stream_ended);
    }

    /// Round trip at every negotiable window size. The existing window-bits tests only
    /// checked buffer capacity, so no data ever went through a non-default window.
    #[cfg(feature = "zlib")]
    #[test]
    fn test_window_bits_round_trip() {
        let messages: [&[u8]; 4] = [
            b"short",
            b"the quick brown fox jumps over the lazy dog",
            &[b'a'; 4096],
            b"{\"eventType\":\"Started\",\"evse\":{\"id\":1,\"connectorId\":1}}",
        ];

        for bits in 9..=15u8 {
            let mut deflate = Deflate::new(Compression::default(), Some(bits));
            let mut inflate = Inflate::new(Some(bits));

            for message in messages {
                let compressed = deflate.compress(message, true).expect("compression failed");
                let decompressed = inflate
                    .decompress(&compressed, true, usize::MAX)
                    .expect("decompression failed");
                assert_eq!(
                    decompressed.as_ref(),
                    message,
                    "round trip failed at {bits} window bits"
                );
            }
        }
    }

    /// Same, with the context reset between messages.
    #[cfg(feature = "zlib")]
    #[test]
    fn test_window_bits_round_trip_no_context() {
        for bits in 9..=15u8 {
            let mut deflate = Deflate::new(Compression::default(), Some(bits));
            let mut inflate = Inflate::new(Some(bits));

            for i in 0..4 {
                let message = format!("message number {i} with some repeated repeated text");
                let compressed = deflate
                    .compress(message.as_bytes(), true)
                    .expect("compression failed");
                deflate.reset();
                let decompressed = inflate
                    .decompress(&compressed, true, usize::MAX)
                    .expect("decompression failed");
                inflate.reset();
                assert_eq!(
                    decompressed.as_ref(),
                    message.as_bytes(),
                    "round trip failed at {bits} window bits"
                );
            }
        }
    }

    /// The reporter negotiated `client_max_window_bits=10`, so the inbound inflater used a
    /// 10-bit window. Decode their payload through that exact configuration.
    #[cfg(feature = "zlib")]
    #[test]
    fn test_decompress_issue_40_payload_window_bits_10() {
        let mut inflate = Inflate::new(Some(10));
        let decompressed = inflate
            .decompress(ISSUE_40_PAYLOAD, true, usize::MAX)
            .expect("decompression failed");
        assert_eq!(decompressed.len(), 586);
    }

    /// A final block must not spin the inflate loop at a non-default window size either.
    #[cfg(feature = "zlib")]
    #[test]
    fn test_window_bits_final_block_does_not_spin() {
        for bits in 9..=15u8 {
            let encoder =
                flate2::Compress::new_with_window_bits(Compression::default(), false, bits);
            let data = b"the quick brown fox jumps over the lazy dog";

            let mut compressed = finished(encoder, data);
            compressed.extend_from_slice(&[0xde, 0xad, 0xbe, 0xef]);

            let mut inflate = Inflate::new(Some(bits));
            let decompressed = inflate
                .decompress(&compressed, true, usize::MAX)
                .expect("decompression failed");
            assert_eq!(decompressed.as_ref(), &data[..]);
            assert!(!inflate.stream_ended);
        }
    }

    // ============================ Fuzzing ============================
    //
    // These run in the normal test suite with a fixed seed so failures reproduce.
    // The coverage-guided fuzz targets live in `fuzz/` and are run separately with
    // `cargo make fuzz` (see fuzz/README.md).

    /// Small xorshift PRNG. A seeded generator keeps these tests deterministic and
    /// avoids a dev-dependency just to produce bytes.
    struct Rng(u64);

    impl Rng {
        fn next_u64(&mut self) -> u64 {
            let mut x = self.0;
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            self.0 = x;
            x
        }

        /// Uniform enough for generating test inputs.
        fn below(&mut self, n: usize) -> usize {
            (self.next_u64() % n as u64) as usize
        }

        fn bytes(&mut self, len: usize) -> Vec<u8> {
            (0..len).map(|_| self.next_u64() as u8).collect()
        }

        /// Payloads that stress the inflater differently: incompressible noise,
        /// highly repetitive runs, and text-like data.
        fn payload(&mut self, len: usize) -> Vec<u8> {
            match self.below(3) {
                0 => self.bytes(len),
                1 => {
                    let byte = self.next_u64() as u8;
                    vec![byte; len]
                }
                _ => {
                    let words = ["ok", "event", "id", "timestamp", "value", "{}", "\"a\""];
                    let mut out = Vec::with_capacity(len);
                    while out.len() < len {
                        out.extend_from_slice(words[self.below(words.len())].as_bytes());
                    }
                    out.truncate(len);
                    out
                }
            }
        }
    }

    /// Runs `case` for each iteration on a detached thread, failing if any single case
    /// stops making progress. A spinning inflate loop never yields, so it cannot be
    /// caught by an assertion inside the case itself.
    ///
    /// The last-started iteration is published so a failure names the exact case, which
    /// together with the fixed seed makes it reproducible.
    fn run_with_watchdog(
        name: &str,
        seed: u64,
        iterations: usize,
        case: impl Fn(&mut Rng, usize) + Send + 'static,
    ) {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::{mpsc, Arc};
        use std::time::Duration;

        let progress = Arc::new(AtomicUsize::new(0));
        let reported = Arc::clone(&progress);
        let (tx, rx) = mpsc::channel();

        std::thread::spawn(move || {
            let mut rng = Rng(seed);
            for i in 0..iterations {
                reported.store(i, Ordering::Relaxed);
                case(&mut rng, i);
            }
            let _ = tx.send(());
        });

        // The whole batch runs in a few seconds, so this only trips on a real hang.
        if rx.recv_timeout(Duration::from_secs(30)).is_err() {
            panic!(
                "{name}: iteration {} did not terminate (seed {seed}). \
                 Rerun with this seed to reproduce.",
                progress.load(Ordering::Relaxed)
            );
        }
    }

    /// Arbitrary bytes must never hang or panic the inflater: it either decompresses
    /// them or returns an error. This is the shape of the issue #40 bug, where a
    /// well-formed stream with unconsumable trailing bytes spun forever.
    #[test]
    fn test_fuzz_decompress_arbitrary_input() {
        run_with_watchdog(
            "decompress_arbitrary_input",
            0x5eed_1234,
            20_000,
            |rng, _| {
                let len = rng.below(512);
                let input = rng.bytes(len);

                let window_bits = match rng.below(2) {
                    #[cfg(feature = "zlib")]
                    1 => Some(9 + rng.below(7) as u8),
                    _ => None,
                };
                let mut inflate = Inflate::new(window_bits);

                let stream_end = rng.below(2) == 0;
                // Result is irrelevant, termination without panicking is the property.
                let _ = inflate.decompress(&input, stream_end, usize::MAX);
            },
        );
    }

    /// Same, but starting from a well-formed deflate stream that is then corrupted,
    /// truncated, or extended. Random bytes rarely form a valid stream header, so this
    /// reaches decoder states the fully random test does not.
    #[test]
    fn test_fuzz_decompress_mutated_stream() {
        run_with_watchdog(
            "decompress_mutated_stream",
            0x5eed_abcd,
            20_000,
            |rng, _| {
                let len = 1 + rng.below(400);
                let data = rng.payload(len);

                let mut encoder = flate2::Compress::new(Compression::default(), false);
                let mut stream = vec![0u8; 2048];
                let flush = match rng.below(4) {
                    0 => flate2::FlushCompress::Sync,
                    1 => flate2::FlushCompress::Partial,
                    2 => flate2::FlushCompress::Full,
                    _ => flate2::FlushCompress::Finish,
                };
                if encoder.compress(&data, &mut stream, flush).is_err() {
                    return;
                }
                stream.truncate(encoder.total_out() as usize);

                match rng.below(4) {
                    // Flip a bit.
                    0 if !stream.is_empty() => {
                        let at = rng.below(stream.len());
                        stream[at] ^= 1 << rng.below(8);
                    }
                    // Truncate.
                    1 if !stream.is_empty() => {
                        let keep = rng.below(stream.len());
                        stream.truncate(keep);
                    }
                    // Append trailing bytes, the issue #40 shape.
                    2 => {
                        let extra_len = rng.below(8);
                        let extra = rng.bytes(extra_len);
                        stream.extend_from_slice(&extra);
                    }
                    _ => {}
                }

                let mut inflate = Inflate::new(None);

                // Deliver as one or more fragments, ending the message on the last.
                let fragments = 1 + rng.below(3);
                let mut offset = 0;
                for fragment in 0..fragments {
                    let last = fragment + 1 == fragments;
                    let end = if last {
                        stream.len()
                    } else {
                        offset + rng.below(stream.len() - offset + 1)
                    };
                    if inflate
                        .decompress(&stream[offset..end], last, usize::MAX)
                        .is_err()
                    {
                        break;
                    }
                    offset = end;
                }
            },
        );
    }

    /// Round trip: whatever the compressor produces, the decompressor must reproduce
    /// exactly. Exercises both loops, including the compressor's flush loop.
    #[test]
    fn test_fuzz_round_trip() {
        run_with_watchdog("round_trip", 0x5eed_beef, 5_000, |rng, i| {
            let level = Compression::new(rng.below(10) as u32);
            let no_context = rng.below(2) == 0;

            let window_bits = match rng.below(2) {
                #[cfg(feature = "zlib")]
                0 => Some(9 + rng.below(7) as u8),
                _ => None,
            };
            let mut deflate = Deflate::new(level, window_bits);
            let mut inflate = Inflate::new(window_bits);

            // Several messages over one connection, so context takeover is exercised.
            for _ in 0..1 + rng.below(4) {
                let len = rng.below(2048);
                let data = rng.payload(len);

                let compressed = deflate.compress(&data, true).expect("compression failed");
                let decompressed = inflate
                    .decompress(&compressed, true, usize::MAX)
                    .expect("decompression failed");
                if no_context {
                    deflate.reset();
                    inflate.reset();
                }

                assert_eq!(
                    decompressed.as_ref(),
                    &data[..],
                    "round trip mismatch on iteration {i} ({} bytes in, {} compressed)",
                    data.len(),
                    compressed.len()
                );
            }
        });
    }

    /// Minimised by the `websocket_read` fuzz target from the issue #40 hang: a two-byte
    /// deflate payload holding nothing but an empty final block. Reaching the end of the
    /// stream with a single byte still pending was enough to spin the inflate loop.
    #[test]
    fn test_decompress_minimal_final_block() {
        let mut inflate = Inflate::new(None);
        let decompressed = inflate
            .decompress(&[0x03, 0x80], true, usize::MAX)
            .expect("decompression failed");
        assert!(decompressed.is_empty());
        assert!(!inflate.stream_ended);
    }

    /// The role decides which negotiated half applies to which direction. Getting this
    /// backwards would still round trip against yawc itself, so it is pinned here.
    #[test]
    fn test_compression_config_maps_role_to_direction() {
        let extensions = WebSocketExtensions {
            server_max_window_bits: Some(Some(11)),
            client_max_window_bits: Some(Some(13)),
            server_no_context_takeover: true,
            client_no_context_takeover: false,
        };
        let options = DeflateOptions::default();

        let client =
            CompressionConfig::resolve(Some(&extensions), Some(&options), None, Role::Client)
                .expect("resolve")
                .expect("negotiated");
        let server =
            CompressionConfig::resolve(Some(&extensions), Some(&options), None, Role::Server)
                .expect("resolve")
                .expect("negotiated");

        // A client writes with the client_* half and reads the server_* half.
        assert!(!client.outgoing.no_context_takeover);
        assert!(client.incoming.no_context_takeover);
        assert_eq!(client.outgoing.window_bits, Some(13));
        assert_eq!(client.incoming.window_bits, Some(11));

        // A server is the mirror image.
        assert_eq!(server.outgoing, client.incoming);
        assert_eq!(server.incoming, client.outgoing);
    }

    /// Window bits are clamped for every direction and role. Only one of the four
    /// original code paths did this, so a peer could push an unsupported size through
    /// the other three.
    #[test]
    fn test_compression_config_clamps_window_bits() {
        for bits in [0u8, 1, 7, 8, 16, 255] {
            let extensions = WebSocketExtensions {
                server_max_window_bits: Some(Some(bits)),
                client_max_window_bits: Some(Some(bits)),
                ..Default::default()
            };

            for role in [Role::Client, Role::Server] {
                let config = CompressionConfig::resolve(
                    Some(&extensions),
                    Some(&DeflateOptions::default()),
                    None,
                    role,
                )
                .expect("resolve")
                .expect("negotiated");

                for half in [config.outgoing, config.incoming] {
                    let window_bits = half.window_bits.expect("window bits");
                    assert!(
                        WINDOW_BITS.contains(&window_bits),
                        "{bits} was not clamped for {role}, got {window_bits}"
                    );
                }
            }
        }
    }

    /// A peer must not be able to turn compression on unilaterally. RFC 6455,
    /// Section 4.1 requires a client to fail when the response names an extension it
    /// never offered; this used to panic on an unwrap instead.
    #[test]
    fn test_compression_config_rejects_unoffered_extension() {
        let err = CompressionConfig::resolve(
            Some(&WebSocketExtensions::default()),
            None,
            None,
            Role::Client,
        )
        .expect_err("an unoffered extension must be rejected");

        assert!(matches!(err, WebSocketError::CompressionNotSupported));
    }

    /// No extension negotiated means no compression, not an error.
    #[test]
    fn test_compression_config_absent_without_extension() {
        let config = CompressionConfig::resolve(None, None, None, Role::Client).expect("resolve");
        assert!(config.is_none());
    }

    #[test]
    fn inflation_stops_at_the_output_limit_and_releases_buffered_data() {
        let mut compressor = Compressor::new(Compression::default(), HalfConfig::default());
        let compressed = compressor.compress(&vec![b'a'; 1024 * 1024], true).unwrap();
        let mut decompressor = Decompressor::new(HalfConfig::default());
        assert!(matches!(
            decompressor.decompress(&[], false, 0),
            Err(WebSocketError::FrameTooLarge)
        ));
        for limit in [1, 1024, 4096, 64 * 1024] {
            let mut decompressor = Decompressor::new(HalfConfig::default());
            assert!(matches!(
                decompressor.decompress(&compressed, true, limit),
                Err(WebSocketError::FrameTooLarge)
            ));
            let inflate = decompressor.inflate.as_ref().expect("decompress built it");
            assert!(inflate.decompress.total_out() <= limit as u64);
            assert_eq!(inflate.output.capacity(), 0);
        }
    }

    #[test]
    fn inflate_flush_respects_the_output_limit() {
        let mut compressor = Compressor::new(Compression::default(), HalfConfig::default());
        let compressed = compressor.compress(&vec![b'a'; 1024 * 1024], true).unwrap();
        let mut inflate = Inflate::new(None);
        let mut prefix = [0; 1024];
        inflate
            .decompress
            .decompress(&compressed, &mut prefix, flate2::FlushDecompress::None)
            .unwrap();
        assert_eq!(inflate.decompress.total_out(), 1024);
        inflate.output.extend_from_slice(&prefix);

        // The inflater has pending output even with no more compressed input.
        assert!(matches!(
            inflate.flush(1025),
            Err(WebSocketError::FrameTooLarge)
        ));
        assert_eq!(inflate.decompress.total_out(), 1025);
    }

    #[test]
    fn an_empty_message_after_another_ends() {
        // zlib writes nothing for a second sync flush with no new input, which left
        // the flush waiting for the deflate suffix forever.
        let mut deflate = Deflate::new(CompressionLevel::fast(), None);
        let mut inflate = Inflate::new(None);
        for message in [&b"hello"[..], b"", b"", b"again"] {
            let wire = deflate.compress(message, true).unwrap();
            let plain = inflate.decompress(&wire, true, 1024).unwrap();
            assert_eq!(plain.as_ref(), message);
        }
    }

    #[test]
    fn payload_with_the_flush_marker_round_trips_between_messages() {
        // Stored blocks carry the payload as is, so output that fills the buffer can
        // end with the marker while the compressor still holds data. The prefix lets
        // the marker meet the end of the buffer at each alignment.
        for no_context_takeover in [false, true] {
            let config = HalfConfig {
                no_context_takeover,
                window_bits: None,
            };
            for prefix_len in 0..4 {
                let mut compressor = Compressor::new(Compression::none(), config);
                let mut decompressor = Decompressor::new(config);
                let mut message = vec![1; prefix_len];
                message.extend([0x0, 0x0, 0xff, 0xff].repeat(2 * 1024));

                for payload in [&message[..], b"next", b"", b"last"] {
                    let wire = compressor.compress(payload, true).unwrap();
                    let plain = decompressor.decompress(&wire, true, 128 * 1024).unwrap();
                    assert!(
                        plain == payload,
                        "no_context_takeover {no_context_takeover}, prefix {prefix_len}: \
                         sent {} bytes, received {}",
                        payload.len(),
                        plain.len()
                    );
                }
            }
        }
    }

    #[test]
    fn flush_completes_when_output_ends_near_the_buffer_size() {
        // Each length leaves a different amount of room for the end of the flush.
        let mut rng = Rng(7);
        let data = rng.bytes(4200);
        for level in [
            Compression::none(),
            Compression::fast(),
            Compression::default(),
        ] {
            for no_context_takeover in [false, true] {
                let config = HalfConfig {
                    no_context_takeover,
                    window_bits: None,
                };
                let mut compressor = Compressor::new(level, config);
                let mut decompressor = Decompressor::new(config);
                for len in (1000..1040).chain(2030..2060).chain(4070..4110) {
                    // A fragment without a flush can leave output in the compressor.
                    round_trip_fragments(
                        &mut compressor,
                        &mut decompressor,
                        &[&data[..len], b"tail"],
                    );
                    round_trip_fragments(&mut compressor, &mut decompressor, &[&data[..len]]);
                }
            }
        }
    }
}
