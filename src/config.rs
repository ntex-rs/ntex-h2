#![allow(
    clippy::new_without_default,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss,
    clippy::missing_panics_doc
)]
use std::{cell::Cell, time::Duration};

use ntex_service::cfg::{CfgContext, Configuration};
use ntex_util::time::Seconds;

use crate::{consts, frame, frame::Settings, frame::WindowSize};

#[derive(Debug)]
/// HTTP/2 connection and service configuration.
pub struct ServiceConfig {
    pub(crate) settings: Settings,
    /// Initial receive window of every stream
    pub(crate) window_sz: i32,
    /// Size a stream receive window can grow to
    pub(crate) max_window_sz: i32,
    /// How long a locally reset stream ignores late frames
    pub(crate) reset_duration: Duration,
    /// Maximum number of locally reset streams to remember
    pub(crate) reset_max: usize,
    /// Connection receive window
    pub(crate) connection_window_sz: i32,
    pub(crate) connection_window_sz_threshold: WindowSize,
    /// Maximum number of concurrent peer-initiated streams
    pub(crate) remote_max_concurrent_streams: Option<u32>,
    /// Maximum number of `CONTINUATION` frames per header block
    pub(crate) max_header_continuations: usize,
    /// Maximum number of fields in a received header block
    pub(crate) max_headers: usize,
    /// Send capacity availability timeout
    pub(crate) capacity_timeout: Option<Seconds>,
    // /// If extended connect protocol is enabled.
    // pub extended_connect_protocol_enabled: bool,
    /// Connection timeouts
    pub(crate) handshake_timeout: Seconds,
    pub(crate) ping_timeout: Seconds,
    pub(crate) settings_timeout: Seconds,

    config: CfgContext,
}

impl Default for ServiceConfig {
    fn default() -> Self {
        ServiceConfig::new()
    }
}

impl Configuration for ServiceConfig {
    const NAME: &str = "Http/2 service configuration";

    fn ctx(&self) -> &CfgContext {
        &self.config
    }

    fn set_ctx(&mut self, ctx: CfgContext) {
        self.config = ctx;
    }
}

impl ServiceConfig {
    /// Creates a configuration with HTTP/2 defaults.
    pub fn new() -> Self {
        let window_sz = frame::DEFAULT_INITIAL_WINDOW_SIZE;
        let connection_window_sz = consts::DEFAULT_CONNECTION_WINDOW_SIZE;
        let connection_window_sz_threshold =
            ((consts::DEFAULT_CONNECTION_WINDOW_SIZE as f32) / 4.0) as u32;

        let mut settings = Settings::default();
        settings.set_max_concurrent_streams(Some(256));
        settings.set_enable_push(false);
        settings.set_max_header_list_size(Some(consts::DEFAULT_SETTINGS_MAX_HEADER_LIST_SIZE));

        ServiceConfig {
            window_sz,
            max_window_sz: consts::MAX_GROWN_WINDOW_SIZE,
            connection_window_sz,
            connection_window_sz_threshold,
            settings,
            reset_max: consts::DEFAULT_RESET_STREAM_MAX,
            reset_duration: consts::DEFAULT_RESET_STREAM_SECS.into(),
            remote_max_concurrent_streams: Some(consts::DEFAULT_MAX_CONCURRENT_STREAMS),
            max_headers: consts::DEFAULT_MAX_HEADERS,
            max_header_continuations: consts::DEFAULT_MAX_COUNTINUATIONS,
            capacity_timeout: Some(consts::DEFAULT_CAPACITY_TIMEOUT),
            handshake_timeout: Seconds(5),
            ping_timeout: Seconds(10),
            settings_timeout: Seconds(5),
            config: CfgContext::default(),
        }
    }
}

impl ServiceConfig {
    #[must_use]
    /// Sets the stream receive window, in octets.
    ///
    /// The value is advertised with `SETTINGS_INITIAL_WINDOW_SIZE`, see
    /// [flow control](https://www.rfc-editor.org/rfc/rfc9113#section-5.2). A stream window is
    /// replenished only as received data is consumed, so it bounds the unconsumed data buffered
    /// for each stream. With 0, the peer cannot send body data once it acknowledges the
    /// settings, and streams with a body stall.
    ///
    /// By default a window starts at 65,535 and doubles, up to 1,048,560, while the application
    /// consumes data as fast as it arrives. The windows of all streams together grow by at most
    /// half of the connection window, see
    /// [`set_initial_connection_window_size`](Self::set_initial_connection_window_size). A size
    /// set with this method, including 65,535, does not grow.
    ///
    /// # Panics
    ///
    /// Panics if `size` is negative.
    pub fn set_initial_window_size(mut self, size: i32) -> Self {
        assert!((0..=consts::MAX_WINDOW_SIZE).contains(&size));

        self.window_sz = size;
        self.max_window_sz = size;
        self.settings.set_initial_window_size(Some(size as u32));
        self
    }

