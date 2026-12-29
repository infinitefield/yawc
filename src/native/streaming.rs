//! Low-level streaming WebSocket layer for manual fragment control.
//!
//! This module provides the [`Streaming`] type, which gives users direct control over
//! WebSocket frame fragmentation without automatic reassembly or fragmentation.
//!
//! # When to Use Streaming
//!
//! Use `Streaming` when you need:
//! - **Manual fragment control**: Send and receive individual fragments without automatic reassembly
//! - **Memory-efficient streaming**: Process large messages incrementally without buffering
//! - **Custom fragmentation logic**: Implement application-specific fragmentation strategies
//! - **Real-time processing**: Handle fragments as they arrive for low-latency applications
//!
//! # Comparison with WebSocket
//!
//! | Feature | `WebSocket` | `Streaming` |
//! |---------|------------|------------|
//! | Fragment reassembly | Automatic | Manual |
//! | Auto-fragmentation | Optional | Manual |
//! | Compression | Yes | Yes |
//! | Memory usage | Higher | Lower |
//! | Control | Limited | Full |
//!
//! # Example
//!
//! ```rust,no_run
//! use yawc::{WebSocket, Frame, OpCode};
//! use futures::SinkExt;
//!
//! # async fn example() -> yawc::Result<()> {
//! // Convert WebSocket to Streaming for manual fragment control
//! let ws = WebSocket::connect("ws://example.com".parse()?).await?;
//! let mut streaming = ws.into_streaming();
//!
//! // Send a message as multiple fragments manually
//! streaming.send(Frame::text("Hello").with_fin(false)).await?;
//! streaming.send(Frame::continuation(" ").with_fin(false)).await?;
//! streaming.send(Frame::continuation("World!")).await?;
//! # Ok(())
//! # }
//! ```
//!
//! # Safety
//!
//! When using `Streaming`, you are responsible for:
//! - **Fragment ordering**: Continuation frames must follow a non-FIN data frame
//! - **OpCode rules**: Only the first fragment carries the message opcode
//! - **Control frames**: Cannot be fragmented and can be sent between data fragments
//! - **Compression**: RSV1 bit is managed automatically based on compression state

use std::{
    collections::VecDeque,
    future::poll_fn,
    pin::Pin,
    sync::Arc,
    task::{ready, Context, Poll, Waker},
};

use bytes::{Bytes, BytesMut};
use futures_util::{
    task::{waker_ref, ArcWake, AtomicWaker},
    Sink, Stream,
};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio_util::codec::{Framed, FramedParts};

use crate::{
    close::CloseCode,
    codec::{self, Codec},
    compression::{CompressionConfig, Compressor, Decompressor},
    frame::MAX_HEAD_SIZE,
    Frame, OpCode, ReadHalf, Result, Role, WebSocketError, WriteHalf,
};

use super::{buffer_pool, options::Negotiation};

/// Type of context for wake operations in the WebSocket stream.
///
/// Used to distinguish between read and write operations when managing
/// task waking in the WebSocket's asynchronous I/O operations.
#[derive(Clone, Copy)]
pub(super) enum ContextKind {
    /// Indicates a read operation context
    Read,
    /// Indicates a write operation context
    Write,
}

/// Manages separate wakers for read and write operations on the WebSocket stream.
#[derive(Default)]
struct WakeProxy {
    /// Waker for read operations
    read_waker: AtomicWaker,
    /// Waker for write operations
    write_waker: AtomicWaker,
}

impl ArcWake for WakeProxy {
    fn wake_by_ref(this: &Arc<Self>) {
        match (this.read_waker.take(), this.write_waker.take()) {
            (Some(read), Some(write)) => {
                // A single task may be waiting for both directions.
                if !read.will_wake(&write) {
                    write.wake();
                }
                read.wake();
            }
            (Some(waker), None) | (None, Some(waker)) => waker.wake(),
            (None, None) => {}
        }
    }
}

impl WakeProxy {
    #[inline]
    fn set_waker(&self, kind: ContextKind, waker: &Waker) {
        match kind {
            ContextKind::Read => {
                self.read_waker.register(waker);
            }
            ContextKind::Write => {
                self.write_waker.register(waker);
            }
        }
    }

