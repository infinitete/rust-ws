//! Message fragmentation and reassembly for WebSocket (RFC 6455).

use bytes::{Bytes, BytesMut};

use crate::config::Config;
use crate::error::{Error, Result};
use crate::protocol::utf8::Utf8Validator;
use crate::protocol::{Frame, OpCode};

/// Allowance for extension-transformed (for example compressed) wire payloads
/// whose encoded representation can be slightly larger than the decoded
/// message due to framing overhead.
///
/// The decoded message is checked again against `Limits::max_message_size`
/// after extension decoding.
const EXTENSION_WIRE_OVERHEAD_DIVISOR: usize = 1024;
const EXTENSION_WIRE_OVERHEAD_MIN: usize = 64;

fn max_transformed_message_size(max_message_size: usize) -> usize {
    let wire_allowance = (max_message_size / EXTENSION_WIRE_OVERHEAD_DIVISOR)
        .saturating_add(EXTENSION_WIRE_OVERHEAD_MIN);
    max_message_size.saturating_add(wire_allowance)
}

/// Reassembles fragmented WebSocket messages.
///
/// Handles message fragmentation per RFC 6455, including UTF-8 validation
/// for text messages and enforcement of size/fragment limits.
pub struct MessageAssembler {
    buffer: BytesMut,
    fragment_count: usize,
    opcode: Option<OpCode>,
    total_size: usize,
    utf8_validator: Option<Utf8Validator>,
    config: Config,
    /// RSV1 from first frame (RFC 7692: compression flag)
    first_frame_rsv1: bool,
    /// Whether RSV1-transformed messages may exceed `max_message_size` by the
    /// bounded wire allowance. Disabled by default so direct callers keep
    /// strict limit enforcement; `Connection` enables it when extensions are
    /// negotiated and validates the decoded payload against the exact limit.
    allow_extension_wire_overhead: bool,
}

impl MessageAssembler {
    /// Create a new message assembler with the given configuration.
    pub fn new(config: Config) -> Self {
        Self {
            buffer: BytesMut::new(),
            fragment_count: 0,
            opcode: None,
            total_size: 0,
            utf8_validator: None,
            config,
            first_frame_rsv1: false,
            allow_extension_wire_overhead: false,
        }
    }

    /// Enable the bounded wire overhead allowance for RSV1-transformed frames.
    ///
    /// When enabled, RSV1 frames may exceed `Limits::max_message_size` by a
    /// small bounded overhead while assembling, because extension-encoded
    /// (for example deflate-compressed) payloads can be slightly larger than
    /// the decoded message. Callers must validate the decoded payload against
    /// `Limits::max_message_size`, for example with `Limits::check_message_size`.
    ///
    /// Disabled by default. `Connection` enables it only when a negotiated
    /// extension uses RSV bits and performs the post-decode size check itself.
    pub fn set_allow_extension_wire_overhead(&mut self, allow: bool) {
        self.allow_extension_wire_overhead = allow;
    }

