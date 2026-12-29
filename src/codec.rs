//! # codec
//!
//! WebSocket codec implementation for frame encoding and decoding.
//!
//! This module provides the **lowest layer** of the WebSocket processing stack, handling
//! the raw byte-level encoding and decoding of WebSocket frames according to RFC 6455.
//!
//! ## Architecture Layer: Tokio Codec
//!
//! The [`Codec`] layer is responsible for:
//! - **Frame decoding**: Parsing raw bytes from the network into structured [`Frame`] objects
//! - **Frame encoding**: Serializing [`Frame`] objects into raw bytes for network transmission
//! - **Header parsing**: Extracting FIN, RSV1-3, [`OpCode`], and mask bits
//! - **Masking/unmasking**: Applying and removing XOR masks as per RFC 6455
//! - **Payload length handling**: Supporting 7-bit, 16-bit, and 64-bit payload lengths
//!
//! ## What the Codec Does NOT Handle
//!
//! The codec operates at the frame level only. It does **not** handle:
//! - **Fragment assembly**: Handled by [`WebSocket`] layer (automatic reassembly of fragmented messages)
//! - **Compression/Decompression**: Handled by [`Streaming`] and [`WebSocket`] layers
//! - **UTF-8 validation**: Handled by [`WebSocket`] layer for text frames
//! - **Protocol control**: Automatic Ping/Pong/Close handling at [`WebSocket`] layer
//! - **Connection state**: Managed by [`ReadHalf`] and [`WriteHalf`]
//!
//! ## yawc Architecture Stack
//!
//! ```text
//! ┌────────────────────────────────────────────────┐
//! │ Application Layer                              │
//! └────────────────┬───────────────────────────────┘
//!                  │
//! ┌────────────────▼───────────────────────────────┐
//! │ WebSocket Layer                                │
//! │ • Fragment assembly & automatic fragmentation  │
//! │ • UTF-8 validation                             │
//! └────────────────┬───────────────────────────────┘
//!                  │
//! ┌────────────────▼───────────────────────────────┐
//! │ Streaming Layer (optional)                     │
//! │ • Manual fragment control                      │
//! │ • Streaming compression with partial flushes   │
//! │ • Direct frame access                          │
//! │ • Automatic Ping/Pong/Close handling           │
//! └────────────────┬───────────────────────────────┘
//!                  │
//! ┌────────────────▼───────────────────────────────┐
//! │ ReadHalf / WriteHalf                           │
//! │ • Connection state management                  │
//! │ • Buffer coordination                          │
//! └────────────────┬───────────────────────────────┘
//!                  │
//! ┌────────────────▼───────────────────────────────┐
//! │ Codec Layer (this module)                      │
//! │ • Frame encoding/decoding                      │
//! │ • Masking/unmasking                            │
//! │ • Header parsing                               │
//! └────────────────┬───────────────────────────────┘
//!                  │
//!           Network (TCP/TLS)
//! ```
//!
//! ## Components
//!
//! - [`Codec`]: Combined encoder/decoder for bidirectional WebSocket communication
//! - [`Decoder`]: Parses raw bytes into individual WebSocket frames
//! - [`Encoder`]: Serializes WebSocket frames into raw bytes for transmission
//!
//! ## Example Data Flow
//!
//! **Receiving a fragmented compressed message:**
//! ```text
//! Network bytes → Decoder → Frame(OpCode::Text, RSV1=1, FIN=0)
//! Network bytes → Decoder → Frame(OpCode::Continuation, RSV1=0, FIN=0)
//! Network bytes → Decoder → Frame(OpCode::Continuation, RSV1=0, FIN=1)
//!        ↓
//! WebSocket layer assembles fragments and decompresses complete message
//! ```
//!
//! The [`Decoder`] simply returns individual frames. Fragment assembly happens at the
//! [`WebSocket`] layer, and compression/decompression is handled by [`Streaming`]
//! (for streaming compression) or [`WebSocket`] (for message-level compression).
//!
//! [`Frame`]: crate::Frame
//! [`OpCode`]: crate::OpCode
//! [`WebSocket`]: crate::WebSocket
//! [`Streaming`]: crate::streaming::Streaming
//! [`ReadHalf`]: crate::ReadHalf
//! [`WriteHalf`]: crate::WriteHalf

use bytes::{Buf, BytesMut};
use tokio_util::codec;

use crate::{
    frame::{self, Frame, OpCode, MAX_HEAD_SIZE},
    Role, WebSocketError,
};

/// A parsed frame header, kept while its payload is still arriving.
struct ReadState {
    fin: bool,
    rsv1: bool,
    opcode: OpCode,
    mask: Option<[u8; 4]>,
    payload_len: usize,
}

