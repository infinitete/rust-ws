use bytes::Bytes;
use tokio::io::{AsyncRead, AsyncWrite};

use crate::codec::WebSocketCodec;
use crate::config::Config;
use crate::connection::fragmenter::MessageFragmenter;
use crate::connection::{ConnectionState, Role};
use crate::error::{Error, Result};
use crate::extensions::ExtensionRegistry;
use crate::message::{CloseCode, CloseFrame, Message};
use crate::protocol::assembler::{AssembledMessage, MessageAssembler};
use crate::protocol::{Frame, OpCode};

/// A WebSocket connection wrapping an async I/O stream.
///
/// `Connection` provides high-level message-based communication over a WebSocket
/// connection. It handles frame parsing/serialization, message fragmentation,
/// and the WebSocket state machine.
///
/// ## Type Parameters
///
/// - `T`: The underlying async I/O stream (e.g., `TcpStream`, `TlsStream`)
///
/// ## Example
///
/// ```rust,ignore
/// use rsws::{Connection, Config, Role, Message};
///
/// let stream = tokio::net::TcpSocket::new_v4()?.connect("localhost:8080").await?;
/// let config = Config::client();
/// let mut conn = Connection::new(stream, Role::Client, config);
///
/// // Send a message
/// conn.send(Message::text("Hello")).await?;
///
/// // Receive a message
/// while let Some(msg) = conn.recv().await? {
///     println!("Received: {:?}", msg);
/// }
/// ```
pub struct Connection<T> {
    codec: WebSocketCodec<T>,
    state: ConnectionState,
    assembler: MessageAssembler,
    current_message_rsv_bits: u8,
    extensions: ExtensionRegistry,
}

impl<T> Connection<T> {
    /// Create a new WebSocket connection.
    ///
    /// This does not perform the HTTP upgrade handshake. Use this with a raw
    /// stream after completing the WebSocket handshake separately.
    ///
    /// ## Arguments
    ///
    /// - `io`: The underlying async I/O stream
    /// - `role`: The connection role (Client or Server)
    /// - `config`: Connection configuration
    pub fn new(io: T, role: Role, config: Config) -> Self {
        Self::with_extensions(io, role, config, ExtensionRegistry::new())
    }

    /// Create a new WebSocket connection with pre-configured extensions.
    ///
    /// Use this when you have already negotiated extensions during the handshake
    /// and want to apply them to the connection.
    ///
    /// ## Arguments
    ///
    /// - `io`: The underlying async I/O stream
    /// - `role`: The connection role (Client or Server)
    /// - `config`: Connection configuration
    /// - `extensions`: Pre-configured extension registry
    pub fn with_extensions(
        io: T,
        role: Role,
        config: Config,
        extensions: ExtensionRegistry,
    ) -> Self {
        let assembler = MessageAssembler::new(config.clone());
        Self {
            codec: WebSocketCodec::new(io, role, config),
            state: ConnectionState::Open,
            assembler,
            current_message_rsv_bits: 0,
            extensions,
        }
    }

    /// Get the current connection state.
    pub fn state(&self) -> ConnectionState {
        self.state
    }

    /// Check if the connection is in an open state.
    ///
    /// Returns `true` if messages can be sent and received.
    pub fn is_open(&self) -> bool {
        self.state == ConnectionState::Open
    }

    /// Get mutable access to the extension registry.
    pub fn extensions_mut(&mut self) -> &mut ExtensionRegistry {
        &mut self.extensions
    }

    fn sync_validator_extensions(&mut self) {
        let max_message_size = self.codec.config().limits.max_message_size;
        let negotiated_rsv_mask = self.extensions.negotiated_rsv_mask();
        self.codec.set_allowed_rsv_bits(negotiated_rsv_mask);
        self.assembler
            .set_allow_extension_wire_overhead(negotiated_rsv_mask != 0);
        self.extensions.set_max_message_size(max_message_size);
    }

    fn frame_rsv_bits(frame: &Frame) -> u8 {
        ((frame.rsv1 as u8) << 6) | ((frame.rsv2 as u8) << 5) | ((frame.rsv3 as u8) << 4)
    }
}