    /// Add a frame to the message being assembled.
    ///
    /// Returns `Some(AssembledMessage)` when FIN=1, `None` otherwise.
    /// Control frames are ignored (return `None`).
    ///
    /// # Errors
    ///
    /// - `Error::ProtocolViolation` if fragmentation rules are violated
    /// - `Error::TooManyFragments` if fragment limit exceeded
    /// - `Error::MessageTooLarge` if message size limit exceeded
    /// - `Error::InvalidUtf8` if text message contains invalid UTF-8
    pub fn push(&mut self, frame: Frame) -> Result<Option<AssembledMessage>> {
        if frame.opcode.is_control() {
            return Ok(None);
        }

        if frame.opcode == OpCode::Continuation {
            if self.opcode.is_none() {
                return Err(Error::ProtocolViolation(
                    "Unexpected continuation frame".into(),
                ));
            }
        } else {
            if self.opcode.is_some() {
                return Err(Error::ProtocolViolation(
                    "Expected continuation frame".into(),
                ));
            }
            self.opcode = Some(frame.opcode);
            self.first_frame_rsv1 = frame.rsv1;

            // A compressed text message (RSV1 set on the first frame) must be
            // decompressed before UTF-8 validation; the final payload is
            // validated after extension decoding.
            if frame.opcode == OpCode::Text && !frame.rsv1 {
                self.utf8_validator = Some(Utf8Validator::new());
            } else {
                self.utf8_validator = None;
            }
        }

        self.config
            .limits
            .check_fragment_count(self.fragment_count + 1)?;

        let new_size = self.total_size.saturating_add(frame.payload().len());
        if self.allow_extension_wire_overhead && self.first_frame_rsv1 {
            let max_wire = max_transformed_message_size(self.config.limits.max_message_size);
            if new_size > max_wire {
                return Err(Error::MessageTooLarge {
                    size: new_size,
                    max: max_wire,
                });
            }
        } else {
            self.config.limits.check_message_size(new_size)?;
        }

        if let Some(ref mut validator) = self.utf8_validator {
            validator.validate(frame.payload(), frame.fin)?;
        }

        self.total_size = new_size;

        // Fast path: single-frame message — skip buffer entirely
        if frame.fin && self.fragment_count == 0 {
            let payload = frame.into_payload_bytes();
            let opcode = self.opcode.take().ok_or_else(|| {
                Error::ProtocolViolation(
                    "Internal error: opcode not set during message assembly".into(),
                )
            })?;
            let rsv1 = self.first_frame_rsv1;
            self.reset_state();
            return Ok(Some(AssembledMessage {
                opcode,
                payload,
                rsv1,
            }));
        }

        // Multi-frame: accumulate in buffer
        if self.fragment_count == 0 && !frame.fin {
            self.buffer.reserve(frame.payload().len());
        }

        self.buffer.extend_from_slice(frame.payload());
        self.fragment_count += 1;

        if frame.fin {
            let payload = self.buffer.split().freeze();
            let opcode = self.opcode.take().ok_or_else(|| {
                Error::ProtocolViolation(
                    "Internal error: opcode not set during message assembly".into(),
                )
            })?;
            let rsv1 = self.first_frame_rsv1;
            self.reset_state();
            Ok(Some(AssembledMessage {
                opcode,
                payload,
                rsv1,
            }))
        } else {
            Ok(None)
        }
    }

    /// Returns `true` if a message is currently being assembled.
    pub fn is_assembling(&self) -> bool {
        self.opcode.is_some()
    }

    fn reset_state(&mut self) {
        self.total_size = 0;
        self.fragment_count = 0;
        self.utf8_validator = None;
        self.first_frame_rsv1 = false;
    }

    /// Reset the assembler, discarding any partial message.
    pub fn reset(&mut self) {
        self.buffer.clear();
        // Shrink buffer if significantly oversized to prevent memory bloat
        if self.buffer.capacity() > 64 * 1024 {
            self.buffer = BytesMut::with_capacity(8192);
        }
        self.fragment_count = 0;
        self.opcode = None;
        self.total_size = 0;
        self.utf8_validator = None;
        self.first_frame_rsv1 = false;
    }
}

/// A fully assembled WebSocket message.
pub struct AssembledMessage {
    /// The opcode of the original message (Text or Binary).
    pub opcode: OpCode,
    /// The complete message payload.
    pub payload: Bytes,
    /// RSV1 from first frame (RFC 7692: indicates compression)
    pub rsv1: bool,
}

impl AssembledMessage {
    /// Convert payload to String. Only valid for text messages.
    ///
    /// # Errors
    ///
    /// Returns `Error::InvalidUtf8` if the payload is not valid UTF-8.
    pub fn into_text(self) -> Result<String> {
        String::from_utf8(self.payload.to_vec()).map_err(|_| Error::InvalidUtf8)
    }

