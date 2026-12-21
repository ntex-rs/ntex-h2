use ntex_bytes::BufMut;

use crate::frame::{Frame, FrameError, Head, Kind, StreamId};

const ACK_FLAG: u8 = 0x1;

pub(super) type Payload = [u8; 8];

/// A `PING` frame (RFC 9113 §6.7).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Ping {
    ack: bool,
    payload: Payload,
}

impl Ping {
    /// Creates a `PING` request.
    pub fn new(payload: Payload) -> Ping {
        Ping { ack: false, payload }
    }

    /// Creates a `PING` response; the payload must match the request.
    pub fn pong(payload: Payload) -> Ping {
        Ping { ack: true, payload }
    }

    /// Returns `true` if this is a `PING` response (the `ACK` flag is set).
    pub fn is_ack(&self) -> bool {
        self.ack
    }

    /// Returns the opaque 8-byte payload.
    pub fn payload(&self) -> &Payload {
        &self.payload
    }

    /// Consumes the frame and returns its payload.
    pub fn into_payload(self) -> Payload {
        self.payload
    }

    /// Parses a `PING` frame payload.
    ///
    /// Fails with [`FrameError::InvalidStreamId`] if the stream ID is not zero, and with
    /// [`FrameError::BadFrameSize`] if the payload is not 8 bytes.
    pub fn load(head: Head, bytes: &[u8]) -> Result<Ping, FrameError> {
        debug_assert_eq!(head.kind(), crate::frame::Kind::Ping);

        // PING is connection-level; any other stream ID is a connection error of type
        // PROTOCOL_ERROR (RFC 9113 §6.7)
        if !head.stream_id().is_zero() {
            return Err(FrameError::InvalidStreamId);
        }

        // Any other length is a connection error of type FRAME_SIZE_ERROR (RFC 9113 §6.7)
        if bytes.len() != 8 {
            return Err(FrameError::BadFrameSize);
        }

        let mut payload = [0; 8];
        payload.copy_from_slice(bytes);

        let ack = head.flag() & ACK_FLAG != 0;

        Ok(Ping { ack, payload })
    }

    /// Encodes the frame, including the frame header.
    pub fn encode<B: BufMut>(&self, dst: &mut B) {
        let sz = self.payload.len();
        log::trace!("encoding PING; ack={} len={}", self.ack, sz);

        let flags = if self.ack { ACK_FLAG } else { 0 };
        let head = Head::new(Kind::Ping, flags, StreamId::zero());

        let mut buf = [0u8; 17];
        buf[..9].copy_from_slice(&head.to_bytes(sz));
        buf[9..].copy_from_slice(&self.payload);
        dst.put_slice(&buf);
    }
}

impl From<Ping> for Frame {
    fn from(src: Ping) -> Frame {
        Frame::Ping(src)
    }
}
