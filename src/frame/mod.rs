//! HTTP/2 frame types, constants, and parsing errors.

use std::fmt;

/// Reads 4 big-endian bytes of `$buf` at `$offset` as the integer type `$tip`.
///
/// `$tip` must be at least 4 bytes wide.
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

/// Largest payload that is copied into the current `BytePages` page together with
/// its frame header; larger payloads are appended without copying.
///
/// Matches `APPEND_COPY_LIMIT` of `ntex-bytes`.
pub(crate) const SMALL_DATA_SIZE: usize = 4096;

/// Decoded HTTP/2 frame.
#[derive(Clone, PartialEq, Eq)]
pub enum Frame {
    /// `DATA` frame.
    Data(Data),
    /// `HEADERS` frame, with the complete header block of any `CONTINUATION` frames.
    Headers(Headers),
    /// `PRIORITY` frame.
    Priority(Priority),
    /// `SETTINGS` frame.
    Settings(Settings),
    /// `PING` frame.
    Ping(Ping),
    /// `GOAWAY` frame.
    GoAway(GoAway),
    /// `WINDOW_UPDATE` frame.
    WindowUpdate(WindowUpdate),
    /// `RST_STREAM` frame.
    Reset(Reset),
    /// A received frame that is invalid for its stream only.
    ///
    /// The codec reports stream errors as this frame instead of a decode error, so the
    /// connection stays usable. The encoder ignores it.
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
/// Reported for a `HEADERS` frame whose header block is malformed or too large, or whose
/// stream depends on itself, and for an invalid `PRIORITY` frame. The header block is still
/// decoded, so the HPACK state stays in sync and the connection can continue.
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

    /// Returns `true` if the frame has the `END_STREAM` flag.
    pub(crate) fn is_end_stream(&self) -> bool {
        self.end_stream
    }
}

impl From<InvalidFrame> for Frame {
    fn from(src: InvalidFrame) -> Self {
        Frame::Invalid(src)
    }
}

/// Error found while decoding a frame.
///
/// [`reason`](Self::reason) returns the error code sent to the peer.
#[derive(thiserror::Error, Debug, Copy, Clone, PartialEq, Eq)]
pub enum FrameError {
    /// A `PING`, `GOAWAY` or `WINDOW_UPDATE` frame has an invalid length.
    #[error("Invalid frame length")]
    BadFrameSize,

    /// A frame payload is larger than the maximum frame size.
    #[error("Frame size exceeded")]
    MaxFrameSize,

    /// The padding does not fit in the frame payload, or a padded `DATA` frame has no pad
    /// length field.
    #[error("The padding length was larger than the frame-header-specified length of the payload")]
    TooMuchPadding,

    /// A header block has too many fields, or its header list size is too large.
    ///
    /// This is a stream error for the given stream.
    #[error("Headers frame contains too many headers")]
    TooManyHeaders(StreamId),

    /// A `SETTINGS_ENABLE_PUSH`, `SETTINGS_ENABLE_CONNECT_PROTOCOL` or
    /// `SETTINGS_MAX_FRAME_SIZE` value is out of range.
    #[error("An invalid setting value was provided")]
    InvalidSettingValue,

    /// A `SETTINGS_INITIAL_WINDOW_SIZE` value is above 2^31 - 1.
    #[error("Initial window size is above the maximum window size")]
    InvalidInitialWindowSize,

    /// A `RST_STREAM`, `PRIORITY` or `SETTINGS` frame has an invalid payload length.
    #[error(
        "The payload length specified by the frame header was not the value necessary for the specific frame type"
    )]
    InvalidPayloadLength,

    /// A `SETTINGS` acknowledgment has a payload.
    #[error("Received a payload with an ACK settings frame")]
    InvalidPayloadAckSettings,

    /// A frame has an invalid stream ID.
    ///
    /// Returned for a `SETTINGS`, `PING` or `GOAWAY` frame on a stream other than zero,
    /// and for a `DATA`, `HEADERS` or `PRIORITY` frame on stream zero.
    #[error("An invalid stream identifier was provided")]
    InvalidStreamId,

    /// A header block is malformed (RFC 9113 §8.1.1), or a `HEADERS` frame is too short
    /// for its pad length or priority fields.
    ///
    /// A malformed header block is a stream error.
    #[error("A request or response is malformed")]
    MalformedMessage,

    /// A `HEADERS` or `PRIORITY` frame makes a stream depend on itself (RFC 7540 §5.3.1).
    #[error("An invalid stream dependency ID was provided")]
    InvalidDependencyId,

    /// An invalid connection preface: wrong client preface bytes, or a first frame of
    /// unknown type.
    #[error("An invalid preface")]
    InvalidPreface,

    /// A `PUSH_PROMISE` frame was received; server push is not supported.
    #[error("Unexpected push promise")]
    UnexpectedPushPromise,

    /// Invalid `CONTINUATION` frame sequence.
    #[error("{0}")]
    Continuation(#[from] FrameContinuationError),

    /// HPACK decoding failed.
    #[error("{0}")]
    Hpack(#[from] hpack::DecoderError),
}

impl FrameError {
    /// Returns the error code to send to the peer.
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

/// Error in a `HEADERS` and `CONTINUATION` frame sequence.
#[derive(thiserror::Error, Debug, Copy, Clone, PartialEq, Eq)]
pub enum FrameContinuationError {
    /// A frame other than `CONTINUATION` arrived inside a header block.
    #[error("Continuation frame is expected")]
    Expected,

    /// A `CONTINUATION` frame arrived outside of a header block.
    #[error("Continuation frame is unexpected")]
    Unexpected,

    /// A `CONTINUATION` frame is on a different stream than its header block.
    #[error("Continuation frame's stream id is unexpected")]
    UnknownStreamId,

    /// The encoded header block is larger than the maximum header list size.
    #[error("Max left over size")]
    MaxLeftoverSize,

    /// A header block has more `CONTINUATION` frames than allowed.
    #[error("Max count of Continuations")]
    MaxContinuations,
}