    /// Register only when an operation needs a wakeup, then recheck readiness.
    #[inline]
    fn poll_with_context<T>(
        self: &Arc<Self>,
        kind: ContextKind,
        cx: &mut Context<'_>,
        mut poll: impl FnMut(&mut Context<'_>) -> Poll<T>,
    ) -> Poll<T> {
        if let Poll::Ready(value) = self.with_context(&mut poll) {
            return Poll::Ready(value);
        }
        self.set_waker(kind, cx.waker());
        // A wake may have arrived before registration. Poll again so that readiness
        // cannot be lost between the first poll and installing the caller's waker.
        self.with_context(poll)
    }

    #[inline(always)]
    fn with_context<F, R>(self: &Arc<Self>, f: F) -> R
    where
        F: FnOnce(&mut Context<'_>) -> R,
    {
        let waker = waker_ref(self);
        let mut cx = Context::from_waker(&waker);
        f(&mut cx)
    }
}

/// The buffer size tokio-util starts `Framed` with, used when none is configured.
const DEFAULT_BUFFER_CAPACITY: usize = 8 * 1024;

/// The most a large backpressure boundary adds to a borrowed write buffer.
const MAX_BORROWED_FOR_BOUNDARY: usize = 64 * 1024;

/// The most Pongs kept while the transport cannot take them.
///
/// RFC 6455, Section 5.5.3, lets an endpoint skip Pings it has not answered yet, as
/// long as it answers the most recent one.
const MAX_PENDING_PONGS: usize = 16;

/// Low-level streaming WebSocket connection with manual fragment control.
///
/// `Streaming` provides direct access to WebSocket frames without automatic
/// fragmentation or reassembly. This allows for:
/// - Streaming large files directly from/to disk without loading them in memory
/// - Implementing custom fragmentation strategies
/// - Processing data incrementally as fragments arrive
/// - Fine-grained control over frame boundaries
///
/// # Conversion
///
/// You can convert a [`WebSocket`](super::WebSocket) into a [`Streaming`] connection:
///
/// ```rust,no_run
/// # use yawc::WebSocket;
/// # async fn example() -> yawc::Result<()> {
/// let ws = WebSocket::connect("ws://example.com".parse()?).await?;
/// let streaming = ws.into_streaming();
/// # Ok(())
/// # }
/// ```
///
/// # Fragmentation Protocol
///
/// When manually fragmenting messages:
/// 1. Send first fragment with desired OpCode (Text/Binary) and `FIN=false`
/// 2. Send continuation fragments with OpCode::Continuation and `FIN=false`
/// 3. Send final fragment with OpCode::Continuation and `FIN=true`
///
/// # Example: Streaming File Upload
///
/// ```rust,no_run
/// use yawc::{WebSocket, Frame, OpCode};
/// use futures::SinkExt;
/// use std::io::Read;
///
/// # async fn upload_file() -> yawc::Result<()> {
/// let ws = WebSocket::connect("ws://example.com/upload".parse()?).await?;
/// let mut streaming = ws.into_streaming();
///
/// let mut file = std::fs::File::open("large_file.bin")?;
/// let mut buffer = vec![0u8; 64 * 1024]; // 64 KiB chunks
/// let mut first = true;
///
/// loop {
///     let bytes_read = file.read(&mut buffer)?;
///     if bytes_read == 0 {
///         break;
///     }
///
///     let chunk = buffer[..bytes_read].to_vec();
///     let frame = if first {
///         first = false;
///         Frame::binary(chunk).with_fin(false)
///     } else {
///         Frame::continuation(chunk).with_fin(false)
///     };
///
///     streaming.send(frame).await?;
/// }
///
/// // Send final empty fragment to close the message
/// streaming.send(Frame::continuation(vec![])).await?;
/// # Ok(())
/// # }
/// ```
///
/// # Compression Behavior
///
/// Unlike [`WebSocket`](super::WebSocket) which compresses complete messages,
/// `Streaming` performs **streaming compression**:
/// - Compression state is maintained across fragments
/// - RSV1 bit is automatically managed (set only on first fragment)
/// - Decompression happens per-fragment with context preservation
///
/// This allows compressed data to be processed incrementally without waiting
/// for the complete message.
pub struct Streaming<S> {
    stream: Framed<S, Codec>,
    // Reading state
    read_half: ReadHalf,
    // Writing state
    write_half: WriteHalf,
    // waker proxy
    wake_proxy: Arc<WakeProxy>,
    // frames we must send (control..)
    obligated_sends: VecDeque<Frame>,
    // flag to indicate the writer to flush sends
    flush_sends: bool,
    // compressor
    deflate: Option<Compressor>,
    // decompressor
    inflate: Option<Decompressor>,
    max_payload_read: usize,
    // messages sent as one frame below this size are not compressed
    compression_threshold: usize,
    // size the read buffer returns to after a larger frame
    read_buffer_capacity: usize,
    // frames up to this size leave the read buffer as large as they made it
    read_buffer_retained: usize,
    // the read buffer grew past its retained limit and is replaced once drained
    read_buffer_grown: bool,
    // size the write buffer returns to after it grew past the backpressure boundary
    write_buffer_capacity: usize,
    // the write buffer keeps what it grows to up to this size
    write_buffer_retained: usize,
    // the write buffer grew past its usual size and is replaced once flushed
    write_buffer_grown: bool,
    // the options let drained buffers go back to the thread's pool
    fits_buffer_pool: bool,
    // size of the write buffers borrowed from the pool
    pooled_write_capacity: usize,
}

impl<S> Streaming<S>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    pub(super) fn new(role: Role, stream: S, read_buf: Bytes, negotiated: &Negotiation) -> Self {
        let decoder = codec::Decoder::new(role, negotiated.max_payload_read);
        let encoder = codec::Encoder::new(role);
        let codec = Codec::from((decoder, encoder));

        let mut parts = FramedParts::new(stream, codec);
        parts.read_buf = read_buf.into();

        // `from_parts` marks leftover handshake bytes as readable, which
        // `Framed::with_capacity` cannot, but it also raises both buffers to 8 KiB.
        // Swap in buffers of the configured size afterwards.
        let mut framed = Framed::from_parts(parts);
        if let Some(capacity) = negotiated.read_buffer_capacity {
            set_capacity(framed.read_buffer_mut(), capacity);
        }
        if let Some(capacity) = negotiated.write_buffer_capacity {
            set_capacity(framed.write_buffer_mut(), capacity);
        }
        if let Some(boundary) = negotiated.max_backpressure_write_boundary {
            framed.set_backpressure_boundary(boundary);
        }

        let read_buffer_capacity = negotiated
            .read_buffer_capacity
            .unwrap_or(DEFAULT_BUFFER_CAPACITY);
        let write_buffer_capacity = negotiated
            .write_buffer_capacity
            .unwrap_or(DEFAULT_BUFFER_CAPACITY);
        let read_buffer_retained = negotiated.retained_buffer_limit.unwrap_or(0);
        // Room for the frames that collect between flushes. The boundary is a threshold
        // and can be any size, so it only counts up to a limit.
        let pooled_write_capacity = negotiated.write_buffer_capacity.unwrap_or_else(|| {
            framed
                .backpressure_boundary()
                .clamp(DEFAULT_BUFFER_CAPACITY, MAX_BORROWED_FOR_BOUNDARY)
        });
        // `Options::retained_buffer_limit` asks for grown buffers to stay with the
        // connection.
        let fits_buffer_pool = read_buffer_retained == 0
            && read_buffer_capacity.max(pooled_write_capacity) <= buffer_pool::MAX_CAPACITY;

        Self {
            stream: framed,
            read_half: ReadHalf::new(),
            write_half: WriteHalf::new(),
            wake_proxy: Arc::new(WakeProxy::default()),
            obligated_sends: VecDeque::new(),
            flush_sends: false,
            deflate: negotiated
                .compression
                .as_ref()
                .map(CompressionConfig::compressor),
            inflate: negotiated
                .compression
                .as_ref()
                .map(CompressionConfig::decompressor),
            max_payload_read: negotiated.max_payload_read,
            compression_threshold: negotiated.compression_threshold,
            read_buffer_capacity,
            read_buffer_retained,
            read_buffer_grown: false,
            write_buffer_retained: negotiated
                .retained_buffer_limit
                .map_or(0, |limit| limit.saturating_add(MAX_HEAD_SIZE)),
            write_buffer_capacity,
            write_buffer_grown: false,
            fits_buffer_pool,
            pooled_write_capacity,
        }
    }

    /// Asynchronously retrieves the next frame from the WebSocket stream.
    pub async fn next_frame(&mut self) -> Result<Frame> {
        poll_fn(|cx| self.poll_next_frame(cx)).await
    }

    /// Splits the `Streaming` connection into its low-level components for advanced usage.
    ///
    /// This method provides access to the underlying framed stream and read/write halves,
    /// allowing for direct manipulation of the WebSocket protocol layer.
    ///
    /// # Safety
    ///
    /// This function is unsafe because it splits ownership of shared state. The caller
    /// must ensure that:
    /// - Only one component performs reads at a time
    /// - Only one component performs writes at a time
    /// - Protocol invariants are maintained (control frames, fragment ordering, etc.)
    ///
    /// # Example
    ///
    /// See [`examples/streaming.rs`](https://github.com/infinitefield/yawc/blob/master/examples/streaming.rs)
    /// for a complete example of using `split_stream()` for low-level frame processing.
    pub unsafe fn split_stream(mut self) -> (Framed<S, Codec>, ReadHalf, WriteHalf) {
        // `Framed` expects both buffers to be allocated.
        self.borrow_read_buffer();
        self.borrow_write_buffer();
        (self.stream, self.read_half, self.write_half)
    }

    /// Polls for the next frame in the WebSocket stream.
    ///
    /// This method returns individual frames without reassembling fragments. Applications
    /// using this method must handle fragmentation manually by checking the `FIN` flag
    /// and `OpCode` of each frame.
    ///
    /// # Returns
    ///
    /// - `Poll::Ready(Ok(frame))` - A complete frame is available
    /// - `Poll::Ready(Err(e))` - A protocol error occurred
    /// - `Poll::Pending` - No frame is available yet
    ///
    /// # Fragment Handling
    ///
    /// Frames may arrive as:
    /// - Complete messages: `OpCode::{Text,Binary}` with `FIN=true`
    /// - First fragment: `OpCode::{Text,Binary}` with `FIN=false`
    /// - Middle fragments: `OpCode::Continuation` with `FIN=false`
    /// - Final fragment: `OpCode::Continuation` with `FIN=true`
    pub fn poll_next_frame(&mut self, cx: &mut Context<'_>) -> Poll<Result<Frame>> {
        self.poll_next_frame_with_limit(cx, self.max_payload_read)
    }

    pub(super) fn poll_next_frame_with_limit(
        &mut self,
        cx: &mut Context<'_>,
        max_read_buffer: usize,
    ) -> Poll<Result<Frame>> {
        let res = if self.stream.read_buffer().is_empty() {
            self.borrow_read_buffer();
            self.wake_proxy.set_waker(ContextKind::Read, cx.waker());
            self.wake_proxy
                .with_context(|cx| self.read_half.poll_frame(&mut self.stream, cx))
        } else {
            self.wake_proxy
                .poll_with_context(ContextKind::Read, cx, |cx| {
                    self.read_half.poll_frame(&mut self.stream, cx)
                })
        };
        let res = res.map(|res| {
            res.and_then(|frame| {
                self.release_read_buffer(frame.payload.len());
                self.on_frame(frame, max_read_buffer)
            })
        });
        if res.is_pending() {
            self.give_back_read_buffer();
        }
        match &res {
            Poll::Pending | Poll::Ready(Err(WebSocketError::ConnectionClosed)) => {
                ready!(self.poll_flush_obligated(ContextKind::Read, cx))?;
            }
            Poll::Ready(Err(err)) => {
                self.fail(err);
                // The caller may drop the connection after the error, so try to send the
                // Close frame now. The error does not wait for a peer that reads nothing.
                let _ = self.poll_flush_obligated(ContextKind::Read, cx);
            }
            Poll::Ready(Ok(_)) => {}
        }
        res
    }

    /// Gives back the memory a frame larger than the read buffer made it grow to.
    ///
    /// The frame's payload shares the buffer's allocation, so the buffer keeps all of
    /// it until replaced. Bytes of the next frame already read are kept, unless there
    /// are more than fit, in which case a later frame shrinks it once the buffer drains
    /// back to `read_buffer_capacity`. A frame within [`Options::retained_buffer_limit`]
    /// does not trigger shrinking on its own.
    fn release_read_buffer(&mut self, frame_len: usize) {
        let capacity = self.read_buffer_capacity;
        if frame_len > capacity.max(self.read_buffer_retained) {
            self.read_buffer_grown = true;
        }
        if self.read_buffer_grown {
            let pooled = self.pools_buffers();
            let buffer = self.stream.read_buffer_mut();
            if pooled && buffer.is_empty() {
                // The next read borrows a buffer of the usual size.
                *buffer = BytesMut::new();
                self.read_buffer_grown = false;
            } else if buffer.len() <= capacity {
                set_capacity(buffer, capacity);
                self.read_buffer_grown = false;
            }
        }
    }

    /// Gives back the memory the write buffer grew to, once it has been written out.
    fn release_write_buffer(&mut self) {
        if !self.stream.write_buffer().is_empty() {
            return;
        }
        let grown = std::mem::take(&mut self.write_buffer_grown);
        if !self.pools_buffers() {
            if grown {
                set_capacity(self.stream.write_buffer_mut(), self.write_buffer_capacity);
            }
            return;
        }
        let capacity = self.pooled_write_capacity;
        let buffer = self.stream.write_buffer_mut();
        if !grown {
            buffer_pool::give_back(buffer, capacity);
        }
        if buffer.capacity() != 0 {
            // Too large or too small for the pool. Written bytes are never shared, so
            // drop it and borrow a pooled one for the next frame.
            *buffer = BytesMut::new();
        }
    }

    /// Whether drained buffers go back to the thread's pool instead of staying here.
    #[inline]
    fn pools_buffers(&self) -> bool {
        cfg!(feature = "buffer-pool") && self.fits_buffer_pool
    }

    fn borrow_read_buffer(&mut self) {
        if self.pools_buffers() {
            let capacity = self.read_buffer_capacity;
            let buffer = self.stream.read_buffer_mut();
            if buffer.capacity() == 0 {
                *buffer = buffer_pool::borrow(capacity);
            } else {
                // Start over at the front, which is still cached, unless a payload is held.
                let _ = buffer.try_reclaim(capacity);
            }
        }
    }

    fn give_back_read_buffer(&mut self) {
        if self.pools_buffers() {
            let capacity = self.read_buffer_capacity;
            buffer_pool::give_back(self.stream.read_buffer_mut(), capacity);
        }
    }

    fn borrow_write_buffer(&mut self) {
        if self.pools_buffers() {
            let capacity = self.pooled_write_capacity;
            let buffer = self.stream.write_buffer_mut();
            if buffer.capacity() == 0 {
                *buffer = buffer_pool::borrow(capacity);
            }
        }
    }

    fn on_frame(&mut self, mut frame: Frame, max_read_buffer: usize) -> Result<Frame> {
        // Handle protocol control frames first
        match frame.opcode {
            OpCode::Ping => {
                self.queue_pong(&frame.payload);
                return Ok(frame);
            }
            OpCode::Close => {
                self.on_close(&frame)?;
                return Ok(frame);
            }
            OpCode::Pong => return Ok(frame),
            _ => {}
        }

        let max_output_size = if !frame.is_fin() || frame.opcode == OpCode::Continuation {
            self.max_payload_read.min(max_read_buffer)
        } else {
            self.max_payload_read
        };

        if frame.is_compressed {
            let inflate = self
                .inflate
                .as_mut()
                .ok_or(WebSocketError::CompressionNotSupported)?;
            frame.payload = inflate.decompress(&frame.payload, frame.is_fin(), max_output_size)?;
            frame.is_compressed = false;
        }

        if frame.payload.len() >= max_output_size {
            return Err(WebSocketError::FrameTooLarge);
        }

        Ok(frame)
    }

    /// Queues the answer to a Ping. When the queue is full, the oldest Pong is dropped.
    fn queue_pong(&mut self, payload: &[u8]) {
        // Nothing is read after a Close is queued, so only Pongs can be waiting here.
        if self.obligated_sends.len() >= MAX_PENDING_PONGS {
            self.obligated_sends.pop_front();
        }
        // Copy the payload, which is at most 125 bytes, so that a waiting Pong does not
        // keep the read buffer it arrived in.
        self.obligated_sends
            .push_back(Frame::pong(Bytes::copy_from_slice(payload)));
    }

    fn on_close(&mut self, frame: &Frame) -> Result<()> {
        match frame.payload.len() {
            0 => {}
            1 => return Err(WebSocketError::InvalidCloseFrame),
            _ => {
                let Some(code) = frame.close_code() else {
                    return Err(WebSocketError::InvalidCloseFrame);
                };
                let _ = frame.close_reason()?;

                if !code.is_allowed() {
                    return Err(WebSocketError::InvalidCloseCode);
                }
            }
        }

        let frame = Frame::close_raw(frame.payload.clone());
        self.emit_close(frame);

        Ok(())
    }

    fn emit_close(&mut self, frame: Frame) {
        self.obligated_sends.push_back(frame);
        self.read_half.is_closed = true;
    }

    /// Fails the connection after `err`: queues a Close frame with the matching code and
    /// stops reading. No Close is queued if this side has already sent one.
    pub(super) fn fail(&mut self, err: &WebSocketError) {
        if self.write_half.close_sent() {
            self.read_half.is_closed = true;
            return;
        }
        let code = match err {
            WebSocketError::FrameTooLarge => CloseCode::Size,
            WebSocketError::InvalidUTF8 => CloseCode::Invalid,
            WebSocketError::InvalidOpCode(_) => CloseCode::Unsupported,
            err if err.is_protocol_error() => CloseCode::Protocol,
            _ => CloseCode::Error,
        };
        // RFC 6455, Section 5.5: the payload, code included, is at most 125 bytes.
        let mut reason = err.to_string();
        let mut len = reason.len().min(123);
        while !reason.is_char_boundary(len) {
            len -= 1;
        }
        reason.truncate(len);
        self.emit_close(Frame::close(code, reason));
    }

    pub(super) fn closing(&self) -> bool {
        self.write_half.close_sent()
            || self
                .obligated_sends
                .back()
                .is_some_and(|frame| frame.opcode == OpCode::Close)
    }

    pub(super) fn poll_flush_obligated(
        &mut self,
        kind: ContextKind,
        cx: &mut Context<'_>,
    ) -> Poll<Result<()>> {
        if self.obligated_sends.is_empty() && !self.flush_sends {
            return Poll::Ready(Ok(()));
        }
        self.wake_proxy.poll_with_context(kind, cx, |cx| {
            while !self.obligated_sends.is_empty() {
                ready!(self.write_half.poll_ready(&mut self.stream, cx))?;

                let Some(next) = self.obligated_sends.pop_front() else {
                    break;
                };
                // RFC 6455, Section 5.5.1: only an endpoint that has not sent a Close frame
                // answers one.
                if next.opcode == OpCode::Close && self.write_half.close_sent() {
                    continue;
                }
                self.write_half.start_send(&mut self.stream, next)?;
                self.flush_sends = true;
            }

            if self.flush_sends {
                ready!(self.write_half.poll_flush(&mut self.stream, cx))?;
                self.flush_sends = false;
            }

            Poll::Ready(Ok(()))
        })
    }
}

impl<S> Stream for Streaming<S>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    type Item = Frame;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.get_mut().poll_next_frame(cx).map(Result::ok)
    }
}

