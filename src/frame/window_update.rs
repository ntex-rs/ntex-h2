use crate::frame::{self, FrameError, Head, Kind, StreamId};

use ntex_bytes::BufMut;

const SIZE_INCREMENT_MASK: u32 = 1 << 31;

/// A `WINDOW_UPDATE` frame that increases a flow-control window (RFC 9113 §6.9).
#[derive(Debug, Copy, Clone, Eq, PartialEq)]
pub struct WindowUpdate {
    stream_id: StreamId,
    size_increment: u32,
}

impl WindowUpdate {
    /// Creates a `WINDOW_UPDATE` frame. Stream ID 0 updates the connection window.
    ///
    /// `size_increment` must be between 1 and 2^31 - 1 (RFC 9113 §6.9); it is not
    /// checked.
    pub fn new(stream_id: StreamId, size_increment: u32) -> WindowUpdate {
        WindowUpdate {
            stream_id,
            size_increment,
        }
    }

    /// Returns the stream ID, 0 for the connection window.
    pub fn stream_id(&self) -> StreamId {
        self.stream_id
    }

    #[allow(clippy::cast_possible_wrap)]
    /// Returns the window size increment.
    pub fn size_increment(&self) -> i32 {
        self.size_increment as i32
    }

    /// Parses a `WINDOW_UPDATE` frame payload.
    ///
    /// Fails with [`FrameError::BadFrameSize`] if the payload is not 4 bytes. A zero
    /// increment is not rejected here.
    pub fn load(head: Head, payload: &[u8]) -> Result<WindowUpdate, FrameError> {
        debug_assert_eq!(head.kind(), crate::frame::Kind::WindowUpdate);
        if payload.len() != 4 {
            return Err(FrameError::BadFrameSize);
        }

        // The reserved high bit MUST be ignored (RFC 9113 §6.9)
        let size_increment = unpack_octets_4!(payload, 0, u32) & !SIZE_INCREMENT_MASK;

        Ok(WindowUpdate {
            stream_id: head.stream_id(),
            size_increment,
        })
    }

    /// Encodes the frame, including the frame header.
    pub fn encode<B: BufMut>(&self, dst: &mut B) {
        log::trace!(
            "encoding WINDOW_UPDATE; id={:?}, inc={}",
            self.stream_id,
            self.size_increment
        );
        let head = Head::new(Kind::WindowUpdate, 0, self.stream_id);
        let mut buf = [0u8; 13];
        buf[..9].copy_from_slice(&head.to_bytes(4));
        buf[9..].copy_from_slice(&self.size_increment.to_be_bytes());
        dst.put_slice(&buf);
    }
}

impl From<WindowUpdate> for frame::Frame {
    fn from(src: WindowUpdate) -> Self {
        frame::Frame::WindowUpdate(src)
    }
}
