//! HTTP/2 server services.

use std::{error::Error, io};

mod service;
pub use self::service::{Server, handle_one, handle_one2};

use crate::frame;

/// Errors that can occur while establishing or serving an HTTP/2 connection.
#[derive(thiserror::Error, Debug)]
pub enum ServerError<Err> {
    /// Control service error.
    ///
    /// Publish service errors do not end up here. They are passed to the control service
    /// as [`Control::Disconnect`](crate::Control::Disconnect), and close the connection.
    /// This error is returned only if the control service itself fails.
    #[error("Control service error")]
    Service(Err),
    /// HTTP/2 frame error.
    ///
    /// The server returns it for an invalid connection preface.
    #[error("Http/2 codec error: {0}")]
    Frame(#[from] frame::FrameError),
    /// Publish service initialization error.
    #[error("Publish service init error")]
    PublishService(Box<dyn Error>),
    /// Control service initialization error.
    #[error("Control service init error")]
    ControlService(Box<dyn Error>),
    /// The connection preface was not received, or the services were not created, within
    /// the handshake timeout.
    ///
    /// See [`ServiceConfig::set_handshake_timeout`](crate::ServiceConfig::set_handshake_timeout).
    #[error("Handshake timeout")]
    HandshakeTimeout,
    /// The transport failed or closed while reading the connection preface.
    #[error("Peer is disconnected, error: {0:?}")]
    Disconnected(Option<io::Error>),
}

impl<Err> From<io::Error> for ServerError<Err> {
    fn from(e: io::Error) -> Self {
        ServerError::Disconnected(Some(e))
    }
}