/// A combined codec that provides both encoding and decoding functionality for WebSocket frames.
///
/// The `Codec` struct combines a `Decoder` for parsing incoming WebSocket frames and an
/// `Encoder` for serializing outgoing frames. This provides a complete interface for
/// bidirectional WebSocket frame processing.
///
/// This codec can be used with Tokio's framed streams to handle WebSocket protocol
/// frame encoding and decoding.
pub struct Codec {
    decoder: Decoder,
    encoder: Encoder,
}

impl From<(Decoder, Encoder)> for Codec {
    fn from((decoder, encoder): (Decoder, Encoder)) -> Self {
        Self { decoder, encoder }
    }
}

impl codec::Decoder for Codec {
    type Item = <Decoder as codec::Decoder>::Item;
    type Error = <Decoder as codec::Decoder>::Error;

    #[inline]
    fn decode(&mut self, src: &mut BytesMut) -> Result<Option<Self::Item>, Self::Error> {
        self.decoder.decode(src)
    }
}

impl codec::Encoder<Frame> for Codec {
    type Error = <Encoder as codec::Encoder<Frame>>::Error;

    #[inline]
    fn encode(&mut self, item: Frame, dst: &mut BytesMut) -> Result<(), Self::Error> {
        self.encoder.encode(item, dst)
    }
}

/// A decoder for WebSocket frames, handling state transitions.
///
/// `Decoder` manages WebSocket frame parsing, including tracking the maximum allowed payload size
/// and current state. The decoder state changes as each part of the frame (header and payload) is processed.
pub struct Decoder {
    role: Role,
    /// Header of the frame whose payload has not fully arrived, if any.
    state: Option<ReadState>,
    /// Maximum allowed size for the frame payload.
    max_payload_size: usize,
}

impl Decoder {
    /// Creates a new `Decoder` with a specified maximum payload size.
    ///
    /// # Parameters
    /// - `max_payload_size`: The maximum allowed payload size, in bytes.
    ///
    /// # Returns
    /// A `Decoder` instance configured to limit payloads to `max_payload_size`.
    pub fn new(role: Role, max_payload_size: usize) -> Self {
        Self {
            role,
            state: None,
            max_payload_size,
        }
    }

    /// Parses a frame header, consuming it from `src`.
    ///
    /// Returns `Ok(None)` and consumes nothing while the header is incomplete.
    #[inline]
    fn decode_head(&self, src: &mut BytesMut) -> Result<Option<ReadState>, WebSocketError> {
        if src.remaining() < 2 {
            return Ok(None);
        }

        let fin = src[0] & 0b10000000 != 0;
        let rsv1 = src[0] & 0b01000000 != 0;

        // Check reserved bits
        if src[0] & 0b00110000 != 0 {
            return Err(WebSocketError::ReservedBitsNotZero);
        }

        let opcode = frame::OpCode::try_from(src[0] & 0b00001111)?;
        // A compressed message sets RSV1 on its first frame only. RFC 7692, Section 6.1:
        // fail the connection if a control or continuation frame sets it.
        if rsv1 && (opcode.is_control() || opcode == OpCode::Continuation) {
            return Err(WebSocketError::ReservedBitsNotZero);
        }
        let masked = src[1] & 0b10000000 != 0;
        let length_code = src[1] & 0x7F;

        // Determine additional header length
        let extra = match length_code {
            126 => 2,
            127 => 8,
            _ => 0,
        };
        let header_size = 2 + extra + (masked as usize * 4);

        // Check if we have the full header
        if src.remaining() < header_size {
            return Ok(None);
        }

        // Parse payload length
        let payload_len = match length_code {
            126 => usize::from(u16::from_be_bytes([src[2], src[3]])),
            127 => {
                let len = (&src[2..10]).get_u64();
                // RFC 6455, Section 5.2: the most significant bit must be 0.
                if len >> 63 != 0 {
                    return Err(WebSocketError::FrameTooLarge);
                }
                usize::try_from(len).map_err(|_| WebSocketError::FrameTooLarge)?
            }
            _ => usize::from(length_code),
        };

        // Parse optional mask
        let mask = if masked {
            let start = header_size - 4;
            Some([src[start], src[start + 1], src[start + 2], src[start + 3]])
        } else {
            None
        };
        // Moving the buffer once is cheaper than after each header field.
        src.advance(header_size);

        // RFC 6455, Section 5.1: a server never masks its frames.
        if self.role == Role::Client && mask.is_some() {
            return Err(WebSocketError::MaskedFrame);
        }

        // Validate control frame requirements (RFC 6455, Section 5.5).
        if opcode.is_control() && !fin {
            return Err(WebSocketError::ControlFrameFragmented);
        }
        if opcode.is_control() && payload_len > 125 {
            return Err(match opcode {
                OpCode::Ping => WebSocketError::PingFrameTooLarge,
                OpCode::Close => WebSocketError::InvalidCloseFrame,
                _ => WebSocketError::InvalidFragment,
            });
        }
        if payload_len >= self.max_payload_size {
            return Err(WebSocketError::FrameTooLarge);
        }
        // RFC 6455, Section 5.1: a client masks every frame. Fail before waiting for the
        // payload.
        if self.role == Role::Server && mask.is_none() {
            return Err(WebSocketError::InvalidFragment);
        }

        Ok(Some(ReadState {
            fin,
            rsv1,
            opcode,
            mask,
            payload_len,
        }))
    }
}

