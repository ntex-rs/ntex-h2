//! HTTP/2 frame types, constants, and parsing errors.

use std::fmt;

/// A helper macro that unpacks a sequence of 4 bytes found in the buffer with
/// the given identifier, starting at the given offset, into the given integer
/// type. Obviously, the integer type should be able to support at least 4
/// bytes.
///
/// # Examples
///
/// ```ignore
/// # // We ignore this doctest because the macro is not exported.
/// let buf: [u8; 4] = [0, 0, 0, 1];
/// assert_eq!(1u32, unpack_octets_4!(buf, 0, u32));
/// ```
macro_rules! unpack_octets_4 {
    // TODO: Get rid of this macro
    ($buf:expr, $offset:expr, $tip:ty) => {
        (($buf[$offset + 0] as $tip) << 24)
            | (($buf[$offset + 1] as $tip) << 16)
            | (($buf[$offset + 2] as $tip) << 8)
            | (($buf[$offset + 3] as $tip) << 0)
    };
}

#[cfg(test)]
mod tests {
    /// STATEMENT: `unpack_octets_4!` interprets four bytes in network byte order.
    ///
    /// HOW:
    /// - Provide the byte array `[0, 0, 0, 1]` at offset zero.
    /// - Expand the macro with output type `u32` and assert the result is 1.
    #[test]
    fn test_unpack_octets_4() {
        let buf: [u8; 4] = [0, 0, 0, 1];
        assert_eq!(1u32, unpack_octets_4!(buf, 0, u32));
    }
}

mod data;
mod go_away;
mod head;
mod headers;
mod ping;
mod priority;
mod protocol;
mod reason;
mod reset;
mod settings;
mod stream_id;
mod util;
mod window_update;

pub use self::data::Data;
pub use self::go_away::GoAway;
pub use self::head::{Head, Kind};
pub(crate) use self::headers::{Fields, HeadersFlag, encode_headers_ref};
#[allow(deprecated)]
pub use self::headers::{Headers, PseudoHeaders, get_header_map, recycle_header_map, release_header_map};
pub use self::ping::Ping;
pub use self::priority::{Priority, StreamDependency};
pub use self::protocol::Protocol;
pub use self::reason::Reason;
pub use self::reset::Reset;
pub use self::settings::Settings;
pub use self::stream_id::{StreamId, StreamIdOverflow};
pub use self::window_update::WindowUpdate;

// Re-export some constants
pub use self::settings::{
    DEFAULT_INITIAL_WINDOW_SIZE, DEFAULT_MAX_FRAME_SIZE, DEFAULT_SETTINGS_HEADER_TABLE_SIZE,
    MAX_INITIAL_WINDOW_SIZE, MAX_MAX_FRAME_SIZE,
};

use crate::hpack;

/// HTTP/2 frame payload length type.
pub type FrameSize = u32;
/// HTTP/2 flow-control window size type.
pub type WindowSize = u32;

/// Encoded HTTP/2 frame header length in bytes.
pub const HEADER_LEN: usize = 9;

/// Payload size threshold below which frame headers and payloads are written
/// together into the current `BytePages` page. Matches `ntex-bytes`'s
/// `APPEND_COPY_LIMIT`.
pub(crate) const SMALL_DATA_SIZE: usize = 4096;

/// Decoded HTTP/2 frame.
#[derive(Clone, PartialEq, Eq)]
pub enum Frame {
    /// DATA frame.
    Data(Data),
    /// HEADERS frame.
    Headers(Headers),
    /// PRIORITY frame.
    Priority(Priority),
    /// SETTINGS frame.
    Settings(Settings),
    /// PING frame.
    Ping(Ping),
    /// `GOAWAY` frame.
    GoAway(GoAway),
    /// `WINDOW_UPDATE` frame.
    WindowUpdate(WindowUpdate),
    /// `RST_STREAM` frame.
    Reset(Reset),
    /// A received frame that is invalid for its stream only.
    ///
    /// The codec reports stream-level errors as this frame instead of a
    /// decode error, the connection remains usable.
    Invalid(InvalidFrame),
}

impl fmt::Debug for Frame {
    fn fmt(&self, fmt: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Frame::Data(frame) => fmt::Debug::fmt(frame, fmt),
            Frame::Headers(frame) => fmt::Debug::fmt(frame, fmt),
            Frame::Priority(frame) => fmt::Debug::fmt(frame, fmt),
            Frame::Settings(frame) => fmt::Debug::fmt(frame, fmt),
            Frame::Ping(frame) => fmt::Debug::fmt(frame, fmt),
            Frame::GoAway(frame) => fmt::Debug::fmt(frame, fmt),
            Frame::WindowUpdate(frame) => fmt::Debug::fmt(frame, fmt),
            Frame::Reset(frame) => fmt::Debug::fmt(frame, fmt),
            Frame::Invalid(frame) => fmt::Debug::fmt(frame, fmt),
        }
    }
}

/// A received frame that is invalid for its stream only (RFC 9113 §5.4.2).
///
/// The HPACK state is updated before the frame is reported, so the
/// connection can continue.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub struct InvalidFrame {
    kind: Kind,
    stream_id: StreamId,
    error: FrameError,
    end_stream: bool,
}