    /// Get the payload as `Bytes`.
    pub fn into_binary(self) -> Bytes {
        self.payload
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Limits;

    fn test_config() -> Config {
        Config::new()
    }

    fn small_limits_config() -> Config {
        Config::new().with_limits(Limits::new(1024, 100, 3, 4096))
    }

    #[test]
    fn test_single_frame_message() {
        let mut assembler = MessageAssembler::new(test_config());
        let frame = Frame::text(b"Hello".to_vec());

        let result = assembler.push(frame).unwrap();
        assert!(result.is_some());

        let msg = result.unwrap();
        assert_eq!(msg.opcode, OpCode::Text);
        assert_eq!(msg.payload, &b"Hello"[..]);
        assert!(!assembler.is_assembling());
    }

    #[test]
    fn test_two_fragment_message() {
        let mut assembler = MessageAssembler::new(test_config());

        let frame1 = Frame::new(false, OpCode::Text, b"Hel".to_vec());
        assert!(assembler.push(frame1).unwrap().is_none());
        assert!(assembler.is_assembling());

        let frame2 = Frame::new(true, OpCode::Continuation, b"lo".to_vec());
        let result = assembler.push(frame2).unwrap();
        assert!(result.is_some());

        let msg = result.unwrap();
        assert_eq!(msg.opcode, OpCode::Text);
        assert_eq!(msg.payload, &b"Hello"[..]);
    }

    #[test]
    fn test_many_fragments() {
        let mut assembler = MessageAssembler::new(test_config());

        let frame1 = Frame::new(false, OpCode::Binary, vec![1, 2]);
        assert!(assembler.push(frame1).unwrap().is_none());

        let frame2 = Frame::new(false, OpCode::Continuation, vec![3, 4]);
        assert!(assembler.push(frame2).unwrap().is_none());

        let frame3 = Frame::new(false, OpCode::Continuation, vec![5, 6]);
        assert!(assembler.push(frame3).unwrap().is_none());

        let frame4 = Frame::new(true, OpCode::Continuation, vec![7, 8]);
        let result = assembler.push(frame4).unwrap();

        let msg = result.unwrap();
        assert_eq!(msg.opcode, OpCode::Binary);
        assert_eq!(msg.payload, vec![1, 2, 3, 4, 5, 6, 7, 8]);
    }

    #[test]
    fn test_interleaved_control_frame() {
        let mut assembler = MessageAssembler::new(test_config());

        let frame1 = Frame::new(false, OpCode::Text, b"Hel".to_vec());
        assert!(assembler.push(frame1).unwrap().is_none());

        let ping = Frame::ping(b"ping".to_vec());
        assert!(assembler.push(ping).unwrap().is_none());
        assert!(assembler.is_assembling());

        let frame2 = Frame::new(true, OpCode::Continuation, b"lo".to_vec());
        let result = assembler.push(frame2).unwrap();

        let msg = result.unwrap();
        assert_eq!(msg.payload, &b"Hello"[..]);
    }

    #[test]
    fn test_max_message_size_exceeded() {
        let mut assembler = MessageAssembler::new(small_limits_config());

        let frame = Frame::text(vec![0u8; 150]);
        let result = assembler.push(frame);

        assert!(matches!(result, Err(Error::MessageTooLarge { .. })));
    }

    #[test]
    fn test_rsv1_wire_allowance_is_opt_in() {
        let mut frame = Frame::binary(vec![0u8; 101]);
        frame.rsv1 = true;

        let mut strict = MessageAssembler::new(small_limits_config());
        let result = strict.push(frame.clone());
        assert!(matches!(
            result,
            Err(Error::MessageTooLarge {
                size: 101,
                max: 100
            })
        ));

        let mut allowing = MessageAssembler::new(small_limits_config());
        allowing.set_allow_extension_wire_overhead(true);
        let msg = allowing.push(frame).unwrap().unwrap();
        assert_eq!(msg.payload.len(), 101);
        assert!(msg.rsv1);
    }

    #[test]
    fn test_max_fragment_count_exceeded() {
        let mut assembler = MessageAssembler::new(small_limits_config());

        let f1 = Frame::new(false, OpCode::Binary, vec![1]);
        let f2 = Frame::new(false, OpCode::Continuation, vec![2]);
        let f3 = Frame::new(false, OpCode::Continuation, vec![3]);
        let f4 = Frame::new(true, OpCode::Continuation, vec![4]);

        assert!(assembler.push(f1).is_ok());
        assert!(assembler.push(f2).is_ok());
        assert!(assembler.push(f3).is_ok());

        let result = assembler.push(f4);
        assert!(matches!(result, Err(Error::TooManyFragments { .. })));
    }

    #[test]
    fn test_continuation_without_start_fails() {
        let mut assembler = MessageAssembler::new(test_config());

        let frame = Frame::new(true, OpCode::Continuation, b"data".to_vec());
        let result = assembler.push(frame);

        assert!(matches!(result, Err(Error::ProtocolViolation(_))));
    }

    #[test]
    fn test_text_message_utf8_validation() {
        let mut assembler = MessageAssembler::new(test_config());

        let frame1 = Frame::new(false, OpCode::Text, vec![0xf0, 0x9f]);
        assert!(assembler.push(frame1).is_ok());

        let frame2 = Frame::new(true, OpCode::Continuation, vec![0x8e, 0x89]);
        let result = assembler.push(frame2).unwrap();

        let msg = result.unwrap();
        assert_eq!(msg.into_text().unwrap(), "🎉");
    }

    #[test]
    fn test_text_message_invalid_utf8_fails() {
        let mut assembler = MessageAssembler::new(test_config());

        let frame = Frame::new(true, OpCode::Text, vec![0x80, 0x81]);
        let result = assembler.push(frame);

        assert!(matches!(result, Err(Error::InvalidUtf8)));
    }

    #[test]
    fn test_binary_message_no_utf8_validation() {
        let mut assembler = MessageAssembler::new(test_config());

        let frame = Frame::new(true, OpCode::Binary, vec![0x80, 0x81, 0xff]);
        let result = assembler.push(frame).unwrap();

        let msg = result.unwrap();
        assert_eq!(msg.opcode, OpCode::Binary);
        assert_eq!(msg.into_binary(), vec![0x80, 0x81, 0xff]);
    }

    #[test]
    fn test_assembled_message_into_text() {
        let msg = AssembledMessage {
            opcode: OpCode::Text,
            payload: Bytes::from_static(b"Hello"),
            rsv1: false,
        };
        assert_eq!(msg.into_text().unwrap(), "Hello");
    }

    #[test]
    fn test_reset() {
        let mut assembler = MessageAssembler::new(test_config());

        let frame1 = Frame::new(false, OpCode::Text, b"partial".to_vec());
        assembler.push(frame1).unwrap();
        assert!(assembler.is_assembling());

        assembler.reset();
        assert!(!assembler.is_assembling());

        let frame2 = Frame::text(b"fresh".to_vec());
        let result = assembler.push(frame2).unwrap();
        assert!(result.is_some());
    }

    #[test]
    fn test_new_message_without_continuation_fails() {
        let mut assembler = MessageAssembler::new(test_config());

        let frame1 = Frame::new(false, OpCode::Text, b"first".to_vec());
        assembler.push(frame1).unwrap();

        let frame2 = Frame::new(true, OpCode::Text, b"second".to_vec());
        let result = assembler.push(frame2);

        assert!(matches!(result, Err(Error::ProtocolViolation(_))));
    }

    #[test]
    fn test_reassembly_single_allocation() {
        let mut assembler = MessageAssembler::new(test_config());

        let frame1 = Frame::new(false, OpCode::Binary, vec![1, 2, 3, 4]);
        assert!(assembler.push(frame1).unwrap().is_none());

        let frame2 = Frame::new(false, OpCode::Continuation, vec![5, 6, 7, 8]);
        assert!(assembler.push(frame2).unwrap().is_none());

        let frame3 = Frame::new(true, OpCode::Continuation, vec![9, 10, 11, 12]);
        let result = assembler.push(frame3).unwrap();

        let msg = result.unwrap();
        assert_eq!(msg.opcode, OpCode::Binary);
        assert_eq!(msg.payload, vec![1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12]);

        assert!(!assembler.is_assembling());
    }
}