    #[must_use]
    #[allow(clippy::missing_panics_doc)]
    /// Sets the connection receive window, in octets.
    ///
    /// See [flow control](https://www.rfc-editor.org/rfc/rfc9113#section-5.2). The window is
    /// replenished as received data is consumed, so it bounds the unconsumed data buffered for
    /// all streams of the connection.
    ///
    /// The connection window starts at 65,535 and can only grow with `WINDOW_UPDATE` frames,
    /// so smaller values are raised to 65,535. A larger value is announced with a
    /// `WINDOW_UPDATE` frame when the connection starts.
    ///
    /// The default is 4 MiB.
    ///
    /// # Panics
    ///
    /// Panics if `size` is negative.
    pub fn set_initial_connection_window_size(mut self, size: i32) -> Self {
        assert!((0..=consts::MAX_WINDOW_SIZE).contains(&size));
        // a smaller limit cannot shrink the initial window; it would only stop
        // replenishing it, and 0 would stop it for good
        let size = size.max(frame::DEFAULT_INITIAL_WINDOW_SIZE);
        self.connection_window_sz = size;
        self.connection_window_sz_threshold = ((size as f32) / 4.0) as u32;
        self
    }

    #[must_use]
    /// Sets the largest frame payload the local endpoint accepts, in octets.
    ///
    /// The value is advertised with `SETTINGS_MAX_FRAME_SIZE`, and frames up to this size are
    /// accepted from the start of the connection. The peer must split larger payloads into
    /// multiple frames. Frames sent to the peer are limited by the peer's own setting.
    ///
    /// The value must be between 16,384 and 16,777,215. The default is 16,384.
    ///
    /// # Panics
    ///
    /// Panics if `max` is outside that range.
    pub fn set_max_frame_size(mut self, max: u32) -> Self {
        self.settings.set_max_frame_size(max);
        self
    }

    #[must_use]
    /// Sets the maximum number of regular header fields in a received header block.
    ///
    /// Pseudo-headers are not counted. A block with more fields resets its stream with
    /// `REFUSED_STREAM`.
    ///
    /// The default is 96.
    pub fn set_max_headers(mut self, val: usize) -> Self {
        self.max_headers = val;
        self
    }

    /// Returns the maximum number of regular header fields in a received header block.
    ///
    /// See [`ServiceConfig::set_max_headers`].
    pub fn max_headers(&self) -> usize {
        self.max_headers
    }

    #[must_use]
    /// Sets the maximum header list size accepted from the peer, in octets.
    ///
    /// The value is advertised with `SETTINGS_MAX_HEADER_LIST_SIZE`. The size is that of the
    /// decoded fields: name and value lengths plus 32 octets per field (RFC 9113 §6.5.2). A
    /// received header block that exceeds it resets its stream with `REFUSED_STREAM`.
    ///
    /// It also limits the encoded header block buffered across `CONTINUATION` frames;
    /// exceeding that is a connection error.
    ///
    /// The default is 48 KiB.
    pub fn set_max_header_list_size(mut self, max: u32) -> Self {
        self.settings.set_max_header_list_size(Some(max));
        self
    }

    #[must_use]
    /// Sets the maximum number of `CONTINUATION` frames for one header block.
    ///
    /// Exceeding it is a connection error. Zero rejects any `CONTINUATION` frame, and
    /// `usize::MAX` removes the count limit. The block size is still limited by the
    /// maximum header list size.
    ///
    /// The default is 5.
    pub fn set_max_header_continuation_frames(mut self, max: usize) -> Self {
        self.max_header_continuations = max;
        self
    }

