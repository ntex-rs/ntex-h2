use ntex_error::{Error, ErrorDiagnostic};

pub use crate::codec::EncoderError;

use crate::frame::{self, GoAway, Reason, StreamId};
use crate::stream::StreamRef;

/// HTTP/2 connection-level protocol error.
#[derive(Debug, Copy, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ConnectionError {
    /// The connection is closed with a `GOAWAY` frame, sent or received, with this reason.
    #[error("Go away: {0}")]
    GoAway(Reason),
    /// A frame referenced an idle stream or stream 0.
    #[error("Unknown stream id in {0} frame")]
    UnknownStream(&'static str),
    /// Frame encoding failed.
    #[error("Encoder error: {0}")]
    Encoder(#[from] EncoderError),
    /// Frame decoding failed.
    #[error("Decoder error: {0}")]
    Decoder(#[from] frame::FrameError),
    /// A frame was received for a closed stream.
    #[error("{0:?} is closed, {1}")]
    StreamClosed(StreamId, &'static str),
    /// A `HEADERS` frame used an invalid stream identifier, such as a closed or reused one.
    #[error("An invalid stream identifier was provided: {0}")]
    InvalidStreamId(&'static str),
    /// A `SETTINGS` acknowledgment was received when none was expected.
    #[error("Unexpected setting ack received")]
    UnexpectedSettingsAck,
    /// The first frame from the peer is not `SETTINGS`.
    #[error("First frame is not SETTINGS")]
    MissingSettings,
    /// A server sent `SETTINGS_ENABLE_PUSH` set to 1.
    #[error("Server sent SETTINGS_ENABLE_PUSH set to 1")]
    UnexpectedEnablePush,
    /// A connection `WINDOW_UPDATE` increment was zero.
    #[error("Window update value is zero")]
    ZeroWindowUpdateValue,
    /// A connection `WINDOW_UPDATE`, or a change of `SETTINGS_INITIAL_WINDOW_SIZE`,
    /// overflowed a flow-control window.
    #[error("Window value is overflowed")]
    WindowValueOverflow,
    /// The peer sent more data than the connection receive window allows.
    #[error("Connection receive window is exceeded")]
    RecvWindowExceeded,
    /// Too many of the peer's streams were reset (rapid reset).
    #[error("Stream rapid reset count achieved")]
    StreamResetsLimit,
    /// The peer did not acknowledge a keep-alive `PING` in time.
    #[error("Keep-alive timeout")]
    KeepaliveTimeout,
    /// The peer did not acknowledge the local settings in time.
    #[error("Settings acknowledgment timeout")]
    SettingsTimeout,
    /// A frame was not received completely in time.
    #[error("Read timeout")]
    ReadTimeout,
    /// The write buffer was not sent in time.
    #[error("Write timeout")]
    WriteTimeout,
}

impl ConnectionError {
    /// Returns the `GOAWAY` frame that reports this error to the peer.
    pub fn to_goaway(&self) -> GoAway {
        match self {
            ConnectionError::GoAway(reason) => GoAway::new(*reason),
            ConnectionError::Encoder(_) => {
                GoAway::new(Reason::PROTOCOL_ERROR).set_data("Error during frame encoding")
            }
            ConnectionError::Decoder(err) => GoAway::new(err.reason()).set_data(err.to_string()),
            ConnectionError::MissingSettings => {
                GoAway::new(Reason::PROTOCOL_ERROR).set_data("First frame is not SETTINGS")
            }
            ConnectionError::UnexpectedEnablePush => {
                GoAway::new(Reason::PROTOCOL_ERROR).set_data("Server enabled push")
            }
            ConnectionError::UnknownStream(_) => {
                GoAway::new(Reason::PROTOCOL_ERROR).set_data("Unknown stream")
            }
            ConnectionError::InvalidStreamId(_) => {
                GoAway::new(Reason::PROTOCOL_ERROR).set_data("An invalid stream identifier was provided")
            }
            ConnectionError::StreamClosed(s, _) => {
                GoAway::new(Reason::STREAM_CLOSED).set_data(format!("{s:?} is closed"))
            }
            ConnectionError::UnexpectedSettingsAck => {
                GoAway::new(Reason::PROTOCOL_ERROR).set_data("Received unexpected settings ack")
            }
            ConnectionError::ZeroWindowUpdateValue => GoAway::new(Reason::PROTOCOL_ERROR)
                .set_data("Zero value for window update frame is not allowed"),
            ConnectionError::WindowValueOverflow => {
                GoAway::new(Reason::FLOW_CONTROL_ERROR).set_data("Updated value for window is overflowed")
            }
            ConnectionError::RecvWindowExceeded => {
                GoAway::new(Reason::FLOW_CONTROL_ERROR).set_data("Connection receive window is exceeded")
            }
            ConnectionError::StreamResetsLimit => {
                GoAway::new(Reason::ENHANCE_YOUR_CALM).set_data("Stream rapid reset count achieved")
            }
            ConnectionError::KeepaliveTimeout => {
                GoAway::new(Reason::NO_ERROR).set_data("Keep-alive timeout")
            }
            ConnectionError::SettingsTimeout => {
                GoAway::new(Reason::SETTINGS_TIMEOUT).set_data("Settings acknowledgment timeout")
            }
            ConnectionError::ReadTimeout => GoAway::new(Reason::NO_ERROR).set_data("Frame read timeout"),
            ConnectionError::WriteTimeout => {
                GoAway::new(Reason::NO_ERROR).set_data("Frame write timeout")
            }
        }
    }
}

impl ErrorDiagnostic for ConnectionError {
    fn signature(&self) -> &'static str {
        match self {
            ConnectionError::GoAway(_) => "h2-conn-GoAway",
            ConnectionError::UnknownStream(_) => "h2-conn-UnknownStream",
            ConnectionError::Encoder(_) => "h2-conn-Encoder",
            ConnectionError::Decoder(_) => "h2-conn-Decoder",
            ConnectionError::StreamClosed(..) => "h2-conn-StreamClosed",
            ConnectionError::InvalidStreamId(_) => "h2-conn-InvalidStreamId",
            ConnectionError::UnexpectedSettingsAck => "h2-conn-UnexpectedSettingsAck",
            ConnectionError::MissingSettings => "h2-conn-MissingSettings",
            ConnectionError::UnexpectedEnablePush => "h2-conn-UnexpectedEnablePush",
            ConnectionError::ZeroWindowUpdateValue => "h2-conn-ZeroWindowUpdateValue",
            ConnectionError::WindowValueOverflow => "h2-conn-WindowValueOverflow",
            ConnectionError::RecvWindowExceeded => "h2-conn-RecvWindowExceeded",
            ConnectionError::StreamResetsLimit => "h2-conn-StreamResetsLimit",
            ConnectionError::KeepaliveTimeout => "h2-conn-KeepaliveTimeout",
            ConnectionError::SettingsTimeout => "h2-conn-SettingsTimeout",
            ConnectionError::ReadTimeout => "h2-conn-ReadTimeout",
            ConnectionError::WriteTimeout => "h2-conn-WriteTimeout",
        }
    }
}

#[derive(Debug, Clone, thiserror::Error)]
#[error("Stream error: {kind:?}")]
pub(crate) struct StreamErrorInner {
    kind: Error<StreamError>,
    stream: StreamRef,
}

impl StreamErrorInner {
    pub(crate) fn new(stream: StreamRef, kind: Error<StreamError>) -> Self {
        Self { kind, stream }
    }

    pub(crate) fn into_inner(self) -> (StreamRef, Error<StreamError>) {
        (self.stream, self.kind)
    }
}

/// HTTP/2 stream-level protocol error.
#[derive(Debug, Copy, Clone, PartialEq, Eq, thiserror::Error)]
pub enum StreamError {
    /// A frame was received that is invalid for an idle stream, such as `DATA` before
    /// the headers.
    #[error("Stream in idle state: {0}")]
    Idle(&'static str),
    /// A frame was received after the peer closed its side of the stream.
    #[error("Stream is closed")]
    Closed,
    /// A stream flow-control window overflowed.
    #[error("Window value is overflowed")]
    WindowOverflowed,
    /// The peer sent more data than the stream receive window allows.
    #[error("Stream receive window is exceeded")]
    RecvWindowExceeded,
    /// A stream `WINDOW_UPDATE` increment was zero.
    #[error("Zero value for window")]
    WindowZeroUpdateValue,
    /// Trailers were received without `END_STREAM`.
    #[error("Trailers headers without end of stream flags")]
    TrailersWithoutEos,
    /// The `content-length` header is invalid, or repeated with different values.
    #[error("Invalid content length")]
    InvalidContentLength,
    /// The payload size does not match the `content-length` header.
    #[error("Payload length does not match content-length header")]
    WrongPayloadLength,
    /// A response without content, to `HEAD` or with `204` or `304` status, has payload
    /// bytes.
    #[error("Non-empty payload for HEAD response")]
    NonEmptyPayload,
    /// Waiting for send capacity timed out, see
    /// [`ServiceConfig::set_capacity_timeout`](crate::ServiceConfig::set_capacity_timeout).
    #[error("Capacity availability timeout")]
    CapacityTimeout,
    /// The stream was reset by the peer with the specified reason.
    #[error("Stream has been reset with {0}")]
    Reset(Reason),
    /// The stream was reset by the local side with the specified reason.
    ///
    /// Delivered as the final message of a stream reset with
    /// [`StreamRef::reset`](crate::StreamRef::reset).
    #[error("Stream has been reset from local side with {0}")]
    LocalReset(Reason),
    /// The peer sent an invalid frame for the stream, such as a malformed
    /// or too large header block.
    #[error("Invalid frame: {0}")]
    InvalidFrame(frame::FrameError),
    /// A required pseudo-header is missing from a request or response.
    #[error("Missing pseudo header {0:?}")]
    MissingPseudo(&'static str),
    /// A pseudo-header is not valid in a request, a response or trailers.
    #[error("Unexpected pseudo header {0:?}")]
    UnexpectedPseudo(&'static str),
    /// An informational response ended the stream or used `101` status.
    #[error("Invalid informational response")]
    InvalidInformational,
}

impl StreamError {
    #[inline]
    pub(crate) fn reason(&self) -> Reason {
        match self {
            StreamError::Closed => Reason::STREAM_CLOSED,
            StreamError::WindowOverflowed | StreamError::RecvWindowExceeded => Reason::FLOW_CONTROL_ERROR,
            StreamError::CapacityTimeout => Reason::CANCEL,
            StreamError::InvalidFrame(err) => err.reason(),
            StreamError::Idle(_)
            | StreamError::MissingPseudo(_)
            | StreamError::UnexpectedPseudo(_)
            | StreamError::InvalidInformational
            | StreamError::WindowZeroUpdateValue
            | StreamError::TrailersWithoutEos
            | StreamError::InvalidContentLength
            | StreamError::WrongPayloadLength
            | StreamError::NonEmptyPayload => Reason::PROTOCOL_ERROR,
            StreamError::Reset(r) | StreamError::LocalReset(r) => *r,
        }
    }
}

impl ErrorDiagnostic for StreamError {
    fn signature(&self) -> &'static str {
        match self {
            StreamError::Idle(_) => "h2-stream-Idle",
            StreamError::Closed => "h2-stream-Closed",
            StreamError::WindowOverflowed => "h2-stream-WindowOverflowed",
            StreamError::RecvWindowExceeded => "h2-stream-RecvWindowExceeded",
            StreamError::WindowZeroUpdateValue => "h2-stream-WindowZeroUpdateValue",
            StreamError::TrailersWithoutEos => "h2-stream-TrailersWithoutEos",
            StreamError::InvalidContentLength => "h2-stream-InvalidContentLength",
            StreamError::WrongPayloadLength => "h2-stream-WrongPayloadLength",
            StreamError::NonEmptyPayload => "h2-stream-NonEmptyPayload",
            StreamError::CapacityTimeout => "h2-stream-CapacityTimeout",
            StreamError::Reset(_) => "h2-stream-Reset",
            StreamError::LocalReset(_) => "h2-stream-LocalReset",
            StreamError::InvalidFrame(_) => "h2-stream-InvalidFrame",
            StreamError::MissingPseudo(_) => "h2-stream-MissingPseudo",
            StreamError::UnexpectedPseudo(_) => "h2-stream-UnexpectedPseudo",
            StreamError::InvalidInformational => "h2-stream-InvalidInformational",
        }
    }
}

/// Errors returned by stream and connection operations.
#[derive(Debug, Copy, Clone, PartialEq, Eq, thiserror::Error)]
pub enum OperationError {
    /// Stream-level protocol error.
    #[error("{0:?}")]
    Stream(#[from] StreamError),

    /// Connection-level protocol error.
    #[error("{0}")]
    Connection(#[from] ConnectionError),

    /// The headers are not sent yet; the operation needs the payload state.
    #[error("Cannot process operation for idle stream")]
    Idle,

    /// The headers are already sent; the stream is in the payload state.
    #[error("Cannot process operation for stream in payload state")]
    Payload,

    /// The local send side is closed.
    ///
    /// Contains the reason if the peer closed the stream with `RST_STREAM` or `GOAWAY`.
    #[error("Stream is closed {0:?}")]
    Closed(Option<Reason>),

    /// The peer reset the stream, or its `GOAWAY` frame excluded the stream.
    #[error("Stream has been reset from the peer with {0}")]
    RemoteReset(Reason),

    /// The local side reset the stream.
    ///
    /// Also returned with `REFUSED_STREAM` when a reserved stream cannot be opened because
    /// the peer lowered its concurrent stream limit.
    #[error("Stream has been reset from local side with {0}")]
    LocalReset(Reason),

    /// The stream ID space is exhausted.
    ///
    /// Returned for a reservation opened after the connection used its last stream ID. A new
    /// connection is needed.
    #[error("The stream ID space is overflowed")]
    OverflowedStreamId,

    /// The header list exceeds the peer's `SETTINGS_MAX_HEADER_LIST_SIZE`.
    #[error("Header list size {size} exceeds the peer's limit {max}")]
    HeaderListTooLarge {
        /// Header list size, in octets.
        size: usize,
        /// The peer's limit, in octets.
        max: usize,
    },

    /// The connection is closing gracefully and does not accept new streams.
    #[error("Connection is disconnecting")]
    Disconnecting,

    /// The connection is closed.
    #[error("Connection is closed")]
    Disconnected,
}

impl ErrorDiagnostic for OperationError {
    fn signature(&self) -> &'static str {
        match self {
            OperationError::Stream(err) => err.signature(),
            OperationError::Connection(err) => err.signature(),
            OperationError::Idle => "h2-oper-Idle",
            OperationError::Payload => "h2-oper-Payload",
            OperationError::Closed(_) => "h2-oper-Closed",
            OperationError::RemoteReset(_) => "h2-oper-RemoteReset",
            OperationError::LocalReset(_) => "h2-oper-LocalReset",
            OperationError::OverflowedStreamId => "h2-oper-OverflowedStreamId",
            OperationError::HeaderListTooLarge { .. } => "h2-oper-HeaderListTooLarge",
            OperationError::Disconnecting => "h2-oper-Disconnecting",
            OperationError::Disconnected => "h2-oper-Disconnected",
        }
    }
}
