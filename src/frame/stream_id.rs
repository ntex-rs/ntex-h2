/// A 31-bit stream ID ([RFC 9113 §5.1.1][Section 5.1.1]).
///
/// Client-initiated streams use odd IDs and server-initiated streams use even IDs. Stream
/// ID 0 is reserved for connection-level frames.
///
/// [Section 5.1.1]: https://www.rfc-editor.org/rfc/rfc9113#section-5.1.1
#[derive(Debug, Copy, Clone, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct StreamId(u32);

/// Error returned when no further stream ID is available.
#[derive(Debug, Copy, Clone)]
pub struct StreamIdOverflow;

const STREAM_ID_MASK: u32 = 1 << 31;

impl StreamId {
    /// Stream ID 0, used by connection-level frames.
    pub const CON: StreamId = StreamId(0);

    /// Stream ID 1, the first client-initiated stream.
    pub const CLIENT: StreamId = StreamId(1);

    /// The largest stream ID, 2^31 - 1.
    pub const MAX: StreamId = StreamId(u32::MAX >> 1);

    /// Parses a 4-byte stream ID; also returns its high bit, which is cleared from the id.
    ///
    /// # Panics
    ///
    /// Panics if `buf` is shorter than 4 bytes.
    #[inline]
    pub fn parse(buf: &[u8]) -> (StreamId, bool) {
        let mut ubuf = [0; 4];
        ubuf.copy_from_slice(&buf[0..4]);
        let unpacked = u32::from_be_bytes(ubuf);
        let flag = unpacked & STREAM_ID_MASK == STREAM_ID_MASK;

        // The high bit is reserved and MUST be ignored on receipt (RFC 9113 §4.1); a stream
        // dependency uses it as the exclusive flag
        (StreamId(unpacked & !STREAM_ID_MASK), flag)
    }

    /// Returns `true` if the id is odd, a client-initiated stream.
    pub const fn is_client_initiated(&self) -> bool {
        let id = self.0;
        id != 0 && !id.is_multiple_of(2)
    }

    /// Returns `true` if the id is even and not zero, a server-initiated stream.
    pub const fn is_server_initiated(&self) -> bool {
        let id = self.0;
        id != 0 && id.is_multiple_of(2)
    }

    /// Returns stream ID 0, used by connection-level frames.
    #[inline]
    pub const fn zero() -> StreamId {
        StreamId::CON
    }

    /// Returns `true` if the id is zero.
    pub const fn is_zero(&self) -> bool {
        self.0 == 0
    }

    /// Returns the next id initiated by the same peer, `self + 2`.
    ///
    /// Fails with [`StreamIdOverflow`] if the result is above [`StreamId::MAX`].
    pub const fn next_id(&self) -> Result<StreamId, StreamIdOverflow> {
        let next = self.0 + 2;
        if next > StreamId::MAX.0 {
            Err(StreamIdOverflow)
        } else {
            Ok(StreamId(next))
        }
    }
}

impl From<u32> for StreamId {
    /// Converts a `u32` to a stream ID.
    ///
    /// # Panics
    ///
    /// Panics if the reserved high bit is set.
    fn from(src: u32) -> Self {
        assert_eq!(src & STREAM_ID_MASK, 0, "invalid stream ID -- MSB is set");
        StreamId(src)
    }
}

impl From<StreamId> for u32 {
    fn from(src: StreamId) -> Self {
        src.0
    }
}

impl PartialEq<u32> for StreamId {
    fn eq(&self, other: &u32) -> bool {
        self.0 == *other
    }
}
