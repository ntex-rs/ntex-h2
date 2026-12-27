//! An asynchronous HTTP/2 server and client.
//!
//! This library implements the [HTTP/2] specification on top of [ntex] services and I/O.
//! It is decoupled from TCP and TLS details; the user handles ALPN and HTTP/1.1 upgrades.
//!
//! # Getting started
//!
//! Add the following to your `Cargo.toml` file:
//!
//! ```toml
//! [dependencies]
//! ntex-h2 = "4"
//! ```
//!
//! # Layout
//!
//! The crate is split into [`client`] and [`server`] modules. Types common to clients and
//! servers are at the crate root.
//!
//! Use [`server::Server`] to accept HTTP/2 connections, [`client::Client`] for
//! pooled client connections, or [`client::SimpleClient`] for one established
//! transport.
//!
//! Connections read their [`ServiceConfig`] from the shared configuration
//! (`SharedCfg`) of the transport or of the service.
//!
//! # Server
//!
//! The server calls the publish service with a [`Message`] for every event of
//! a peer-initiated stream:
//!
//! * [`MessageKind::Headers`] opens the stream with the request headers.
//! * [`MessageKind::Data`] delivers payload bytes with their receive-window
//!   [`Capacity`].
//! * [`MessageKind::Eof`] is the final event, with the final payload and its
//!   [`Capacity`], trailers, or a stream error.
//! * [`MessageKind::Disconnect`] is the final event if the connection fails.
//!
//! The response is sent through [`Message::stream`], with
//! [`StreamRef::send_response`] followed by [`StreamRef::send_payload`] or
//! [`StreamRef::send_trailers`] unless the headers end the stream. An error
//! returned by the publish service is passed to the control service as
//! [`Control::Disconnect`] and closes the connection. For stream-level failures,
//! reset the stream with [`StreamRef::reset`] instead. The control service is
//! optional; without it, every control event gets the default acknowledgment,
//! [`Control::ack`]. See the `examples` directory for complete servers and
//! clients.
//!
//! The connection keeps reading frames while publish calls run or wait, so a
//! handler that waits for send capacity receives the peer's `WINDOW_UPDATE`
//! (RFC 9113 §5.2.2). A publish service that is not ready delays its calls. It
//! pauses reading only when the connection starts. Reading also pauses while too
//! many calls are in flight: twice the stream limit, at least 8,192 and at most
//! 32,768.
//!
//! Limit concurrent requests with [`ServiceConfig::set_max_concurrent_streams`].
//! An in-flight limit on the publish service also counts the calls that deliver
//! payload. If request handlers hold all slots while they wait for payload, they
//! never receive it.
//!
//! # Handshake
//!
//! Clients and servers require a transport that is ready for the HTTP/2 connection
//! preface. The caller negotiates HTTP/2 before passing the transport to this crate.
//!
//! There are three ways to reach that state:
//!
//! * Open an HTTP/1.1 connection and perform an [upgrade].
//! * Open a TLS connection and use ALPN to negotiate HTTP/2.
//! * Open a connection with prior knowledge: both endpoints assume the connection
//!   speaks HTTP/2 as soon as it is open.
//!
//! Once the transport is ready, pass it to [`server::Server`] or construct a
//! [`client::SimpleClient`]. The connection setup consists of:
//!
//! * The client sends the connection preface (a predefined sequence of 24 octets).
//! * Both endpoints send a `SETTINGS` frame.
//!
//! See [Starting HTTP/2] in the specification for details.
//!
//! # Flow control
//!
//! [Flow control] is a fundamental feature of HTTP/2, and this crate exposes it to the user.
//!
//! Each stream starts with an initial window size: the number of bytes the endpoint may
//! send to the peer on that stream. The peer increases the window with `WINDOW_UPDATE`
//! frames. Once the window is full, no more data may be sent on the stream until the peer
//! increases it.
//!
//! A **connection-level** window also limits the data sent across all streams.
//!
//! Inbound flow-control capacity is represented by [`Capacity`]. Consuming or
//! dropping a capacity value releases receive-window capacity to the peer.
//! Outbound flow control is handled by [`StreamRef::send_capacity`] and
//! [`client::SendStream::send_capacity`].
//!
//! # Features
//!
//! * `trace` - logs received frames, stream state changes and client pool activity at
//!   debug and trace levels.
//!
//! [HTTP/2]: https://www.rfc-editor.org/rfc/rfc9113
//! [ntex]: https://docs.rs/ntex/
//! [Starting HTTP/2]: https://www.rfc-editor.org/rfc/rfc9113#section-3
//! [Flow control]: https://www.rfc-editor.org/rfc/rfc9113#section-5.2
//! [upgrade]: https://developer.mozilla.org/en-US/docs/Web/HTTP/Guides/Protocol_upgrade_mechanism
#![deny(clippy::pedantic)]
#![warn(missing_docs)]
#![allow(
    clippy::cast_sign_loss,
    clippy::cast_possible_truncation,
    clippy::missing_fields_in_debug,
    clippy::missing_errors_doc,
    clippy::must_use_candidate,
    clippy::too_many_lines,
    clippy::unused_async_trait_impl
)]

macro_rules! proto_err {
    (conn: $($msg:tt)+) => {
        log::debug!("connection error PROTOCOL_ERROR -- {};", format_args!($($msg)+))
    };
    (stream: $($msg:tt)+) => {
        log::debug!("stream error PROTOCOL_ERROR -- {};", format_args!($($msg)+))
    };
}

mod codec;
mod config;
mod connection;
mod consts;
pub mod control;
mod dispatcher;
mod error;
mod message;
mod stream;
mod timer;
mod window;

pub mod client;
pub mod frame;
pub mod hpack;
pub mod server;

pub use self::codec::Codec;
pub use self::config::ServiceConfig;
pub use self::control::{Control, ControlAck};
pub use self::frame::{get_header_map, release_header_map};
pub use self::message::{Message, MessageKind, StreamEof};
pub use self::stream::{Capacity, StreamData, StreamRef};
pub use crate::error::{ConnectionError, EncoderError, OperationError, StreamError};

#[doc(hidden)]
#[allow(deprecated)]
pub use self::frame::recycle_header_map;