impl<T: AsyncRead + AsyncWrite + Unpin> Connection<T> {
    /// Send a message over the WebSocket connection.
    ///
    /// Data messages (Text/Binary) are automatically fragmented if they exceed
    /// the configured `fragment_size` (default: 16 KB). Control frames (Ping,
    /// Pong, Close) are never fragmented per RFC 6455.
    ///
    /// ## Errors
    ///
    /// - `Error::ConnectionClosed` if the connection is not in a state that allows sending
    /// - `Error::MessageTooLarge` if the message exceeds `limits.max_message_size`
    /// - `Error::FrameTooLarge` if a fragment exceeds `limits.max_frame_size`
    /// - I/O errors from the underlying stream
    pub async fn send(&mut self, message: Message) -> Result<()> {
        self.send_inner(message, true).await
    }

    /// Send message without flushing. Call flush() when ready.
    pub async fn send_no_flush(&mut self, message: Message) -> Result<()> {
        self.send_inner(message, false).await
    }

    async fn send_inner(&mut self, message: Message, flush: bool) -> Result<()> {
        if !self.state.can_send() {
            return Err(Error::ConnectionClosed(None));
        }

        self.sync_validator_extensions();

        if let Some(code) = match &message {
            Message::Close(Some(cf)) if !cf.code.is_valid() || cf.code.is_reserved() => {
                Some(cf.code.as_u16())
            }
            _ => None,
        } {
            return Err(Error::InvalidCloseCode(code));
        }

        // Control frames are never fragmented
        if message.is_control() {
            let is_close = matches!(message, Message::Close(_));
            let frame = Frame::from(message);
            frame.validate()?;
            self.codec.write_frame(&frame).await?;
            if is_close {
                self.state = ConnectionState::Closing;
            }
            if flush {
                self.codec.flush().await?;
            }
            return Ok(());
        }

        // Validate message size before processing
        let payload_len = message.payload().len();
        self.codec.config().limits.check_message_size(payload_len)?;

        let opcode = if message.is_text() {
            OpCode::Text
        } else {
            OpCode::Binary
        };

        let fragment_size = self.codec.config().fragment_size;
        let mut message_frame = Frame::from(message);
        // RFC 7692: compress the complete message before fragmentation.
        self.extensions.encode(&mut message_frame)?;

        if message_frame.payload().len() <= fragment_size {
            self.codec.write_frame(&message_frame).await?;
        } else {
            let mut is_first = true;
            let fragmenter = MessageFragmenter::new(message_frame.payload(), opcode, fragment_size);
            for mut fragment in fragmenter {
                if is_first {
                    // Extension RSV bits belong only to the first fragment.
                    fragment.rsv1 = message_frame.rsv1;
                    fragment.rsv2 = message_frame.rsv2;
                    fragment.rsv3 = message_frame.rsv3;
                    is_first = false;
                }
                self.codec.write_frame(&fragment).await?;
            }
        }

        if flush {
            self.codec.flush().await?;
        }
        Ok(())
    }

    /// Send multiple messages with single flush at end.
    pub async fn send_batch(&mut self, messages: impl IntoIterator<Item = Message>) -> Result<()> {
        for message in messages {
            self.send_no_flush(message).await?;
        }
        self.flush().await
    }

    /// Flush pending writes to the underlying stream.
    pub async fn flush(&mut self) -> Result<()> {
        self.codec.flush().await
    }

    /// Receive the next message from the WebSocket connection.
    ///
    /// This method handles:
    /// - Automatic pong response to ping frames
    /// - Message reassembly from fragments
    /// - Close frame handling and response
    ///
    /// Returns `Ok(Some(Message))` for normal messages, `Ok(None)` when the
    /// connection has been closed, or an error. Any error is fatal for the
    /// connection and transitions it to [`ConnectionState::Closed`].
    ///
    /// ## Errors
    ///
    /// - Protocol errors (invalid frame, UTF-8 violation, etc.)
    /// - I/O errors from the underlying stream
    pub async fn recv(&mut self) -> Result<Option<Message>> {
        let result = self.recv_inner().await;
        if result.is_err() {
            self.state = ConnectionState::Closed;
        }
        result
    }