impl<S> Sink<Frame> for Streaming<S>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    type Error = WebSocketError;

    fn poll_ready(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<()>> {
        let this = self.get_mut();
        if this.obligated_sends.is_empty()
            && !this.flush_sends
            && this.stream.write_buffer().len() < this.stream.backpressure_boundary()
        {
            // Framed can accept another frame without polling the transport.
            return this.write_half.poll_ready(&mut this.stream, cx);
        }
        this.wake_proxy.set_waker(ContextKind::Write, cx.waker());
        ready!(this.poll_flush_obligated(ContextKind::Write, cx))?;
        this.wake_proxy
            .with_context(|cx| this.write_half.poll_ready(&mut this.stream, cx))
    }

    fn start_send(self: Pin<&mut Self>, mut item: Frame) -> Result<()> {
        let this = self.get_mut();

        // RFC 6455, Section 5.5.1: no data frame and no second Close follows a Close frame.
        if this.write_half.close_sent() {
            match item.opcode {
                OpCode::Close => return Ok(()),
                OpCode::Ping | OpCode::Pong => {}
                _ => return Err(WebSocketError::ConnectionClosed),
            }
        }

        // A whole message in one frame may skip compression. A fragmented message
        // cannot, since RSV1 on its first frame covers every fragment.
        let small_message = item.opcode != OpCode::Continuation
            && item.is_fin()
            && item.payload.len() < this.compression_threshold;
        let should_compress = !item.opcode.is_control() && !small_message;
        if should_compress {
            if let Some(deflate) = this.deflate.as_mut() {
                let output = deflate.compress(&item.payload, item.is_fin())?;
                // Set the RSV1 bit only when we are not streaming
                item.is_compressed = !this.write_half.streaming;
                item.payload = output;
            }
        }

        this.borrow_write_buffer();
        this.write_half.start_send(&mut this.stream, item)?;

        // Frames up to the backpressure boundary collect in the buffer between
        // flushes, so only growth past those limits is given back.
        let usual = this
            .write_buffer_capacity
            .max(this.stream.backpressure_boundary())
            .max(this.write_buffer_retained);
        if this.stream.write_buffer().len() > usual {
            this.write_buffer_grown = true;
        }
        Ok(())
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<()>> {
        let this = self.get_mut();
        this.wake_proxy.set_waker(ContextKind::Write, cx.waker());
        ready!(this
            .wake_proxy
            .with_context(|cx| this.write_half.poll_flush(&mut this.stream, cx)))?;
        this.release_write_buffer();
        Poll::Ready(Ok(()))
    }

    fn poll_close(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<()>> {
        let this = self.get_mut();
        this.wake_proxy.set_waker(ContextKind::Write, cx.waker());
        this.wake_proxy
            .with_context(|cx| this.write_half.poll_close(&mut this.stream, cx))
    }
}

/// Replaces `buffer` with one of `capacity` bytes, keeping its contents.
///
/// The new buffer is never smaller than the bytes already in it.
fn set_capacity(buffer: &mut BytesMut, capacity: usize) {
    let mut resized = BytesMut::with_capacity(capacity.max(buffer.len()));
    resized.extend_from_slice(buffer);
    *buffer = resized;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Options;
    use futures_util::{FutureExt, SinkExt};
    use std::{
        sync::atomic::{AtomicUsize, Ordering},
        task::{Wake, Waker},
    };
    use tokio::io::{duplex, AsyncReadExt, AsyncWriteExt, DuplexStream};

    /// A `Streaming` over one end of an in-memory pipe of `pipe_size` bytes, with
    /// `read_buf` as bytes already read with the upgrade. Returns the other end too.
    fn streaming(
        role: Role,
        options: &Options,
        read_buf: Bytes,
        pipe_size: usize,
    ) -> (Streaming<DuplexStream>, DuplexStream) {
        let negotiated = Negotiation::new(None, options, role).unwrap();
        let (io, peer) = duplex(pipe_size);
        (Streaming::new(role, io, read_buf, &negotiated), peer)
    }

    #[derive(Default)]
    struct WakeCount(AtomicUsize);

    impl Wake for WakeCount {
        fn wake(self: Arc<Self>) {
            self.wake_by_ref();
        }

        fn wake_by_ref(self: &Arc<Self>) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }

    #[tokio::test]
    async fn close_reason_of_a_long_error_fits_a_control_frame() {
        let (mut stream, _peer) = streaming(Role::Client, &Options::default(), Bytes::new(), 1024);
        stream.fail(&std::io::Error::other("ü".repeat(200)).into());
        let close = stream.obligated_sends.back().unwrap();
        assert!(close.payload().len() <= 125);
        assert_eq!(close.close_code(), Some(CloseCode::Error));
        assert!(close.close_reason().unwrap().is_some());
    }

    #[tokio::test]
    async fn two_buffered_header_bytes_register_a_waker_when_payload_is_missing() {
        let (mut stream, mut peer) = streaming(
            Role::Client,
            &Options::default(),
            Bytes::from_static(b"\x82\x03"),
            16,
        );
        let count = Arc::new(WakeCount::default());
        let waker = Waker::from(Arc::clone(&count));
        let mut cx = Context::from_waker(&waker);

        assert_eq!(stream.stream.read_buffer().len(), 2);
        assert!(stream.poll_next_frame(&mut cx).is_pending());
        assert_eq!(count.0.load(Ordering::Relaxed), 0);

        peer.write_all(b"abc").await.unwrap();
        assert!(count.0.load(Ordering::Relaxed) > 0);
        let Poll::Ready(Ok(frame)) = stream.poll_next_frame(&mut cx) else {
            panic!("the completed frame must be ready after its payload arrives");
        };
        assert_eq!(frame.opcode(), OpCode::Binary);
        assert_eq!(frame.payload().as_ref(), b"abc");
    }

    #[tokio::test]
    async fn reservation_preserves_bytes_received_with_the_upgrade() {
        let options = Options::default().with_read_buffer_capacity(64 * 1024);
        let (mut stream, _peer) = streaming(
            Role::Client,
            &options,
            Bytes::from_static(b"\x82\x03abc"),
            1,
        );
        assert!(stream.stream.read_buffer().capacity() >= 64 * 1024);
        assert_eq!(
            stream.next_frame().await.unwrap().payload().as_ref(),
            b"abc"
        );
    }

    #[tokio::test]
    async fn read_error_sends_close_without_waiting_for_the_peer() {
        // A text frame with a reserved bit set.
        const INVALID: &[u8] = b"\xa1\x01a";

        let (mut stream, mut peer) = streaming(
            Role::Client,
            &Options::default(),
            Bytes::from_static(INVALID),
            1024,
        );
        assert!(stream.next_frame().await.is_err());
        drop(stream);
        let mut sent = Vec::new();
        peer.read_to_end(&mut sent).await.unwrap();
        assert_eq!(sent.first(), Some(&0x88));

        // The Close frame does not fit the pipe and the peer does not read.
        let (mut stream, _peer) = streaming(
            Role::Client,
            &Options::default(),
            Bytes::from_static(INVALID),
            4,
        );
        let res = stream.next_frame().now_or_never();
        assert!(matches!(res, Some(Err(_))));
    }

    #[tokio::test]
    async fn small_capacities_are_exact_and_keep_upgrade_bytes() {
        let options = Options::default()
            .with_read_buffer_capacity(512)
            .with_write_buffer_capacity(256);
        let (mut stream, _peer) = streaming(
            Role::Client,
            &options,
            Bytes::from_static(b"\x82\x03abc"),
            1,
        );
        assert_eq!(stream.stream.read_buffer().capacity(), 512);
        assert_eq!(stream.stream.write_buffer().capacity(), 256);
        // The flush threshold stays at tokio-util's default, not the buffer size.
        let (default, _peer) = streaming(Role::Client, &Options::default(), Bytes::new(), 1);
        assert_eq!(
            stream.stream.backpressure_boundary(),
            default.stream.backpressure_boundary()
        );
        assert_eq!(
            stream.next_frame().await.unwrap().payload().as_ref(),
            b"abc"
        );
    }

    #[tokio::test]
    async fn capacity_does_not_relax_the_payload_limit() {
        let options = Options::default()
            .with_read_buffer_capacity(64 * 1024)
            .with_max_payload_read(2);
        let (mut stream, _peer) = streaming(
            Role::Client,
            &options,
            Bytes::from_static(b"\x82\x03abc"),
            1,
        );
        assert!(matches!(
            stream.next_frame().await,
            Err(WebSocketError::FrameTooLarge)
        ));
    }

    #[tokio::test]
    async fn oversized_frame_with_buffered_next_frame_shrinks_read_buffer() {
        let options = Options::default()
            .with_read_buffer_capacity(512)
            .with_retained_buffer_limit(1024);

        let mut wire = BytesMut::new();
        let mut encoder = codec::Encoder::new(Role::Server);
        tokio_util::codec::Encoder::encode(
            &mut encoder,
            Frame::binary(vec![b'a'; 2048]),
            &mut wire,
        )
        .unwrap();
        tokio_util::codec::Encoder::encode(&mut encoder, Frame::binary(vec![b'b'; 600]), &mut wire)
            .unwrap();

        let (mut stream, _peer) = streaming(Role::Client, &options, wire.freeze(), 1);

        let first = stream.next_frame().await.unwrap();
        assert_eq!(first.payload().len(), 2048);
        drop(first);
        // The second frame (> 512 bytes) is still buffered, so shrinking waits.
        assert!(stream.stream.read_buffer().capacity() > 512);

        let second = stream.next_frame().await.unwrap();
        assert_eq!(second.payload().len(), 600);
        drop(second);
        // The second frame was within the retained limit, but the earlier oversized
        // frame still causes the drained buffer to shrink back to read_buffer_capacity.
        assert_eq!(stream.stream.read_buffer().capacity(), 512);
    }

    #[tokio::test]
    async fn close_reply_is_not_answered() {
        // The client's reply to our Close: code 1000, masked with a zero key.
        let (mut stream, mut peer) = streaming(
            Role::Server,
            &Options::default(),
            Bytes::from_static(b"\x88\x82\x00\x00\x00\x00\x03\xe8"),
            64,
        );

        stream
            .send(Frame::close(CloseCode::Normal, []))
            .await
            .unwrap();
        let reply = stream.next_frame().await.unwrap();
        assert_eq!(reply.opcode(), OpCode::Close);
        assert!(matches!(
            stream.next_frame().await,
            Err(WebSocketError::ConnectionClosed)
        ));
        drop(stream);

        let mut sent = Vec::new();
        peer.read_to_end(&mut sent).await.unwrap();
        assert_eq!(sent, b"\x88\x02\x03\xe8");
    }

    #[tokio::test]
    async fn close_is_answered_after_a_pending_close_is_dropped() {
        // The client's Close: code 1000, masked with a zero key.
        let (mut stream, mut peer) = streaming(
            Role::Server,
            &Options::default(),
            Bytes::from_static(b"\x88\x82\x00\x00\x00\x00\x03\xe8"),
            64,
        );

        // Fill the write buffer past the backpressure boundary, so `close()` waits
        // before writing its Close frame, then give up on it.
        stream
            .feed(Frame::binary(vec![0; 64 * 1024]))
            .await
            .unwrap();
        assert!(stream.close().now_or_never().is_none());

        let mut sent = Vec::new();
        let ((), read) = tokio::join!(
            async move {
                let close = stream.next_frame().await.unwrap();
                assert_eq!(close.opcode(), OpCode::Close);
                assert!(matches!(
                    stream.next_frame().await,
                    Err(WebSocketError::ConnectionClosed)
                ));
            },
            peer.read_to_end(&mut sent)
        );
        read.unwrap();

        // The binary frame (10-byte header), then the reply to the client's Close.
        assert_eq!(sent.len(), 10 + 64 * 1024 + 4);
        assert_eq!(&sent[10 + 64 * 1024..], b"\x88\x02\x03\xe8");
    }

    /// Masked Pings with a zero key, whose payloads are `numbers` in two bytes each.
    fn pings(numbers: std::ops::Range<u16>) -> BytesMut {
        let mut wire = BytesMut::new();
        for number in numbers {
            wire.extend_from_slice(b"\x89\x82\x00\x00\x00\x00");
            wire.extend_from_slice(&number.to_be_bytes());
        }
        wire
    }

    /// The unmasked Pongs that answer [`pings`].
    fn pongs(numbers: std::ops::Range<u16>) -> Vec<u8> {
        numbers
            .flat_map(|number| {
                let [high, low] = number.to_be_bytes();
                [0x8a, 0x02, high, low]
            })
            .collect()
    }

    #[tokio::test]
    async fn every_ping_within_the_limit_is_answered_in_order() {
        let limit = MAX_PENDING_PONGS as u16;
        let (mut stream, mut peer) = streaming(
            Role::Server,
            &Options::default(),
            pings(0..limit).freeze(),
            1024,
        );
        for _ in 0..limit {
            assert_eq!(stream.next_frame().await.unwrap().opcode(), OpCode::Ping);
        }
        assert!(stream.next_frame().now_or_never().is_none());
        drop(stream);

        let mut sent = Vec::new();
        peer.read_to_end(&mut sent).await.unwrap();
        assert_eq!(sent, pongs(0..limit));
    }

    #[tokio::test]
    async fn pending_pongs_are_bounded_and_keep_data_and_close() {
        const PINGS: u16 = 1000;
        const DATA_LEN: usize = 64 * 1024;
        let mut wire = pings(0..PINGS);
        // The client's Close: code 1000, masked with a zero key.
        wire.extend_from_slice(b"\x88\x82\x00\x00\x00\x00\x03\xe8");
        let (mut stream, mut peer) =
            streaming(Role::Server, &Options::default(), wire.freeze(), 64);

        // Past the backpressure boundary, so no Pong can move to the write buffer.
        stream.feed(Frame::binary(vec![0; DATA_LEN])).await.unwrap();
        for number in 0..PINGS {
            let ping = stream.next_frame().await.unwrap();
            assert_eq!(ping.payload().as_ref(), number.to_be_bytes());
            assert!(stream.obligated_sends.len() <= MAX_PENDING_PONGS);
        }
        assert_eq!(stream.next_frame().await.unwrap().opcode(), OpCode::Close);
        assert!(stream.closing());

        let mut sent = Vec::new();
        let ((), read) = tokio::join!(
            async move {
                assert!(matches!(
                    stream.next_frame().await,
                    Err(WebSocketError::ConnectionClosed)
                ));
            },
            peer.read_to_end(&mut sent)
        );
        read.unwrap();

        // The binary frame (10-byte header), the latest Pongs, then the Close reply.
        let mut control = pongs(PINGS - MAX_PENDING_PONGS as u16..PINGS);
        control.extend_from_slice(b"\x88\x02\x03\xe8");
        assert_eq!(sent.len(), 10 + DATA_LEN + control.len());
        assert_eq!(&sent[10 + DATA_LEN..], control);
    }

    #[test]
    fn readiness_during_registration_is_rechecked() {
        let proxy = Arc::new(WakeProxy::default());
        let count = Arc::new(WakeCount::default());
        let waker = Waker::from(count);
        let mut cx = Context::from_waker(&waker);
        for kind in [ContextKind::Read, ContextKind::Write] {
            let mut ready = false;
            assert_eq!(
                proxy.poll_with_context(kind, &mut cx, |cx| {
                    if ready {
                        Poll::Ready(42)
                    } else {
                        ready = true;
                        cx.waker().wake_by_ref();
                        Poll::Pending
                    }
                }),
                Poll::Ready(42)
            );
        }
    }

    #[test]
    fn pending_operations_wake_both_tasks() {
        let proxy = Arc::new(WakeProxy::default());
        let read = Arc::new(WakeCount::default());
        let write = Arc::new(WakeCount::default());
        for (kind, count) in [(ContextKind::Read, &read), (ContextKind::Write, &write)] {
            let waker = Waker::from(Arc::clone(count));
            let mut cx = Context::from_waker(&waker);
            assert!(proxy
                .poll_with_context(kind, &mut cx, |_| Poll::<()>::Pending)
                .is_pending());
        }
        WakeProxy::wake_by_ref(&proxy);
        assert_eq!(read.0.load(Ordering::Relaxed), 1);
        assert_eq!(write.0.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn a_shared_task_is_woken_once_and_can_register_again() {
        let proxy = Arc::new(WakeProxy::default());
        let count = Arc::new(WakeCount::default());
        let waker = Waker::from(Arc::clone(&count));
        for expected in 1..=3 {
            proxy.set_waker(ContextKind::Read, &waker);
            proxy.set_waker(ContextKind::Write, &waker);
            WakeProxy::wake_by_ref(&proxy);
            assert_eq!(count.0.load(Ordering::Relaxed), expected);
            WakeProxy::wake_by_ref(&proxy);
            assert_eq!(count.0.load(Ordering::Relaxed), expected);
        }
    }

    #[test]
    fn either_direction_can_wake_on_its_own() {
        let proxy = Arc::new(WakeProxy::default());
        for kind in [ContextKind::Read, ContextKind::Write] {
            let count = Arc::new(WakeCount::default());
            let waker = Waker::from(Arc::clone(&count));
            proxy.set_waker(kind, &waker);
            WakeProxy::wake_by_ref(&proxy);
            assert_eq!(count.0.load(Ordering::Relaxed), 1);
        }
    }

    #[test]
    fn a_new_pending_caller_replaces_the_previous_waker() {
        let proxy = Arc::new(WakeProxy::default());
        let old = Arc::new(WakeCount::default());
        let new = Arc::new(WakeCount::default());
        for count in [&old, &new] {
            let waker = Waker::from(Arc::clone(count));
            let mut cx = Context::from_waker(&waker);
            assert!(proxy
                .poll_with_context(ContextKind::Read, &mut cx, |_| Poll::<()>::Pending)
                .is_pending());
        }
        WakeProxy::wake_by_ref(&proxy);
        assert_eq!(old.0.load(Ordering::Relaxed), 0);
        assert_eq!(new.0.load(Ordering::Relaxed), 1);
    }
}
