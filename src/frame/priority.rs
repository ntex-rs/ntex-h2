use crate::frame::{Frame, FrameError, Head, StreamId};

/// A `PRIORITY` frame (RFC 9113 §6.3).
///
/// Stream priorities are parsed and validated, but not used.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct Priority {
    stream_id: StreamId,
    dependency: StreamDependency,
}

/// Stream dependency, carried by `PRIORITY` and `HEADERS` frames.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct StreamDependency {
    dependency_id: StreamId,

    /// Priority weight minus one, as sent on the wire: 0-255 for weights 1-256
    /// (RFC 7540 §5.3.2)
    weight: u8,

    is_exclusive: bool,
}

impl Priority {
    /// Parses a `PRIORITY` frame payload.
    ///
    /// Fails with [`FrameError::InvalidPayloadLength`] if the payload is not 5 bytes, and
    /// with [`FrameError::InvalidDependencyId`] if the stream depends on itself.
    pub fn load(head: Head, payload: &[u8]) -> Result<Self, FrameError> {
        let dependency = StreamDependency::load(payload)?;

        if dependency.dependency_id() == head.stream_id() {
            return Err(FrameError::InvalidDependencyId);
        }

        Ok(Priority {
            stream_id: head.stream_id(),
            dependency,
        })
    }
}

impl From<Priority> for Frame {
    fn from(src: Priority) -> Self {
        Frame::Priority(src)
    }
}

// ===== impl StreamDependency =====

impl StreamDependency {
    /// Creates a stream dependency; `weight` is the priority weight minus one.
    pub fn new(dependency_id: StreamId, weight: u8, is_exclusive: bool) -> Self {
        StreamDependency {
            dependency_id,
            weight,
            is_exclusive,
        }
    }

    /// Parses the 5-byte stream dependency field.
    ///
    /// Fails with [`FrameError::InvalidPayloadLength`] if `src` is not 5 bytes.
    pub fn load(src: &[u8]) -> Result<Self, FrameError> {
        if src.len() != 5 {
            return Err(FrameError::InvalidPayloadLength);
        }

        // The high bit is the exclusive flag
        let (dependency_id, is_exclusive) = StreamId::parse(&src[..4]);

        let weight = src[4];

        Ok(StreamDependency::new(dependency_id, weight, is_exclusive))
    }

    /// Returns the id of the stream this stream depends on.
    pub fn dependency_id(&self) -> StreamId {
        self.dependency_id
    }
}