    async fn recv_inner(&mut self) -> Result<Option<Message>> {
        if !self.state.can_receive() {
            return Ok(None);
        }

        self.sync_validator_extensions();

        loop {
            let frame = match self.codec.read_frame().await {
                Ok(f) => f,
                Err(Error::ConnectionClosed(_)) => {
                    self.state = ConnectionState::Closed;
                    return Ok(None);
                }
                Err(e) => return Err(e),
            };

            match frame.opcode {
                OpCode::Ping => {
                    frame.validate()?;
                    let payload = frame.into_payload_bytes();
                    let pong_frame = Frame::pong(payload.to_vec());
                    self.codec.write_frame(&pong_frame).await?;
                    self.codec.flush().await?;
                    return Ok(Some(Message::Ping(payload)));
                }
                OpCode::Pong => {
                    frame.validate()?;
                    return Ok(Some(Message::Pong(frame.into_payload_bytes())));
                }
                OpCode::Close => {
                    frame.validate()?;
                    let close_frame = self.parse_close_frame(&frame);

                    if self.state == ConnectionState::Open {
                        self.state = ConnectionState::Closing;
                        let response = if let Some(ref cf) = close_frame {
                            if cf.code.is_valid() && !cf.code.is_reserved() {
                                Frame::close(Some(cf.code.as_u16()), &cf.reason)
                            } else {
                                Frame::close(Some(CloseCode::ProtocolError.as_u16()), "")
                            }
                        } else {
                            Frame::close(None, "")
                        };
                        let _ = self.codec.write_frame(&response).await;
                        let _ = self.codec.flush().await;
                    }

                    self.state = ConnectionState::Closed;
                    return Ok(Some(Message::Close(close_frame)));
                }
                OpCode::Text | OpCode::Binary | OpCode::Continuation => {
                    let frame_rsv_bits = Self::frame_rsv_bits(&frame);
                    frame.validate()?;
                    if frame.opcode != OpCode::Continuation && !self.assembler.is_assembling() {
                        self.current_message_rsv_bits = frame_rsv_bits;
                    }

                    if let Some(assembled) = self.assembler.push(frame)? {
                        let rsv_bits = std::mem::take(&mut self.current_message_rsv_bits);
                        let message = self.assembled_to_message(assembled, rsv_bits)?;
                        return Ok(Some(message));
                    }
                }
            }
        }
    }

    /// Send a ping frame.
    ///
    /// This is a convenience method that wraps `send(Message::Ping(...))`.
    pub async fn ping(&mut self, data: impl Into<Bytes>) -> Result<()> {
        self.send(Message::Ping(data.into())).await
    }

    /// Send a pong frame.
    ///
    /// This is a convenience method that wraps `send(Message::Pong(...))`.
    pub async fn pong(&mut self, data: impl Into<Bytes>) -> Result<()> {
        self.send(Message::Pong(data.into())).await
    }

    /// Initiate a close handshake.
    ///
    /// Sends a close frame with the given status code and reason, then waits
    /// for the peer's close response.
    ///
    /// ## Arguments
    ///
    /// - `code`: The close status code
    /// - `reason`: Human-readable reason for closing
    ///
    /// This does not close the underlying stream; you should drop the
    /// `Connection` after calling this.
    pub async fn close(&mut self, code: CloseCode, reason: &str) -> Result<()> {
        if self.state != ConnectionState::Open {
            return Ok(());
        }

        if code.is_reserved() {
            return Err(Error::InvalidCloseCode(code.as_u16()));
        }

        if !code.is_valid() {
            return Err(Error::InvalidCloseCode(code.as_u16()));
        }

        self.state = ConnectionState::Closing;
        let frame = Frame::close(Some(code.as_u16()), reason);
        self.codec.write_frame(&frame).await?;
        self.codec.flush().await?;
        Ok(())
    }

    fn parse_close_frame(&self, frame: &Frame) -> Option<CloseFrame> {
        let payload = frame.payload();
        if payload.len() >= 2 {
            let code = u16::from_be_bytes([payload[0], payload[1]]);
            match std::str::from_utf8(&payload[2..]) {
                Ok(reason) => Some(CloseFrame::new(
                    CloseCode::from_u16(code),
                    reason.to_owned(),
                )),
                Err(_) => Some(CloseFrame::new(CloseCode::InvalidPayload, "")),
            }
        } else if payload.is_empty() {
            None
        } else {
            Some(CloseFrame::new(
                CloseCode::ProtocolError,
                "Invalid close frame",
            ))
        }
    }