    #[must_use]
    /// Sets the maximum number of concurrent peer-initiated streams.
    ///
    /// The value is advertised with `SETTINGS_MAX_CONCURRENT_STREAMS`. It does not limit the
    /// streams opened by the local endpoint.
    ///
    /// Values below 100 can needlessly limit parallelism (RFC 9113 §6.5.2), but any value is
    /// legal. With 0, the peer cannot open streams.
    ///
    /// A stream above the limit is reset with `REFUSED_STREAM`. Refused streams count toward
    /// the rapid-reset limit after the peer acknowledged the local `SETTINGS`: once at least 10
    /// streams were opened and about half of the recent ones were reset, the connection is
    /// closed with `GOAWAY(ENHANCE_YOUR_CALM)`
    /// ([`ConnectionError::StreamResetsLimit`](crate::ConnectionError::StreamResetsLimit)).
    ///
    /// The default is 256.
    ///
    /// See [Section 5.1.2] in the HTTP/2 spec for more details.
    ///
    /// [Section 5.1.2]: https://www.rfc-editor.org/rfc/rfc9113#section-5.1.2
    pub fn set_max_concurrent_streams(mut self, max: u32) -> Self {
        self.remote_max_concurrent_streams = Some(max);
        self.settings.set_max_concurrent_streams(Some(max));
        self
    }

    #[must_use]
    /// Sets the maximum number of locally reset streams to remember.
    ///
    /// When a stream is reset locally, or an unfinished stream handle is dropped, frames the
    /// peer sent before it saw the reset must be ignored for a while (RFC 9113 §5.1). The
    /// connection keeps a history of reset streams for that. When the history is full, the
    /// oldest entry is purged.
    ///
    /// Zero disables the history. Frames for reset streams are then handled like those for
    /// purged streams: late `DATA` is answered with `RST_STREAM(STREAM_CLOSED)` instead of
    /// being ignored. Late `WINDOW_UPDATE`, `RST_STREAM` and `PRIORITY` frames are not
    /// answered either way. Other frames are subject to the usual closed-stream and stream ID
    /// checks.
    ///
    /// The default is 32.
    pub fn set_max_concurrent_reset_streams(mut self, val: usize) -> Self {
        self.reset_max = val;
        self
    }

    #[must_use]
    /// Sets how long a locally reset stream is remembered.
    ///
    /// Late frames for a remembered stream are ignored. Once the duration elapses, the entry
    /// is purged and late frames are handled as described by
    /// [`Self::set_max_concurrent_reset_streams`]. The duration has no effect when that limit
    /// is zero.
    ///
    /// The default is 30 seconds.
    pub fn set_reset_stream_duration(mut self, dur: Seconds) -> Self {
        self.reset_duration = dur.into();
        self
    }

    // /// Enables the [extended CONNECT protocol].
    // ///
    // /// [extended CONNECT protocol]: https://datatracker.ietf.org/doc/html/rfc8441#section-4
    // pub fn enable_connect_protocol(&self) -> &Self {
    //     let mut s = self.0.settings.get();
    //     s.set_enable_connect_protocol(Some(1));
    //     self.0.settings.set(s);
    //     self
    // }

    #[must_use]
    /// Sets the connection handshake timeout.
    ///
    /// For servers, the handshake includes receiving the client preface and creating the
    /// publish and control services. For clients created by
    /// [`client::Connector`](crate::client::Connector), it includes establishing the
    /// transport and creating the connection. The connection pool uses
    /// [`ClientBuilder::connect_timeout`](crate::client::ClientBuilder::connect_timeout)
    /// instead.
    ///
    /// A zero duration disables the timeout. The default is 5 seconds.
    pub fn set_handshake_timeout(mut self, timeout: Seconds) -> Self {
        self.handshake_timeout = timeout;
        self
    }

    #[must_use]
    /// Sets the keep-alive ping timeout.
    ///
    /// A `PING` frame is sent to the peer every `timeout` interval. If the previous `PING` is
    /// not acknowledged by the next interval, the connection is closed with `GOAWAY(NO_ERROR)`
    /// and the open streams fail with
    /// [`ConnectionError::KeepaliveTimeout`](crate::ConnectionError::KeepaliveTimeout).
    ///
    /// A `PING` waits behind queued output, so a slow peer can take longer to answer it. The
    /// connection stays open if during the interval the peer sent any frame or read a part of
    /// the queued output, or if frames were not read because a service is not ready or too many
    /// service calls are in flight.
    ///
    /// While frames are not read, a closed connection is noticed only by a failed write. The
    /// `PING` is therefore repeated every interval. With keep-alive disabled such a connection
    /// can stay open until reading resumes.
    ///
    /// A zero duration disables keep-alive pings. The default is 10 seconds.
    pub fn set_ping_timeout(mut self, timeout: Seconds) -> Self {
        self.ping_timeout = timeout;
        self
    }