impl InvalidFrame {
    pub(crate) fn new(kind: Kind, stream_id: StreamId, error: FrameError, end_stream: bool) -> Self {
        InvalidFrame {
            kind,
            stream_id,
            error,
            end_stream,
        }
    }

    /// Returns the kind of the invalid frame.
    pub fn kind(&self) -> Kind {
        self.kind
    }

    /// Returns the stream identifier of the invalid frame.
    pub fn stream_id(&self) -> StreamId {
        self.stream_id
    }

    /// Returns the reason why the frame is invalid.
    pub fn error(&self) -> FrameError {
        self.error
    }

    /// Checks if the frame closes the sender's side of the stream.
    pub(crate) fn is_end_stream(&self) -> bool {
        self.end_stream
    }
}

impl From<InvalidFrame> for Frame {
    fn from(src: InvalidFrame) -> Self {
        Frame::Invalid(src)
    }
}

/// Errors that can occur during parsing an HTTP/2 frame.
#[derive(thiserror::Error, Debug, Copy, Clone, PartialEq, Eq)]
pub enum FrameError {
    /// A PING, GOAWAY or `WINDOW_UPDATE` frame has an invalid length.
    #[error("Invalid frame length")]
    BadFrameSize,

    /// Frame size exceeded
    #[error("Frame size exceeded")]
    MaxFrameSize,

    /// The padding length was larger than the frame-header-specified
    /// length of the payload.
    #[error("The padding length was larger than the frame-header-specified length of the payload")]
    TooMuchPadding,

    /// Headers frame contains too many headers, or the header list is too large
    #[error("Headers frame contains too many headers")]
    TooManyHeaders(StreamId),

    /// An invalid setting value was provided
    #[error("An invalid setting value was provided")]
    InvalidSettingValue,

    /// `SETTINGS_INITIAL_WINDOW_SIZE` value is above the maximum window size
    #[error("Initial window size is above the maximum window size")]
    InvalidInitialWindowSize,

    /// The payload length specified by the frame header was not the
    /// value necessary for the specific frame type.
    #[error(
        "The payload length specified by the frame header was not the value necessary for the specific frame type"
    )]
    InvalidPayloadLength,

    /// Received a payload with an ACK settings frame
    #[error("Received a payload with an ACK settings frame")]
    InvalidPayloadAckSettings,

    /// An invalid stream identifier was provided.
    ///
    /// This is returned if a SETTINGS or PING frame is received with a stream
    /// identifier other than zero.
    #[error("An invalid stream identifier was provided")]
    InvalidStreamId,

    /// A request or response is malformed.
    #[error("A request or response is malformed")]
    MalformedMessage,

    /// An invalid stream dependency ID was provided
    ///
    /// This is returned if a HEADERS or PRIORITY frame is received with an
    /// invalid stream identifier.
    #[error("An invalid stream dependency ID was provided")]
    InvalidDependencyId,

    /// An invalid connection preface: wrong client preface bytes, or a first
    /// frame of unknown type.
    #[error("An invalid preface")]
    InvalidPreface,

    /// Unexpected push promise
    #[error("Unexpected push promise")]
    UnexpectedPushPromise,

    /// Continuation related error
    #[error("{0}")]
    Continuation(#[from] FrameContinuationError),

    /// Failed to perform HPACK decoding
    #[error("{0}")]
    Hpack(#[from] hpack::DecoderError),
}

impl FrameError {
    /// Returns the error code for the frame error.
    pub fn reason(&self) -> Reason {
        match self {
            FrameError::BadFrameSize
            | FrameError::MaxFrameSize
            | FrameError::InvalidPayloadLength
            | FrameError::InvalidPayloadAckSettings => Reason::FRAME_SIZE_ERROR,
            FrameError::InvalidInitialWindowSize => Reason::FLOW_CONTROL_ERROR,
            FrameError::TooManyHeaders(_) => Reason::REFUSED_STREAM,
            FrameError::Hpack(
                hpack::DecoderError::InvalidUtf8
                | hpack::DecoderError::InvalidStatusCode
                | hpack::DecoderError::InvalidPseudoheader,
            ) => Reason::PROTOCOL_ERROR,
            FrameError::Hpack(_) => Reason::COMPRESSION_ERROR,
            _ => Reason::PROTOCOL_ERROR,
        }
    }
}

/// Errors involving a HEADERS/CONTINUATION frame sequence.
#[derive(thiserror::Error, Debug, Copy, Clone, PartialEq, Eq)]
pub enum FrameContinuationError {
    /// Continuation frame is expected
    #[error("Continuation frame is expected")]
    Expected,

    /// Continuation frame is unexpected
    #[error("Continuation frame is unexpected")]
    Unexpected,

    /// Continuation frame's stream id is unexpected
    #[error("Continuation frame's stream id is unexpected")]
    UnknownStreamId,

    /// Max left over size
    #[error("Max left over size")]
    MaxLeftoverSize,

    /// Max count of Continuations
    #[error("Max count of Continuations")]
    MaxContinuations,
}