impl codec::Decoder for Decoder {
    type Item = Frame;
    type Error = WebSocketError;

    /// Decodes WebSocket frames from a `BytesMut` buffer, managing header and payload parsing.
    ///
    /// The `decode` function parses the header and payload in stages, maintaining state across calls.
    /// It handles control frame validation, masking, payload length constraints, and checks for
    /// reserved bits. This function transitions between states based on the completeness of the data
    /// in the buffer, returning a decoded `Frame` once all parts are processed.
    ///
    /// # Parameters
    /// - `src`: A mutable reference to a `BytesMut` buffer containing the raw frame data.
    ///
    /// # Returns
    /// - `Ok(Some(Frame))`: Returns a fully decoded `Frame` when successful.
    /// - `Ok(None)`: Indicates more data is needed to complete the frame.
    /// - `Err(WebSocketError)`: If a protocol violation or invalid frame structure is detected.
    fn decode(&mut self, src: &mut BytesMut) -> Result<Option<Self::Item>, Self::Error> {
        // Resume the frame whose header was already parsed, or parse a new header
        let state = match self.state.take() {
            Some(state) => state,
            None => {
                let Some(state) = self.decode_head(src)? else {
                    return Ok(None);
                };
                state
            }
        };

        // Check if we have the full payload
        if src.remaining() < state.payload_len {
            // Save state and wait for more data
            self.state = Some(state);
            return Ok(None);
        }

        if self.role == Role::Server {
            let Some(mask) = state.mask else {
                return Err(WebSocketError::InvalidFragment);
            };
            crate::mask::apply_mask(&mut src[..state.payload_len], mask);
        }

        let payload = src.split_to(state.payload_len).freeze();
        let mut frame = Frame::new(state.fin, state.opcode, state.mask, payload);
        frame.is_compressed = state.rsv1;
        Ok(Some(frame))
    }
}

/// WebSocket frame encoder for serializing `Frame` instances into a buffer.
///
/// `Encoder` formats a `Frame` header and payload into a `BytesMut` buffer, preparing
/// it for transmission over the network. The encoder is responsible for serializing
/// headers and appending payloads in the correct format.
///
/// # Errors
/// Returns `WebSocketError` if any issues arise during encoding.
pub struct Encoder {
    role: Role,
}

impl Encoder {
    pub fn new(role: Role) -> Self {
        Self { role }
    }
}

impl codec::Encoder<Frame> for Encoder {
    type Error = WebSocketError;

