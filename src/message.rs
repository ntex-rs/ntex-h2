use ntex_bytes::Bytes;
use ntex_error::Error;
use ntex_http::HeaderMap;

use crate::error::{OperationError, StreamError};
use crate::frame::{PseudoHeaders, StreamId};
use crate::stream::{Capacity, StreamRef};

/// Stream event delivered to the publish service.
#[derive(Debug)]
pub struct Message {
    /// Stream associated with this message.
    pub stream: StreamRef,
    /// Message payload or lifecycle event.
    pub kind: MessageKind,
}

/// Kind of a stream event.
#[derive(Debug)]
pub enum MessageKind {
    /// Request or response headers.
    ///
    /// A client stream can receive informational (`1xx`) responses before the final response.
    /// At most 16 unread ones are kept per stream, the oldest are dropped.
    Headers {
        /// HTTP/2 pseudo-headers.
        pseudo: PseudoHeaders,
        /// Regular HTTP headers.
        headers: HeaderMap,
        /// Whether the peer closed its send side with these headers.
        eof: bool,
    },
    /// Payload bytes and their receive-window capacity, never empty.
    Data(Bytes, Capacity),
    /// The stream ended with data, trailers or an error. This is the final event.
    Eof(StreamEof),
    /// The connection closed or failed before the stream ended. This is the final event.
    Disconnect(Error<OperationError>),
}

/// Final event for an HTTP/2 stream.
#[derive(Debug)]
pub enum StreamEof {
    /// Final payload bytes, possibly empty, and their receive-window capacity.
    Data(Bytes, Capacity),
    /// Trailing headers.
    Trailers(HeaderMap),
    /// Stream-level error, including a reset by either side.
    Error(Error<StreamError>),
}

impl Message {
    pub(crate) fn new(pseudo: PseudoHeaders, headers: HeaderMap, eof: bool, stream: &StreamRef) -> Self {
        Message {
            stream: stream.clone(),
            kind: MessageKind::Headers { pseudo, headers, eof },
        }
    }

    pub(crate) fn data(data: Bytes, capacity: Capacity, stream: &StreamRef) -> Self {
        Message {
            stream: stream.clone(),
            kind: MessageKind::Data(data, capacity),
        }
    }

    pub(crate) fn eof_data(data: Bytes, capacity: Capacity, stream: &StreamRef) -> Self {
        Message {
            stream: stream.clone(),
            kind: MessageKind::Eof(StreamEof::Data(data, capacity)),
        }
    }

    pub(crate) fn trailers(hdrs: HeaderMap, stream: &StreamRef) -> Self {
        Message {
            stream: stream.clone(),
            kind: MessageKind::Eof(StreamEof::Trailers(hdrs)),
        }
    }

    pub(crate) fn error(err: Error<StreamError>, stream: &StreamRef) -> Self {
        Message {
            stream: stream.clone(),
            kind: MessageKind::Eof(StreamEof::Error(err)),
        }
    }

    pub(crate) fn disconnect(err: Error<OperationError>, stream: StreamRef) -> Self {
        Message {
            stream,
            kind: MessageKind::Disconnect(err),
        }
    }

    /// Whether this is an interim (`1xx`) response.
    pub(crate) fn is_interim(&self) -> bool {
        matches!(
            &self.kind,
            MessageKind::Headers { pseudo, .. } if pseudo.status.is_some_and(|s| s.is_informational())
        )
    }

    /// Returns the associated stream identifier.
    #[inline]
    pub fn id(&self) -> StreamId {
        self.stream.id()
    }

    /// Returns the message kind.
    #[inline]
    pub fn kind(&self) -> &MessageKind {
        &self.kind
    }

    /// Returns the associated stream.
    #[inline]
    pub fn stream(&self) -> &StreamRef {
        &self.stream
    }
}