    fn assembled_to_message(
        &mut self,
        assembled: AssembledMessage,
        rsv_bits: u8,
    ) -> Result<Message> {
        let payload = if rsv_bits != 0 && self.extensions.negotiated_count() > 0 {
            let mut frame = Frame::new_from_bytes(true, assembled.opcode, assembled.payload);
            frame.rsv1 = (rsv_bits & 0x40) != 0;
            frame.rsv2 = (rsv_bits & 0x20) != 0;
            frame.rsv3 = (rsv_bits & 0x10) != 0;
            self.extensions.decode(&mut frame)?;
            frame.into_payload_bytes()
        } else {
            assembled.payload
        };

        // Enforce the connection message limit on the final (possibly
        // decompressed) payload, not just on the compressed wire payload.
        self.codec
            .config()
            .limits
            .check_message_size(payload.len())?;

        match assembled.opcode {
            OpCode::Text => {
                let text = String::from_utf8(payload.to_vec()).map_err(|_| Error::InvalidUtf8)?;
                Ok(Message::Text(text))
            }
            OpCode::Binary => Ok(Message::Binary(payload)),
            _ => Err(Error::ProtocolViolation("Unexpected opcode".into())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::extensions::{Extension, ExtensionOffer, ExtensionParam, RsvBits};
    use std::io::Cursor;
    use std::pin::Pin;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::task::{Context, Poll};
    use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

    struct MockStream {
        read_data: Cursor<Vec<u8>>,
        write_data: Vec<u8>,
    }

    struct Rsv1TestExtension;

    impl Extension for Rsv1TestExtension {
        fn name(&self) -> &str {
            "x-rsv1-test"
        }

        fn rsv_bits(&self) -> RsvBits {
            RsvBits::RSV1
        }

        fn negotiate(&mut self, _params: &[ExtensionParam]) -> Result<Vec<ExtensionParam>> {
            Ok(vec![])
        }

        fn encode(&mut self, _frame: &mut Frame) -> Result<()> {
            Ok(())
        }

        fn decode(&mut self, frame: &mut Frame) -> Result<()> {
            frame.rsv1 = false;
            Ok(())
        }
    }

    struct Rsv2DecodeTrackingExtension {
        decoded: Arc<AtomicBool>,
    }

    impl Extension for Rsv2DecodeTrackingExtension {
        fn name(&self) -> &str {
            "x-rsv2-test"
        }

        fn rsv_bits(&self) -> RsvBits {
            RsvBits {
                rsv1: false,
                rsv2: true,
                rsv3: false,
            }
        }

        fn negotiate(&mut self, _params: &[ExtensionParam]) -> Result<Vec<ExtensionParam>> {
            Ok(vec![])
        }

        fn encode(&mut self, _frame: &mut Frame) -> Result<()> {
            Ok(())
        }

        fn decode(&mut self, frame: &mut Frame) -> Result<()> {
            self.decoded.store(true, Ordering::SeqCst);
            frame.rsv2 = false;
            Ok(())
        }
    }

    impl MockStream {
        fn new(data: Vec<u8>) -> Self {
            Self {
                read_data: Cursor::new(data),
                write_data: Vec::new(),
            }
        }

        fn written(&self) -> &[u8] {
            &self.write_data
        }
    }

    impl AsyncRead for MockStream {
        fn poll_read(
            mut self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<std::io::Result<()>> {
            let pos = self.read_data.position() as usize;
            let data = self.read_data.get_ref();
            if pos >= data.len() {
                return Poll::Ready(Ok(()));
            }
            let remaining = &data[pos..];
            let to_copy = std::cmp::min(remaining.len(), buf.remaining());
            buf.put_slice(&remaining[..to_copy]);
            self.read_data.set_position((pos + to_copy) as u64);
            Poll::Ready(Ok(()))
        }
    }

    impl AsyncWrite for MockStream {
        fn poll_write(
            mut self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            self.write_data.extend_from_slice(buf);
            Poll::Ready(Ok(buf.len()))
        }

        fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }

        fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    #[test]
    fn test_connection_new() {
        let stream = MockStream::new(vec![]);
        let conn = Connection::new(stream, Role::Client, Config::client());
        assert_eq!(conn.state(), ConnectionState::Open);
        assert!(conn.is_open());
    }

    #[tokio::test]
    async fn test_send_text_message() {
        let stream = MockStream::new(vec![]);
        let mut conn = Connection::new(stream, Role::Server, Config::server());

        conn.send(Message::text("Hello")).await.unwrap();

        let written = conn.codec.into_inner().written().to_vec();
        assert_eq!(written[0], 0x81);
        assert_eq!(written[1], 0x05);
        assert_eq!(&written[2..7], b"Hello");
    }

    #[tokio::test]
    async fn test_send_binary_message() {
        let stream = MockStream::new(vec![]);
        let mut conn = Connection::new(stream, Role::Server, Config::server());

        conn.send(Message::binary(vec![1, 2, 3])).await.unwrap();

        let written = conn.codec.into_inner().written().to_vec();
        assert_eq!(written[0], 0x82);
        assert_eq!(written[1], 0x03);
        assert_eq!(&written[2..5], &[1, 2, 3]);
    }

    #[tokio::test]
    async fn test_recv_message() {
        // Masked "Hello": mask [0x37, 0xfa, 0x21, 0x3d], payload [0x7f, 0x9f, 0x4d, 0x51, 0x58]
        let data = vec![
            0x81, 0x85, 0x37, 0xfa, 0x21, 0x3d, 0x7f, 0x9f, 0x4d, 0x51, 0x58,
        ];
        let stream = MockStream::new(data);
        let mut conn = Connection::new(stream, Role::Server, Config::server());

        let msg = conn.recv().await.unwrap().unwrap();
        assert!(matches!(msg, Message::Text(s) if s == "Hello"));
    }

    #[tokio::test]
    async fn test_ping_pong() {
        // Masked ping "ping": mask [0x00, 0x00, 0x00, 0x00] (identity)
        let ping_frame = vec![0x89, 0x84, 0x00, 0x00, 0x00, 0x00, 0x70, 0x69, 0x6e, 0x67];
        let stream = MockStream::new(ping_frame);
        let mut conn = Connection::new(stream, Role::Server, Config::server());

        let msg = conn.recv().await.unwrap().unwrap();
        assert!(matches!(msg, Message::Ping(ref d) if d == &b"ping"[..]));
        let written = conn.codec.into_inner().written().to_vec();
        assert_eq!(written, vec![0x8a, 0x04, 0x70, 0x69, 0x6e, 0x67]);
    }

    #[tokio::test]
    async fn test_close_handshake() {
        // Masked close with code 1000: mask [0x00, 0x00, 0x00, 0x00], payload [0x03, 0xe8]
        let close_frame = vec![0x88, 0x82, 0x00, 0x00, 0x00, 0x00, 0x03, 0xe8];
        let stream = MockStream::new(close_frame);
        let mut conn = Connection::new(stream, Role::Server, Config::server());

        let msg = conn.recv().await.unwrap().unwrap();

        match msg {
            Message::Close(Some(cf)) => {
                assert_eq!(cf.code, CloseCode::Normal);
            }
            _ => panic!("Expected close message"),
        }

        assert_eq!(conn.state(), ConnectionState::Closed);
    }

    #[tokio::test]
    async fn test_state_transitions() {
        let stream = MockStream::new(vec![]);
        let mut conn = Connection::new(stream, Role::Server, Config::server());

        assert_eq!(conn.state(), ConnectionState::Open);
        assert!(conn.is_open());

        conn.close(CloseCode::Normal, "goodbye").await.unwrap();
        assert_eq!(conn.state(), ConnectionState::Closing);
        assert!(!conn.is_open());
    }

    #[tokio::test]
    async fn test_recv_binary_message() {
        // Masked [0x01, 0x02, 0x03]: mask [0x00, 0x00, 0x00, 0x00]
        let data = vec![0x82, 0x83, 0x00, 0x00, 0x00, 0x00, 0x01, 0x02, 0x03];
        let stream = MockStream::new(data);
        let mut conn = Connection::new(stream, Role::Server, Config::server());

        let msg = conn.recv().await.unwrap().unwrap();
        assert!(matches!(msg, Message::Binary(ref d) if d == &[1, 2, 3][..]));
    }

    #[tokio::test]
    async fn test_recv_pong() {
        // Masked pong "pong": mask [0x00, 0x00, 0x00, 0x00]
        let pong_frame = vec![0x8a, 0x84, 0x00, 0x00, 0x00, 0x00, 0x70, 0x6f, 0x6e, 0x67];
        let stream = MockStream::new(pong_frame);
        let mut conn = Connection::new(stream, Role::Server, Config::server());

        let msg = conn.recv().await.unwrap().unwrap();
        assert!(matches!(msg, Message::Pong(ref d) if d == &b"pong"[..]));
    }

    #[tokio::test]
    async fn test_send_close() {
        let stream = MockStream::new(vec![]);
        let mut conn = Connection::new(stream, Role::Server, Config::server());

        conn.close(CloseCode::Normal, "bye").await.unwrap();

        let written = conn.codec.into_inner().written().to_vec();
        assert_eq!(written[0], 0x88);
    }

    #[tokio::test]
    async fn test_send_close_message_transitions_state() {
        let stream = MockStream::new(vec![]);
        let mut conn = Connection::new(stream, Role::Server, Config::server());

        conn.send(Message::Close(None)).await.unwrap();
        assert_eq!(conn.state(), ConnectionState::Closing);
        assert!(matches!(
            conn.send(Message::text("after close")).await,
            Err(Error::ConnectionClosed(_))
        ));
    }

    #[tokio::test]
    async fn test_send_after_close_fails() {
        let stream = MockStream::new(vec![]);
        let mut conn = Connection::new(stream, Role::Server, Config::server());

        conn.close(CloseCode::Normal, "bye").await.unwrap();

        let result = conn.send(Message::text("test")).await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn test_send_ping_too_large_rejected() {
        let stream = MockStream::new(vec![]);
        let mut conn = Connection::new(stream, Role::Server, Config::server());

        let result = conn.send(Message::ping(vec![0u8; 126])).await;
        assert!(matches!(result, Err(Error::ControlFrameTooLarge(126))));
    }

    #[tokio::test]
    async fn test_recv_after_close_returns_none() {
        // Masked empty close: mask [0x00, 0x00, 0x00, 0x00]
        let close_frame = vec![0x88, 0x80, 0x00, 0x00, 0x00, 0x00];
        let stream = MockStream::new(close_frame);
        let mut conn = Connection::new(stream, Role::Server, Config::server());

        let _ = conn.recv().await;

        let msg = conn.recv().await.unwrap();
        assert!(msg.is_none());
    }

    #[tokio::test]
    async fn test_send_no_flush() {
        let stream = MockStream::new(vec![]);
        let mut conn = Connection::new(stream, Role::Server, Config::server());

        conn.send_no_flush(Message::text("Hello")).await.unwrap();

        // Even though we haven't flushed, MockStream's poll_write is immediate in this mock.
        // In a real AsyncWrite with buffering, it wouldn't reach the OS until flush.
        let written = conn.codec.into_inner().written().to_vec();
        assert_eq!(written[0], 0x81);
        assert_eq!(written[1], 0x05);
        assert_eq!(&written[2..7], b"Hello");
    }

    #[tokio::test]
    async fn test_send_batch() {
        let stream = MockStream::new(vec![]);
        let mut conn = Connection::new(stream, Role::Server, Config::server());

        let messages = vec![Message::text("One"), Message::text("Two")];

        conn.send_batch(messages).await.unwrap();

        let written = conn.codec.into_inner().written().to_vec();
        // First frame
        assert_eq!(written[0], 0x81);
        assert_eq!(written[1], 0x03);
        assert_eq!(&written[2..5], b"One");
        // Second frame
        assert_eq!(written[5], 0x81);
        assert_eq!(written[6], 0x03);
        assert_eq!(&written[7..10], b"Two");
    }

    #[tokio::test]
    async fn test_flush() {
        let stream = MockStream::new(vec![]);
        let mut conn = Connection::new(stream, Role::Server, Config::server());

        conn.send_no_flush(Message::text("test")).await.unwrap();
        conn.flush().await.unwrap();

        let written = conn.codec.into_inner().written().to_vec();
        assert_eq!(written[0], 0x81);
    }

    #[tokio::test]
    async fn test_recv_allows_rsv1_when_extension_negotiated() {
        // FIN=1 RSV1=1 OPCODE=Text, MASK=1 LEN=5, zero mask, payload "Hello"
        let data = vec![
            0xC1, 0x85, 0x00, 0x00, 0x00, 0x00, 0x48, 0x65, 0x6c, 0x6c, 0x6f,
        ];
        let stream = MockStream::new(data);

        let mut registry = ExtensionRegistry::new();
        registry.add(Box::new(Rsv1TestExtension)).unwrap();
        registry
            .configure(&[ExtensionOffer::new("x-rsv1-test")])
            .unwrap();

        let mut conn =
            Connection::with_extensions(stream, Role::Server, Config::server(), registry);

        let msg = conn.recv().await.unwrap().unwrap();
        assert!(matches!(msg, Message::Text(ref s) if s == "Hello"));
    }

    #[cfg(feature = "compression")]
    #[tokio::test]
    async fn test_recv_compressed_text_after_decompression() {
        use crate::extensions::Extension as _;
        use crate::extensions::deflate::{DeflateConfig, DeflateExtension};

        let text = "Hello compressed WebSocket! ".repeat(1000);
        let mut client_ext = DeflateExtension::client(DeflateConfig::default());
        client_ext.negotiate(&[]).unwrap();
        let mut frame = Frame::text(text.clone().into_bytes());
        client_ext.encode(&mut frame).unwrap();
        assert!(frame.rsv1);

        let mut wire = vec![0u8; frame.wire_size(true)];
        let n = frame.write(&mut wire, Some([0; 4])).unwrap();
        wire.truncate(n);

        let mut registry = ExtensionRegistry::new();
        registry
            .add(Box::new(DeflateExtension::server(DeflateConfig::default())))
            .unwrap();
        registry
            .configure(&[ExtensionOffer::parse("permessage-deflate").unwrap()])
            .unwrap();
        let stream = MockStream::new(wire);
        let mut conn =
            Connection::with_extensions(stream, Role::Server, Config::server(), registry);

        let msg = conn.recv().await.unwrap().unwrap();
        assert!(matches!(msg, Message::Text(ref s) if *s == text));
    }

    #[cfg(feature = "compression")]
    #[tokio::test]
    async fn test_recv_compressed_message_at_exact_limit() {
        use crate::config::Limits;
        use crate::extensions::Extension as _;
        use crate::extensions::deflate::{DeflateConfig, DeflateExtension};

        let mut seed = 0x1234_5678u64;
        let data: Vec<u8> = (0..262_144)
            .map(|_| {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                seed as u8
            })
            .collect();

        let mut client_ext = DeflateExtension::client(DeflateConfig::default());
        client_ext.negotiate(&[]).unwrap();
        let mut frame = Frame::binary(data.clone());
        client_ext.encode(&mut frame).unwrap();
        assert!(frame.payload().len() > data.len());

        let mut wire = vec![0u8; frame.wire_size(true)];
        let n = frame.write(&mut wire, Some([0; 4])).unwrap();
        wire.truncate(n);

        let mut registry = ExtensionRegistry::new();
        registry
            .add(Box::new(DeflateExtension::server(DeflateConfig::default())))
            .unwrap();
        registry
            .configure(&[ExtensionOffer::parse("permessage-deflate").unwrap()])
            .unwrap();
        let limits = Limits::new(1024 * 1024, 262_144, 128, 8192);
        let config = Config::server().with_limits(limits);
        let stream = MockStream::new(wire);
        let mut conn = Connection::with_extensions(stream, Role::Server, config, registry);

        let msg = conn.recv().await.unwrap().unwrap();
        assert!(matches!(msg, Message::Binary(ref b) if b.as_ref() == data.as_slice()));
    }

    #[cfg(feature = "compression")]
    #[tokio::test]
    async fn test_recv_enforces_message_limit_after_decompression() {
        use crate::extensions::Extension as _;
        use crate::extensions::deflate::{DeflateConfig, DeflateExtension};

        let block: Vec<u8> = {
            let mut seed = 0x1234_5678u64;
            (0..4096)
                .map(|_| {
                    seed ^= seed << 13;
                    seed ^= seed >> 7;
                    seed ^= seed << 17;
                    seed as u8
                })
                .collect()
        };
        let mut data = Vec::new();
        for _ in 0..70 {
            data.extend_from_slice(&block);
        }

        let mut client_ext = DeflateExtension::client(DeflateConfig::default());
        client_ext.negotiate(&[]).unwrap();
        let mut frame = Frame::binary(data);
        client_ext.encode(&mut frame).unwrap();
        assert!(frame.payload().len() < 64 * 1024);

        let mut wire = vec![0u8; frame.wire_size(true)];
        let n = frame.write(&mut wire, Some([0; 4])).unwrap();
        wire.truncate(n);

        let mut registry = ExtensionRegistry::new();
        registry
            .add(Box::new(DeflateExtension::server(DeflateConfig::default())))
            .unwrap();
        registry
            .configure(&[ExtensionOffer::parse("permessage-deflate").unwrap()])
            .unwrap();
        let config = Config::server().with_limits(crate::config::Limits::embedded());
        let stream = MockStream::new(wire);
        let mut conn = Connection::with_extensions(stream, Role::Server, config, registry);

        let result = conn.recv().await;
        assert!(matches!(result, Err(Error::MessageTooLarge { .. })));
    }

    #[cfg(feature = "compression")]
    #[tokio::test]
    async fn test_recv_fragmented_compressed_invalid_utf8_rejected() {
        use crate::extensions::Extension as _;
        use crate::extensions::deflate::{DeflateConfig, DeflateExtension};

        let mut client_ext = DeflateExtension::client(DeflateConfig::default());
        client_ext.negotiate(&[]).unwrap();
        let mut compressed = Frame::new(true, OpCode::Text, vec![0xF0, 0x28, 0x8C, 0x28]);
        client_ext.encode(&mut compressed).unwrap();
        let payload = compressed.into_payload_bytes();
        assert!(payload.len() >= 2);
        let split = payload.len() / 2;

        let mut first = Frame::new(false, OpCode::Text, payload[..split].to_vec());
        first.rsv1 = true;
        let second = Frame::new(true, OpCode::Continuation, payload[split..].to_vec());

        let mut wire = Vec::new();
        for frame in [&first, &second] {
            let mut buf = vec![0u8; frame.wire_size(true)];
            let n = frame.write(&mut buf, Some([0; 4])).unwrap();
            wire.extend_from_slice(&buf[..n]);
        }

        let mut registry = ExtensionRegistry::new();
        registry
            .add(Box::new(DeflateExtension::server(DeflateConfig::default())))
            .unwrap();
        registry
            .configure(&[ExtensionOffer::parse("permessage-deflate").unwrap()])
            .unwrap();
        let stream = MockStream::new(wire);
        let mut conn =
            Connection::with_extensions(stream, Role::Server, Config::server(), registry);

        let result = conn.recv().await;
        assert!(matches!(result, Err(Error::InvalidUtf8)));
        assert_eq!(conn.state(), ConnectionState::Closed);
    }

    #[tokio::test]
    async fn test_recv_decodes_negotiated_rsv2_extension() {
        // FIN=1 RSV2=1 OPCODE=Text, MASK=1 LEN=5, zero mask, payload "Hello"
        let data = vec![
            0xA1, 0x85, 0x00, 0x00, 0x00, 0x00, 0x48, 0x65, 0x6c, 0x6c, 0x6f,
        ];
        let stream = MockStream::new(data);

        let decoded = Arc::new(AtomicBool::new(false));
        let mut registry = ExtensionRegistry::new();
        registry
            .add(Box::new(Rsv2DecodeTrackingExtension {
                decoded: decoded.clone(),
            }))
            .unwrap();
        registry
            .configure(&[ExtensionOffer::new("x-rsv2-test")])
            .unwrap();

        let mut conn =
            Connection::with_extensions(stream, Role::Server, Config::server(), registry);

        let msg = conn.recv().await.unwrap().unwrap();
        assert!(matches!(msg, Message::Text(ref s) if s == "Hello"));
        assert!(decoded.load(Ordering::SeqCst));
    }
}