    /// Encodes a `Frame` into the provided buffer.
    ///
    /// This method formats the frame's header and appends the payload to the destination buffer.
    ///
    /// # Parameters
    /// - `frame`: The `Frame` to be encoded.
    /// - `dst`: A mutable reference to a `BytesMut` buffer where the encoded frame will be written.
    ///
    /// # Returns
    /// - `Ok(())` if encoding is successful.
    /// - `Err(WebSocketError)` if encoding fails.
    #[inline(always)]
    fn encode(&mut self, mut frame: Frame, dst: &mut BytesMut) -> Result<(), Self::Error> {
        if self.role == Role::Client {
            // ensure the mask is set
            frame.set_random_mask_if_not_set();
        }

        // Calculate exact header size for optimal reservation
        let payload_len = frame.payload.len();
        dst.reserve(MAX_HEAD_SIZE + payload_len);

        frame.write_head(dst);

        let index = dst.len();
        if let Some(mask) = frame.mask {
            crate::mask::copy_mask(
                &frame.payload,
                &mut dst.spare_capacity_mut()[..payload_len],
                mask,
            );
            // SAFETY: copy_mask initialized every payload byte in the reserved capacity.
            unsafe { dst.set_len(index + payload_len) };
        } else {
            dst.extend_from_slice(&frame.payload);
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio_util::codec::Encoder as _;

    #[test]
    fn encodes_the_rfc6455_masked_hello_example() {
        let mut encoder = Encoder::new(Role::Client);
        let mut output = BytesMut::new();
        encoder
            .encode(
                Frame::text("Hello").with_mask([0x37, 0xfa, 0x21, 0x3d]),
                &mut output,
            )
            .unwrap();
        assert_eq!(
            output.as_ref(),
            &[0x81, 0x85, 0x37, 0xfa, 0x21, 0x3d, 0x7f, 0x9f, 0x4d, 0x51, 0x58]
        );
    }

    /// RFC 6455, Section 5.1: a client closes the connection on a masked frame.
    #[test]
    fn a_client_rejects_a_masked_frame() {
        use tokio_util::codec::Decoder as _;

        let mut decoder = Decoder::new(Role::Client, 1024);
        let mut input = BytesMut::from(
            &[
                0x81, 0x85, 0x37, 0xfa, 0x21, 0x3d, 0x7f, 0x9f, 0x4d, 0x51, 0x58,
            ][..],
        );
        assert!(matches!(
            decoder.decode(&mut input),
            Err(WebSocketError::MaskedFrame)
        ));
    }

    /// RFC 6455, Section 5.5: every control frame payload must be at most 125 bytes.
    #[test]
    fn control_frames_over_125_bytes_are_rejected() {
        use tokio_util::codec::Decoder as _;

        for (opcode, byte) in [(OpCode::Close, 0x88u8), (OpCode::Pong, 0x8Au8)] {
            for role in [Role::Client, Role::Server] {
                let mut decoder = Decoder::new(role, 4096);
                let mut input = BytesMut::new();
                let len_byte = if role == Role::Server {
                    0x80 | 126
                } else {
                    126
                };
                input.extend_from_slice(&[byte, len_byte, 0x00, 126]);
                if role == Role::Server {
                    input.extend_from_slice(&[0, 0, 0, 0]);
                }
                input.extend_from_slice(&[b'a'; 126]);

                let Err(err) = decoder.decode(&mut input) else {
                    panic!("oversized control frame must fail ({opcode:?} {role})");
                };
                assert!(err.is_protocol_error(), "{opcode:?} {role}: {err:?}");
                if opcode == OpCode::Close {
                    assert!(matches!(err, WebSocketError::InvalidCloseFrame));
                }
            }
        }
    }

    /// RFC 6455 Section 5.2 and RFC 7692 Section 6.1 forbid RSV1 on control and continuation frames.
    #[test]
    fn rsv1_on_control_and_continuation_frames_is_rejected() {
        use tokio_util::codec::Decoder as _;

        // FIN=1, RSV1=1 for Close (0x8), Ping (0x9), Pong (0xA), Continuation (0x0).
        for first_byte in [0xC8u8, 0xC9, 0xCA, 0xC0, 0x40] {
            let mut decoder = Decoder::new(Role::Client, 1024);
            let mut input = BytesMut::from(&[first_byte, 0x00][..]);
            assert!(
                matches!(
                    decoder.decode(&mut input),
                    Err(WebSocketError::ReservedBitsNotZero)
                ),
                "first_byte=0x{first_byte:02x}"
            );
        }
    }

    /// RFC 6455, Section 5.1: a server must reject an unmasked frame on its header
    /// without waiting to buffer the declared payload.
    #[test]
    fn server_rejects_unmasked_frame_on_header_without_buffering_payload() {
        use tokio_util::codec::Decoder as _;

        let mut decoder = Decoder::new(Role::Server, 4096);
        // FIN=1, Binary, MASK=0, 16-bit length = 1024, no payload bytes present.
        let mut input = BytesMut::from(&[0x82u8, 126, 0x04, 0x00][..]);
        assert!(matches!(
            decoder.decode(&mut input),
            Err(WebSocketError::InvalidFragment)
        ));
    }

    /// RFC 6455, Section 5.2: the most significant bit of a 64-bit length must be 0.
    #[test]
    fn sixty_four_bit_length_with_msb_set_is_rejected() {
        use tokio_util::codec::Decoder as _;

        let mut decoder = Decoder::new(Role::Client, usize::MAX);
        let mut input = BytesMut::new();
        input.extend_from_slice(&[0x82, 127]);
        input.extend_from_slice(&(1u64 << 63).to_be_bytes());
        assert!(matches!(
            decoder.decode(&mut input),
            Err(WebSocketError::FrameTooLarge)
        ));
    }
}