    #[must_use]
    /// Sets the local settings acknowledgment timeout.
    ///
    /// If the peer does not acknowledge the local `SETTINGS` frame in time, the
    /// connection is closed with `SETTINGS_TIMEOUT` (RFC 9113 §6.5.3) and the
    /// open streams fail with
    /// [`ConnectionError::SettingsTimeout`](crate::ConnectionError::SettingsTimeout).
    /// The timeout is extended while frames are not read because a service is not ready.
    ///
    /// A zero duration disables the timeout. The default is 5 seconds.
    pub fn set_settings_timeout(mut self, timeout: Seconds) -> Self {
        self.settings_timeout = timeout;
        self
    }

    #[must_use]
    /// Sets the send-capacity availability timeout.
    ///
    /// A stream that waits for send capacity longer than the timeout is reset with `CANCEL`,
    /// and the waiter fails with
    /// [`StreamError::CapacityTimeout`](crate::StreamError::CapacityTimeout). The timeout
    /// restarts while the stream waits behind other streams for connection capacity and the
    /// peer keeps sending connection `WINDOW_UPDATE` frames. The final message of a remote
    /// stream is published only if the stream has a publish call in flight, see
    /// [`StreamRef::reset`](crate::StreamRef::reset).
    ///
    /// A zero duration disables the timeout. The default is 5 seconds.
    pub fn set_capacity_timeout(mut self, timeout: Seconds) -> Self {
        if timeout.is_zero() {
            self.capacity_timeout = None;
        } else {
            self.capacity_timeout = Some(timeout);
        }
        self
    }

    #[must_use]
    #[deprecated(
        since = "4.10.0",
        note = "has no effect, the connection derives the limit from the stream limit"
    )]
    /// Has no effect.
    ///
    /// The connection keeps reading frames while service calls are in flight, so a call that
    /// waits for send capacity receives the peer's `WINDOW_UPDATE`. Reading pauses only while
    /// the number of calls is at twice the
    /// [stream limit](Self::set_max_concurrent_streams), at least 8,192 and at most 32,768.
    /// A publish service that is not ready delays its calls. It pauses reading only when the
    /// connection starts.
    pub fn set_max_inflight_messages(self, _: u16) -> Self {
        self
    }

    /// Number of in-flight service calls at which the connection stops reading frames.
    ///
    /// The receive windows limit bytes, not calls, so a peer can start a call with every byte.
    /// Two calls per stream are always allowed, so open streams alone do not stop reading.
    pub(crate) fn max_inflight_calls(&self) -> u32 {
        self.remote_max_concurrent_streams
            .unwrap_or(0)
            .saturating_mul(2)
            .clamp(consts::MIN_INFLIGHT_CALLS, consts::MAX_INFLIGHT_CALLS)
    }
}

thread_local! {
    static SHUTDOWN: Cell<bool> = const { Cell::new(false) };
}

// Current limitation: shutdown is global for the thread
impl ServiceConfig {
    /// Returns whether shutdown has been requested on the current thread.
    ///
    /// See [`ServiceConfig::shutdown`].
    pub fn is_shutdown(&self) -> bool {
        SHUTDOWN.with(Cell::get)
    }

    /// Requests shutdown for services running on the current thread.
    ///
    /// The flag is global for the thread and cannot be reset. Server connections check it the
    /// next time their dispatcher is polled and then disconnect gracefully (RFC 9113 §6.8):
    ///
    /// - They send `GOAWAY(NO_ERROR)` with the largest stream ID and a `PING`, so the client
    ///   stops opening streams. Requests that are already on their way are still served.
    /// - Once the client acknowledges the `PING`, or after two seconds, they send `GOAWAY` with
    ///   the last accepted stream ID, refuse new streams with `REFUSED_STREAM` and close after
    ///   the open streams complete.
    ///
    /// Client connections do not check the flag.
    pub fn shutdown() {
        SHUTDOWN.with(|v| v.set(true));
    }
}
