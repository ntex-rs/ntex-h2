use std::task::{Context, Poll};
use std::{
    borrow::Borrow, cell::Cell, cmp, fmt, future::Future, future::poll_fn, hash, mem, ops, pin, rc::Rc,
};

use ntex_bytes::{BytePages, Bytes};
use ntex_error::{Error, ErrorMapping};
use ntex_http::{HeaderMap, Method, StatusCode, header::CONTENT_LENGTH};
use ntex_io::Waiter;
use ntex_util::{future::Either, task::LocalWaker};

use crate::error::{OperationError, StreamError};
use crate::frame::{
    Data, Fields, Head, Headers, Kind, PseudoHeaders, Reason, Reset, StreamId, WindowSize, WindowUpdate,
};
use crate::{connection::Connection, frame, message::Message, timer, window::Window};

/// Owned HTTP/2 stream handle.
///
/// Dropping this handle resets an unfinished stream with [`Reason::CANCEL`].
pub(crate) struct Stream(StreamRef);

/// Receive-window capacity associated with one HTTP/2 stream.
///
/// Consuming or dropping this value releases capacity and may cause a
/// `WINDOW_UPDATE` frame to be sent.
#[derive(Debug)]
pub struct Capacity {
    size: Cell<u32>,
    stream: Rc<StreamState>,
}

impl Capacity {
    fn new(size: u32, stream: &Rc<StreamState>) -> Self {
        if size != 0 {
            stream.received_data_added(size);
        }

        Self {
            size: Cell::new(size),
            stream: stream.clone(),
        }
    }

    #[inline]
    /// Returns the unconsumed capacity in bytes.
    pub fn size(&self) -> usize {
        self.size.get() as usize
    }

    /// Releases `sz` bytes of receive-window capacity.
    ///
    /// # Panics
    ///
    /// Panics if `sz` exceeds the remaining capacity.
    pub fn consume(&self, sz: u32) {
        let size = self.size.get();
        if let Some(sz) = size.checked_sub(sz) {
            #[cfg(feature = "trace")]
            log::trace!(
                "{}: {:?} capacity consumed from {size} to {sz}",
                self.stream.tag(),
                self.stream.id,
            );
            self.size.set(sz);
            self.stream.received_data_consumed(size - sz);
        } else {
            panic!("Capacity overflow");
        }
    }
}

/// Combines capacity values belonging to the same stream.
///
/// # Panics
///
/// Panics if the values belong to different streams.
impl ops::Add for Capacity {
    type Output = Self;

    fn add(self, other: Self) -> Self {
        if Rc::ptr_eq(&self.stream, &other.stream) {
            let size = Cell::new(self.size.get() + other.size.get());
            self.size.set(0);
            other.size.set(0);
            Self {
                size,
                stream: self.stream.clone(),
            }
        } else {
            panic!("Cannot add capacity from different streams");
        }
    }
}

/// Adds capacity belonging to the same stream.
///
/// # Panics
///
/// Panics if the values belong to different streams.
impl ops::AddAssign for Capacity {
    fn add_assign(&mut self, other: Self) {
        if Rc::ptr_eq(&self.stream, &other.stream) {
            let size = self.size.get() + other.size.get();
            self.size.set(size);
            other.size.set(0);
        } else {
            panic!("Cannot add capacity from different streams");
        }
    }
}

impl Drop for Capacity {
    fn drop(&mut self) {
        let size = self.size.get();
        if size > 0 {
            self.stream.received_data_consumed(size);
        }
    }
}

/// Content-length validation state of the receive side.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub(super) enum ContentLength {
    Omitted,
    /// The message has no content: a response to `HEAD`, a `204` or a `304`
    Head,
    Remaining(u64),
}

/// Cloneable reference to an HTTP/2 stream.
///
/// Only one task at a time may send payload or wait for send capacity on a
/// stream, see [`send_pages`](Self::send_pages) and
/// [`send_capacity`](Self::send_capacity). The stream keeps a single send
/// waker: a second concurrent sender or capacity waiter replaces the waker of
/// the first one, and completing or dropping either wait ends the other. A
/// send or capacity future may move to another task between polls; the stream
/// wakes the task that polled it last.
#[derive(Clone, Debug)]
pub struct StreamRef(pub(crate) Rc<StreamState>);

bitflags::bitflags! {
    #[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
    struct StreamFlags: u8 {
        const REMOTE = 0b0000_0001;
        const FAILED = 0b0000_0010;
        const DISCONNECT_ON_DROP = 0b0000_0100;
        const WAIT_FOR_CAPACITY  = 0b0000_1000;
        const NO_RESET_ON_DROP   = 0b0001_0000;
        const CAPACITY_TIMER     = 0b0010_0000;
        const QUEUED             = 0b0100_0000;
    }
}

pub(crate) struct StreamState {
    /// HTTP/2 stream identifier
    id: StreamId,
    flags: Cell<StreamFlags>,
    content_length: Cell<ContentLength>,
    /// Receive part
    recv: Cell<HalfState>,
    recv_window: Cell<Window>,
    /// size the receive window is replenished to, see `grow_recv_window()`
    max_recv_window: Cell<i32>,
    recv_size: Cell<u32>,
    /// Send part
    send: Cell<HalfState>,
    send_window: Cell<Window>,
    send_cap: LocalWaker,
    /// connection send capacity promised by the connection's blocked queue
    claim: Cell<WindowSize>,
    /// connection window updates count when the capacity timer was armed
    capacity_epoch: Cell<u32>,
    /// Owning connection
    pub(crate) con: Connection,
    /// Error returned by later stream operations
    error: Cell<Option<Error<OperationError>>>,
    /// final message for a stream reset by the local side
    local_close: Cell<Option<StreamError>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HalfState {
    Idle,
    Payload,
    Closed(Option<Reason>),
}

impl HalfState {
    pub(crate) fn is_closed(self) -> bool {
        matches!(self, HalfState::Closed(_))
    }
}

impl StreamState {
    #[allow(dead_code)]
    fn tag(&self) -> &'static str {
        self.con.tag()
    }

    fn state_send_payload(&self) {
        self.send.set(HalfState::Payload);
    }

    fn state_send_close(&self, reason: Option<Reason>) {
        #[cfg(feature = "trace")]
        log::trace!(
            "{}: {:?} send side is closed with reason {reason:?}",
            self.tag(),
            self.id
        );
        self.send.set(HalfState::Closed(reason));
        self.send_cap.wake();
        self.review_state();
    }

    fn state_recv_payload(&self) {
        self.recv.set(HalfState::Payload);
    }

    fn state_recv_close(&self, reason: Option<Reason>) {
        #[cfg(feature = "trace")]
        log::trace!("{}: {:?} receive side is closed", self.tag(), self.id);
        self.recv.set(HalfState::Closed(reason));
        self.review_state();
    }

    fn reset_stream(&self, reason: Option<Reason>) {
        self.recv.set(HalfState::Closed(reason));
        self.send.set(HalfState::Closed(None));
        if let Some(reason) = reason {
            self.error.set(Some(Error::new(
                OperationError::LocalReset(reason),
                self.con.service(),
            )));
        }
        self.review_state();
    }

    fn remote_reset_stream(&self, reason: Reason) {
        self.recv.set(HalfState::Closed(None));
        self.send.set(HalfState::Closed(Some(reason)));
        self.error.set(Some(Error::new(
            OperationError::RemoteReset(reason),
            self.con.service(),
        )));
        self.review_state();
    }

    fn failed(&self, err: Error<OperationError>) {
        if !self.recv.get().is_closed() {
            self.recv.set(HalfState::Closed(None));
        }
        if !self.send.get().is_closed() {
            self.send.set(HalfState::Closed(None));
        }
        self.error.set(Some(err));
        self.insert_flag(StreamFlags::FAILED);
        self.review_state();
    }

    fn insert_flag(&self, f: StreamFlags) {
        let mut flags = self.flags.get();
        flags.insert(f);
        self.flags.set(flags);
    }

    fn remove_flag(&self, f: StreamFlags) {
        let mut flags = self.flags.get();
        flags.remove(f);
        self.flags.set(flags);
    }

    fn check_error(&self) -> Result<(), Error<OperationError>> {
        if let Some(err) = self.error.take() {
            self.error.set(Some(err.clone()));
            Err(err)
        } else {
            Ok(())
        }
    }

    #[allow(clippy::used_underscore_binding)]
    fn review_state(&self) {
        if self.recv.get().is_closed() {
            self.release_recv_growth();
            // wakes the publish calls and reset waiters of the stream
            self.con.io().wake(waiter_tag(self.id));

            if let HalfState::Closed(_reason) = self.send.get() {
                // stream is closed
                #[cfg(feature = "trace")]
                if let Some(reason) = _reason {
                    log::trace!(
                        "{}: {:?} is closed with remote reset {reason:?}, dropping stream",
                        self.tag(),
                        self.id
                    );
                } else {
                    log::trace!(
                        "{}: {:?} both sides are closed, dropping stream",
                        self.tag(),
                        self.id
                    );
                }
                self.send_cap.wake();
                self.con.drop_stream(self.id);
            }
        }
    }

    /// Records received data and shrinks the stream and connection receive windows.
    fn received_data_added(&self, size: u32) {
        let cap = self.recv_size.get();
        self.recv_size.set(cap + size);
        self.recv_window.set(self.recv_window.get().dec(size));

        #[cfg(feature = "trace")]
        log::trace!(
            "{}: {:?} received size increased from {cap} to {} ({size})",
            self.tag(),
            self.id,
            cap + size
        );

        // connection level recv window
        self.con.data_received(size);
    }

    /// Releases consumed data and sends `WINDOW_UPDATE` frames when a window reaches its
    /// update threshold.
    fn received_data_consumed(&self, consumed: u32) {
        let cap = self.recv_size.get();
        let size = cap - consumed;

        #[cfg(feature = "trace")]
        log::trace!(
            "{}: {:?} capacity decresed from {cap} to {size}",
            self.tag(),
            self.id,
        );

        self.recv_size.set(size);

        // the peer does not send data to a closed stream
        if self.recv.get().is_closed() {
            self.release_recv_growth();
        } else {
            if size == 0 {
                self.grow_recv_window();
            }
            let mut window = self.recv_window.get();
            let (max, threshold) = self.recv_window_limits();
            if let Some(val) = window.update(size, max, threshold) {
                #[cfg(feature = "trace")]
                log::trace!(
                    "{}: {:?} capacity decresed below threshold {threshold} increase by {val} ({max})",
                    self.tag(),
                    self.id,
                );
                self.recv_window.set(window);
                self.con.encode(WindowUpdate::new(self.id, val));
            }
        }

        // connection level recv window
        self.con.data_consumed(consumed);
    }

    /// Doubles the size of the receive window if a `WINDOW_UPDATE` is due.
    ///
    /// Called when no received data is left unread. The application keeps up with the
    /// peer then, and the window limits the throughput to its size per round trip.
    fn grow_recv_window(&self) {
        let max = self.max_recv_window.get();
        let new_max = max.saturating_mul(2).min(self.con.config().max_window_sz);
        if new_max > max
            && max - self.recv_window.get().window_size >= max / 3
            && self.con.reserve_recv_growth(new_max - max)
        {
            self.max_recv_window.set(new_max);
        }
    }

    /// Returns the growth of the receive window to the connection, once the stream is closed
    /// and has no unread data.
    fn release_recv_growth(&self) {
        if self.recv_size.get() == 0 {
            let window_sz = self.con.config().window_sz;
            let growth = self.max_recv_window.replace(window_sz) - window_sz;
            self.con.release_recv_growth(growth);
        }
    }

    /// Returns the size the receive window is replenished to and its update threshold.
    ///
    /// Until the peer acknowledges local settings, stream windows start from the
    /// default initial window, and the acknowledgment grants the configured
    /// increase to every open stream. A larger limit before it would grant the
    /// increase twice.
    fn recv_window_limits(&self) -> (i32, WindowSize) {
        let max = if self.con.settings_processed()
            || self.con.config().window_sz <= frame::DEFAULT_INITIAL_WINDOW_SIZE
        {
            self.max_recv_window.get()
        } else {
            frame::DEFAULT_INITIAL_WINDOW_SIZE
        };
        (max, max.cast_unsigned() / 3)
    }
}

impl StreamRef {
    pub(crate) fn new(id: StreamId, remote: bool, con: Connection) -> Self {
        let window_sz = con.config().window_sz;
        // the configured window applies once the peer acknowledges local settings
        let recv_window = if con.settings_processed() {
            Window::new(window_sz)
        } else {
            Window::new(frame::DEFAULT_INITIAL_WINDOW_SIZE)
        };
        let send_window = Window::new(con.remote_window_size());

        StreamRef(Rc::new(StreamState {
            id,
            con,
            recv: Cell::new(HalfState::Idle),
            recv_window: Cell::new(recv_window),
            max_recv_window: Cell::new(window_sz),
            recv_size: Cell::new(0),
            send: Cell::new(HalfState::Idle),
            send_window: Cell::new(send_window),
            send_cap: LocalWaker::new(),
            claim: Cell::new(0),
            capacity_epoch: Cell::new(0),
            error: Cell::new(None),
            local_close: Cell::new(None),
            content_length: Cell::new(ContentLength::Omitted),
            flags: Cell::new(if remote {
                StreamFlags::REMOTE
            } else {
                StreamFlags::empty()
            }),
        }))
    }

    /// Returns the HTTP/2 stream identifier.
    #[inline]
    pub fn id(&self) -> StreamId {
        self.0.id
    }

    /// Returns the shared configuration tag for this connection.
    #[inline]
    pub fn tag(&self) -> &'static str {
        self.0.con.tag()
    }

    /// Returns `true` if the peer initiated this stream.
    #[inline]
    pub fn is_remote(&self) -> bool {
        self.0.flags.get().contains(StreamFlags::REMOTE)
    }

    /// Returns `true` if the stream failed.
    ///
    /// A stream fails when its connection fails or is closed, on a received
    /// `RST_STREAM`, on a receive window overflow when local settings take
    /// effect, or on a send capacity timeout.
    #[inline]
    pub fn is_failed(&self) -> bool {
        self.0.flags.get().contains(StreamFlags::FAILED)
    }

    pub(crate) fn service(&self) -> &'static str {
        self.0.con.service()
    }

    pub(crate) fn send_state(&self) -> HalfState {
        self.0.send.get()
    }

    pub(crate) fn recv_state(&self) -> HalfState {
        self.0.recv.get()
    }

    /// Returns `true` if the local side reset the stream or the stream failed.
    /// Only a local reset closes the receive side with a reason.
    pub(crate) fn is_reset_locally(&self) -> bool {
        matches!(self.0.recv.get(), HalfState::Closed(Some(_))) || self.is_failed()
    }

    pub(crate) fn disconnect_on_drop(&self) {
        self.0.insert_flag(StreamFlags::DISCONNECT_ON_DROP);
    }

    pub(crate) fn is_disconnect_on_drop(&self) -> bool {
        self.0.flags.get().contains(StreamFlags::DISCONNECT_ON_DROP)
    }

    /// Controls whether dropping the owning [`Stream`] resets the stream.
    pub(crate) fn set_reset_on_drop(&self, reset: bool) {
        if reset {
            self.0.remove_flag(StreamFlags::NO_RESET_ON_DROP);
        } else {
            self.0.insert_flag(StreamFlags::NO_RESET_ON_DROP);
        }
    }

    /// Resets the stream with the specified HTTP/2 reason.
    ///
    /// Returns `true` if a `RST_STREAM` frame is sent, or `false` if both sides
    /// of the stream are already closed. If the receive side of a remote stream
    /// is still open, the in-flight publish calls are cancelled and the final
    /// [`StreamError::LocalReset`] message is published.
    ///
    /// The final message is published only if the stream has a publish call
    /// in flight. A remote stream reset outside of a publish call, for example
    /// from a spawned task, does not get the final message; the caller must
    /// release its state for the stream.
    pub fn reset(&self, reason: Reason) -> bool {
        self.reset_with(reason, StreamError::LocalReset(reason))
    }

    /// Resets the stream; `err` is the final message if the receive side is open.
    fn reset_with(&self, reason: Reason, err: StreamError) -> bool {
        let recv_open = !self.0.recv.get().is_closed();
        if self.reset_silent(reason) {
            if recv_open {
                self.0.local_close.set(Some(err));
            }
            true
        } else {
            false
        }
    }

    /// Takes the final message error of a stream reset by the local side.
    pub(crate) fn take_local_close(&self) -> Option<Error<StreamError>> {
        self.0
            .local_close
            .take()
            .map(|err| Error::new(err, self.service()))
    }

    /// Resets the stream without publishing the final message.
    pub(crate) fn reset_silent(&self, reason: Reason) -> bool {
        if !self.0.recv.get().is_closed() || !self.0.send.get().is_closed() {
            self.0.con.encode(Reset::new(self.0.id, reason));
            self.0.reset_stream(Some(reason));
            true
        } else {
            false
        }
    }

    /// Creates an empty capacity value associated with this stream.
    #[inline]
    pub fn empty_capacity(&self) -> Capacity {
        Capacity {
            size: Cell::new(0),
            stream: self.0.clone(),
        }
    }

    #[inline]
    pub(crate) fn into_stream(self) -> Stream {
        Stream(self)
    }

    pub(crate) fn send_headers(&self, mut hdrs: Headers) {
        hdrs.set_end_headers();
        let eof = hdrs.is_end_stream();
        #[cfg(feature = "trace")]
        log::trace!("{}: send headers {hdrs:#?} eos: {eof:?}", self.tag());

        // a response to a HEAD request has no content (RFC 9110 §9.3.2)
        if hdrs.pseudo().method == Some(Method::HEAD) {
            self.0.content_length.set(ContentLength::Head);
        }

        // encode before closing, closing the last stream of a disconnecting
        // connection closes io and drops later frames
        self.0.con.encode(hdrs);
        if eof {
            self.close_send();
        } else {
            self.0.state_send_payload();
        }
    }

    pub(crate) fn set_go_away(&self, reason: Reason) {
        self.0.remote_reset_stream(reason);
    }

    pub(crate) fn set_failed_stream(&self, err: Error<OperationError>) {
        self.0.failed(err);
        self.stop_capacity_timer();
    }

    pub(crate) fn recv_headers(&self, hdrs: Headers) -> Result<Option<Message>, Error<StreamError>> {
        #[cfg(feature = "trace")]
        log::trace!(
            "{}: processing HEADERS for {:?}:\n{hdrs:#?}\nrecv_state:{:?}, send_state: {:?}",
            self.tag(),
            self.0.id,
            self.0.recv.get(),
            self.0.send.get(),
        );

        match self.0.recv.get() {
            HalfState::Idle => {
                // a response must have only the :status pseudo-header,
                // a malformed response is a stream error (RFC 9113 §8.3.2)
                if !self.is_remote() {
                    let pseudo = hdrs.pseudo();
                    let err = if pseudo.status.is_none() {
                        Some(StreamError::MissingPseudo("status"))
                    } else if pseudo.method.is_some() {
                        Some(StreamError::UnexpectedPseudo("method"))
                    } else if pseudo.scheme.is_some() {
                        Some(StreamError::UnexpectedPseudo("scheme"))
                    } else if pseudo.authority.is_some() {
                        Some(StreamError::UnexpectedPseudo("authority"))
                    } else if pseudo.path.is_some() {
                        Some(StreamError::UnexpectedPseudo("path"))
                    } else if pseudo.protocol.is_some() {
                        Some(StreamError::UnexpectedPseudo("protocol"))
                    } else if pseudo.status.is_some_and(|s| s.is_informational())
                        && (hdrs.is_end_stream()
                            || pseudo.status == Some(StatusCode::SWITCHING_PROTOCOLS))
                    {
                        // an interim response does not end the stream, `101` is not
                        // supported (RFC 9113 §8.1, §8.6)
                        Some(StreamError::InvalidInformational)
                    } else {
                        None
                    };
                    if let Some(err) = err {
                        proto_err!(stream: "malformed response on {:?}: {err}", self.0.id);
                        return Err(Error::new(err, self.service()));
                    }

                    // an interim response is followed by the final response,
                    // the stream stays in idle state (RFC 9113 §8.1)
                    if pseudo.status.is_some_and(|s| s.is_informational()) {
                        let (pseudo, headers) = hdrs.into_parts();
                        return Ok(Some(Message::new(pseudo, headers, false, self)));
                    }

                    // a `204` or `304` response has no content (RFC 9110 §6.4.1), its
                    // `content-length` does not count DATA frames (RFC 9113 §8.1.1)
                    if pseudo
                        .status
                        .is_some_and(|s| s == StatusCode::NO_CONTENT || s == StatusCode::NOT_MODIFIED)
                    {
                        self.0.content_length.set(ContentLength::Head);
                    }
                }

                let eof = hdrs.is_end_stream();
                let (pseudo, headers) = hdrs.into_parts();

                if self.0.content_length.get() != ContentLength::Head
                    && let mut lengths = headers.get_all(CONTENT_LENGTH)
                    && let Some(content_length) = lengths.next()
                {
                    // repeated fields must have the same value (RFC 9110 §8.6)
                    let Some(v) = parse_u64(content_length.as_bytes())
                        .filter(|v| lengths.all(|l| parse_u64(l.as_bytes()) == Some(*v)))
                    else {
                        proto_err!(stream: "invalid content-length; stream={:?}", self.0.id);
                        return Err(Error::new(StreamError::InvalidContentLength, self.service()));
                    };
                    // a message without DATA frames has no content (RFC 9113 §8.1.1)
                    if eof && v != 0 {
                        proto_err!(stream: "content-length with empty body; stream={:?}", self.0.id);
                        return Err(Error::new(StreamError::WrongPayloadLength, self.service()));
                    }
                    self.0.content_length.set(ContentLength::Remaining(v));
                }

                if eof {
                    self.0.state_recv_close(None);
                } else {
                    self.0.state_recv_payload();
                }
                Ok(Some(Message::new(pseudo, headers, eof, self)))
            }
            HalfState::Payload => {
                // trailers
                if let ContentLength::Remaining(rem) = self.0.content_length.get()
                    && rem != 0
                {
                    proto_err!(stream: "trailers before the end of content; stream={:?}", self.0.id);
                    return Err(Error::new(StreamError::WrongPayloadLength, self.service()));
                }
                // trailers must not include pseudo-headers (RFC 9113 §8.1)
                if let Some(name) = pseudo_name(hdrs.pseudo()) {
                    proto_err!(stream: "pseudo-header in trailers; stream={:?}", self.0.id);
                    return Err(Error::new(StreamError::UnexpectedPseudo(name), self.service()));
                }
                if hdrs.is_end_stream() {
                    self.0.state_recv_close(None);
                    Ok(Some(Message::trailers(hdrs.into_fields(), self)))
                } else {
                    Err(Error::new(StreamError::TrailersWithoutEos, self.service()))
                }
            }
            HalfState::Closed(_) => Err(Error::new(StreamError::Closed, self.service())),
        }
    }

    pub(crate) fn recv_data(&self, data: Data) -> Result<Option<Message>, Error<StreamError>> {
        let size = data.flow_controlled_len();

        // the window can be negative after a SETTINGS change, the peer must
        // not send data until it is positive again, but it may end the stream
        // with an empty frame (RFC 9113 §6.9.1)
        if size > self.0.recv_window.get().window_size() {
            return Err(self.reject_data(size, StreamError::RecvWindowExceeded));
        }

        #[cfg(feature = "trace")]
        log::trace!(
            "{}: processing DATA frame for {:?}, len: {:?}",
            self.tag(),
            self.0.id,
            data.payload().len()
        );

        match self.0.recv.get() {
            HalfState::Payload => {
                let eof = data.is_end_stream();

                // more data than `content-length` announced is an error
                match self.0.content_length.get() {
                    ContentLength::Remaining(rem) => match rem.checked_sub(data.payload().len() as u64) {
                        Some(val) => {
                            self.0.content_length.set(ContentLength::Remaining(val));
                            if eof && val != 0 {
                                return Err(self.reject_data(size, StreamError::WrongPayloadLength));
                            }
                        }
                        None => {
                            return Err(self.reject_data(size, StreamError::WrongPayloadLength));
                        }
                    },
                    ContentLength::Head => {
                        if !data.payload().is_empty() {
                            return Err(self.reject_data(size, StreamError::NonEmptyPayload));
                        }
                    }
                    ContentLength::Omitted => (),
                }

                let cap = Capacity::new(size, &self.0);
                if eof {
                    self.0.state_recv_close(None);
                }

                // padding counts toward flow control but is not delivered, so its
                // capacity is released immediately. It is released after the
                // receive side is closed, so a peer that ended the stream gets no
                // stream `WINDOW_UPDATE`
                let len = data.payload().len() as u32;
                if size > len {
                    cap.consume(size - len);
                }

                if eof {
                    Ok(Some(Message::eof_data(data.into_payload(), cap, self)))
                } else if len == 0 {
                    // the frame carries nothing; publishing it would let the peer
                    // create service calls without using receive window
                    Ok(None)
                } else {
                    Ok(Some(Message::data(data.into_payload(), cap, self)))
                }
            }
            HalfState::Idle => Err(self.reject_data(size, StreamError::Idle("DATA framed received"))),
            HalfState::Closed(_) => Err(self.reject_data(size, StreamError::Closed)),
        }
    }

    /// Releases the connection window used by a rejected `DATA` frame.
    ///
    /// The stream is reset, so its window is not updated and the peer gets no
    /// stream `WINDOW_UPDATE` for the frame.
    fn reject_data(&self, size: u32, err: StreamError) -> Error<StreamError> {
        self.0.con.data_received(size);
        self.0.con.data_consumed(size);
        Error::new(err, self.service())
    }

    pub(crate) fn recv_rst_stream(&self, frm: Reset) {
        self.0.remote_reset_stream(frm.reason());
    }

    /// Wakes a waiting sender if both stream and connection capacity are available.
    ///
    /// A sender that has stream capacity but no unclaimed connection capacity
    /// waits in the connection's blocked queue. The capacity timer keeps
    /// running while the sender is not woken.
    fn wake_capacity_waiter(&self) {
        if self.0.flags.get().contains(StreamFlags::WAIT_FOR_CAPACITY)
            && self.0.send_window.get().window_size() > 0
        {
            if self.0.con.unclaimed_send_window() > 0 {
                self.0.send_cap.wake();
                self.stop_capacity_timer();
            } else {
                self.enqueue_blocked();
            }
        }
    }

    /// Queues the sender until connection send capacity is available.
    fn enqueue_blocked(&self) {
        if !self.0.flags.get().contains(StreamFlags::QUEUED) {
            self.0.insert_flag(StreamFlags::QUEUED);
            self.0.con.enqueue_blocked(self.0.id);
        }
    }

    /// Wakes a sender taken from the connection's blocked queue.
    ///
    /// Returns the connection send capacity claimed by the woken sender. Returns
    /// `0` if it no longer waits, its send side is closed or its stream window
    /// is exhausted.
    pub(crate) fn wake_from_queue(&self, budget: WindowSize) -> WindowSize {
        self.0.remove_flag(StreamFlags::QUEUED);
        let win = self.0.send_window.get().window_size();
        if self.0.flags.get().contains(StreamFlags::WAIT_FOR_CAPACITY)
            && !self.0.send.get().is_closed()
            && win > 0
        {
            let claim = cmp::min(win, budget);
            self.0.claim.set(self.0.claim.get() + claim);
            self.0.send_cap.wake();
            self.stop_capacity_timer();
            claim
        } else {
            0
        }
    }

    /// Takes the connection send capacity claimed by the stream.
    pub(crate) fn take_claim(&self) -> WindowSize {
        self.0.claim.replace(0)
    }

    /// Returns the claimed connection send capacity to the connection.
    fn release_claim(&self) {
        let claim = self.take_claim();
        if claim > 0 {
            self.0.con.release_claim(claim);
        }
    }

    pub(crate) fn recv_window_update(&self, frm: WindowUpdate) -> Result<(), Error<StreamError>> {
        if frm.size_increment() == 0 {
            Err(Error::new(StreamError::WindowZeroUpdateValue, self.service()))
        } else {
            let orig = self.0.send_window.get();
            let window = orig
                .inc(frm.size_increment())
                .map_err(|()| Error::new(StreamError::WindowOverflowed, self.service()))?;
            self.0.send_window.set(window);
            self.wake_capacity_waiter();
            Ok(())
        }
    }

    pub(crate) fn update_send_window(&self, upd: i32) -> Result<(), Error<StreamError>> {
        // only streams that can still send have an active window (RFC 9113 §6.9.2)
        if self.0.send.get().is_closed() {
            return Ok(());
        }
        let orig = self.0.send_window.get();
        let window = match upd.cmp(&0) {
            cmp::Ordering::Less => orig.dec(upd.unsigned_abs()),
            cmp::Ordering::Greater => orig
                .inc(upd)
                .map_err(|()| Error::new(StreamError::WindowOverflowed, self.service()))?,
            cmp::Ordering::Equal => return Ok(()),
        };
        #[cfg(feature = "trace")]
        log::trace!(
            "{}: Updating send window size from {} to {}",
            self.tag(),
            orig.window_size,
            window.window_size
        );
        self.0.send_window.set(window);

        // `SETTINGS_INITIAL_WINDOW_SIZE` can grow the window; wake a waiting sender
        self.wake_capacity_waiter();
        Ok(())
    }

    pub(crate) fn update_recv_window(&self, upd: i32) -> Result<Option<WindowSize>, Error<StreamError>> {
        if self.0.recv.get().is_closed() {
            return Ok(None);
        }
        let mut window = match upd.cmp(&0) {
            cmp::Ordering::Less => self.0.recv_window.get().dec(upd.unsigned_abs()),
            cmp::Ordering::Greater => self
                .0
                .recv_window
                .get()
                .inc(upd)
                .map_err(|()| Error::new(StreamError::WindowOverflowed, self.service()))?,
            cmp::Ordering::Equal => return Ok(None),
        };
        let (max, threshold) = self.0.recv_window_limits();
        if let Some(val) = window.update(self.0.recv_size.get(), max, threshold) {
            self.0.recv_window.set(window);
            Ok(Some(val))
        } else {
            self.0.recv_window.set(window);
            Ok(None)
        }
    }

    /// Sends an informational (`1xx`) response for a peer-initiated stream.
    ///
    /// The stream stays idle. Informational responses may be sent any number
    /// of times before the final response is sent with
    /// [`send_response`](Self::send_response).
    ///
    /// Fails with the stream error if the stream is reset or failed, with
    /// [`OperationError::Payload`] if the final response is already sent, with
    /// [`OperationError::Closed`] if the send side is closed, and with
    /// [`OperationError::HeaderListTooLarge`] if the headers exceed the peer's
    /// `SETTINGS_MAX_HEADER_LIST_SIZE`.
    ///
    /// # Panics
    ///
    /// Panics if `status` is not informational or is `101 Switching Protocols`,
    /// which is not allowed in HTTP/2.
    pub fn send_informational(
        &self,
        status: StatusCode,
        headers: HeaderMap,
    ) -> Result<(), Error<OperationError>> {
        assert!(
            status.is_informational() && status != StatusCode::SWITCHING_PROTOCOLS,
            "Status {status} is not a valid HTTP/2 informational status"
        );
        self.0.check_error()?;

        match self.0.send.get() {
            HalfState::Idle => {
                let pseudo = PseudoHeaders::response(status);
                self.0.con.check_header_list_size(&pseudo, &headers)?;
                self.0.con.encode(Headers::new(self.0.id, pseudo, headers, false));
                Ok(())
            }
            HalfState::Payload => Err(Error::new(OperationError::Payload, self.0.con.service())),
            HalfState::Closed(r) => Err(Error::new(OperationError::Closed(r), self.0.con.service())),
        }
    }

    /// Sends response headers for a peer-initiated stream.
    ///
    /// If `eof` is `true`, the headers end the stream. Otherwise the stream
    /// moves to the payload state, and the body is sent with
    /// [`send_payload`](Self::send_payload) or
    /// [`send_trailers`](Self::send_trailers).
    ///
    /// Fails with the stream error if the stream is reset or failed, with
    /// [`OperationError::Payload`] if headers are already sent, with
    /// [`OperationError::Closed`] if the send side is closed, and with
    /// [`OperationError::HeaderListTooLarge`] if the headers exceed the peer's
    /// `SETTINGS_MAX_HEADER_LIST_SIZE`.
    ///
    /// The header map can be passed by value or by reference. It is encoded
    /// without being consumed, so a borrowed map keeps its allocation.
    ///
    /// # Panics
    ///
    /// Panics if `status` is informational, use
    /// [`send_informational`](Self::send_informational) for an interim response.
    pub fn send_response<H>(
        &self,
        status: StatusCode,
        headers: H,
        eof: bool,
    ) -> Result<(), Error<OperationError>>
    where
        H: Borrow<HeaderMap>,
    {
        self.send_response_fields(status, Fields::Ref(headers.borrow()), eof)
    }

    /// Sends response headers from a shared header map.
    ///
    /// Same as [`send_response`](Self::send_response). The connection caches
    /// the encoded header blocks of recently sent shared maps. Sending the same
    /// `Rc` with the same status again copies the cached block instead of
    /// encoding the fields, while the HPACK dynamic table is unchanged.
    /// Responses that repeat the same headers can keep the map in a thread
    /// local.
    ///
    /// # Panics
    ///
    /// Panics if `status` is informational.
    pub fn send_response_shared(
        &self,
        status: StatusCode,
        headers: &Rc<HeaderMap>,
        eof: bool,
    ) -> Result<(), Error<OperationError>> {
        self.send_response_fields(status, Fields::Shared(headers), eof)
    }

    fn send_response_fields(
        &self,
        status: StatusCode,
        headers: Fields<'_>,
        eof: bool,
    ) -> Result<(), Error<OperationError>> {
        // an interim response is not final (RFC 9113 §8.1)
        assert!(
            !status.is_informational(),
            "Status {status} is not a final status"
        );
        self.0.check_error()?;

        match self.0.send.get() {
            HalfState::Idle => {
                let pseudo = PseudoHeaders::response(status);
                self.0.con.check_header_list_size(&pseudo, headers.map())?;

                // encode before closing, closing the last stream of a disconnecting
                // connection closes io and drops later frames
                self.0.con.encode_headers_ref(self.0.id, &pseudo, headers, eof);
                if eof {
                    self.close_send();
                } else {
                    self.0.state_send_payload();
                }
                Ok(())
            }
            HalfState::Payload => Err(Error::new(OperationError::Payload, self.0.con.service())),
            HalfState::Closed(r) => Err(Error::new(OperationError::Closed(r), self.0.con.service())),
        }
    }

    /// Sends payload bytes, waiting for flow-control capacity as needed.
    ///
    /// See [`send_pages`](Self::send_pages).
    pub fn send_payload<D>(
        &self,
        data: D,
        eof: bool,
    ) -> impl Future<Output = Result<(), Error<OperationError>>>
    where
        Bytes: From<D>,
    {
        self.send_pages(Bytes::from(data), eof)
    }

    /// Sends paged payload data, waiting for flow-control capacity as needed.
    ///
    /// The data is split into `DATA` frames by the available send window and
    /// the peer's maximum frame size. If `eof` is `true`, the last frame ends
    /// the stream. Empty data with `eof` sends an empty `DATA` frame with
    /// `END_STREAM`; empty data without `eof` sends nothing. While the io
    /// write buffer is above its high watermark, sending pauses until the
    /// peer reads enough of it.
    ///
    /// Fails with [`OperationError::Idle`] if headers are not sent yet, with
    /// [`OperationError::Closed`] if the send side is closed, with the stream
    /// error if the stream is reset or failed, and with
    /// [`StreamError::CapacityTimeout`] if send capacity is not available in
    /// time, see [`send_capacity`](Self::send_capacity).
    ///
    /// Dropping the future before it completes may leave part of the data
    /// sent; the stream stays in the payload state.
    ///
    /// Only one task at a time may send payload or wait for capacity on the
    /// stream, see [`StreamRef`].
    pub fn send_pages<D>(
        &self,
        data: D,
        eof: bool,
    ) -> impl Future<Output = Result<(), Error<OperationError>>>
    where
        StreamData: From<D>,
    {
        // convert eagerly, an `async fn` would keep both `D` and `StreamData`
        let mut data = StreamData::from(data);

        async move {
            match self.0.send.get() {
                HalfState::Payload => {
                    // check if stream is disconnected
                    self.0.check_error()?;

                    #[cfg(feature = "trace")]
                    log::trace!(
                        "{}: {:?} sending {} bytes, eof: {eof}, send: {:?}",
                        self.0.tag(),
                        self.0.id,
                        data.len(),
                        self.0.send.get()
                    );

                    // pass connection capacity left after sending to queued streams,
                    // even if no data is sent after a successful `send_capacity()`
                    let _guard = PassCapacity(&self.0.con);

                    // eof and empty data
                    if data.is_empty() {
                        if eof {
                            let mut data = Data::new(self.0.id, Bytes::new());
                            data.set_end_stream();

                            // write to io buffer before closing, see `send_response_fields`
                            self.0.con.encode(data);
                            self.close_send();
                        }
                        return Ok(());
                    }

                    loop {
                        // the io write buffer is full, wait until the peer reads it
                        if self.0.con.io().is_wr_backpressure() {
                            self.write_ready().await?;
                        }

                        // calculate available send window size
                        self.release_claim();
                        let win = self.available_send_capacity() as usize;
                        if win > 0 {
                            let size =
                                cmp::min(win, cmp::min(data.len(), self.0.con.remote_frame_size()));

                            // write to io buffer
                            let empty = self
                                .0
                                .con
                                .encode_data_frame(|buf| {
                                    data.encode(self.0.tag(), self.0.id, size, eof, buf)
                                })
                                .map_err(|_| OperationError::Disconnected)
                                .into_error()?;

                            // update send windows before closing; a closed stream passes
                            // the connection capacity left to queued streams
                            self.0.send_window.set(self.0.send_window.get().dec(size as u32));
                            self.0.con.consume_send_window(size as u32);

                            if eof && empty {
                                self.close_send();
                            }

                            if empty {
                                return Ok(());
                            }
                        } else {
                            #[cfg(feature = "trace")]
                            log::trace!(
                                "{}: Not enough sending capacity for {:?} remaining {:?}",
                                self.0.tag(),
                                self.0.id,
                                data.len()
                            );

                            // wait for available send window
                            self.send_capacity().await?;
                        }
                    }
                }
                HalfState::Idle => Err(Error::new(OperationError::Idle, self.0.con.service())),
                HalfState::Closed(reason) => {
                    Err(Error::new(OperationError::Closed(reason), self.0.con.service()))
                }
            }
        }
    }

    /// Sends trailers and closes the local side of the stream.
    ///
    /// Does nothing if the stream is not in the payload state. Fails if the
    /// trailers exceed the peer's `SETTINGS_MAX_HEADER_LIST_SIZE`; the stream
    /// then stays in the payload state.
    ///
    /// The header map can be passed by value or by reference. It is encoded
    /// without being consumed, so a borrowed map keeps its allocation.
    pub fn send_trailers<H>(&self, map: H) -> Result<(), Error<OperationError>>
    where
        H: Borrow<HeaderMap>,
    {
        self.send_trailers_fields(Fields::Ref(map.borrow()))
    }

    /// Sends trailers from a shared header map and closes the local side of
    /// the stream.
    ///
    /// Same as [`send_trailers`](Self::send_trailers). The encoded block is
    /// cached like in [`send_response_shared`](Self::send_response_shared).
    pub fn send_trailers_shared(&self, map: &Rc<HeaderMap>) -> Result<(), Error<OperationError>> {
        self.send_trailers_fields(Fields::Shared(map))
    }

    fn send_trailers_fields(&self, map: Fields<'_>) -> Result<(), Error<OperationError>> {
        if self.0.send.get() == HalfState::Payload {
            let pseudo = PseudoHeaders::default();
            self.0.con.check_header_list_size(&pseudo, map.map())?;
            self.0.con.encode_headers_ref(self.0.id, &pseudo, map, true);
            self.close_send();

            // pass connection capacity left unused after `send_capacity()` to queued streams
            self.0.con.wake_blocked();
        }
        Ok(())
    }

    /// Returns the send capacity available now, the smaller of the stream and
    /// connection windows.
    ///
    /// Connection capacity claimed by other streams that were woken to send
    /// is not available until they run.
    pub fn available_send_capacity(&self) -> WindowSize {
        // the stream's own claim is available to it
        let con = self.0.con.unclaimed_send_window() + self.0.claim.get();
        cmp::min(
            self.0.send_window.get().window_size(),
            cmp::min(con, self.0.con.send_window_size()),
        )
    }

    fn start_capacity_timer(&self) {
        if !self.0.flags.get().contains(StreamFlags::CAPACITY_TIMER)
            && let Some(to) = self.0.con.config().capacity_timeout
        {
            self.0.insert_flag(StreamFlags::CAPACITY_TIMER);
            self.0.capacity_epoch.set(self.0.con.send_window_updates());
            timer::register(to, self);
        }
    }

    pub(crate) fn stop_capacity_timer(&self) {
        if self.0.flags.get().contains(StreamFlags::CAPACITY_TIMER) {
            self.0.remove_flag(StreamFlags::CAPACITY_TIMER);
            timer::unregister(self);
        }
    }

    pub(crate) fn capacity_timeout(&self) {
        self.0.remove_flag(StreamFlags::CAPACITY_TIMER);

        // nobody waits or send side is already closed
        if !self.0.flags.get().contains(StreamFlags::WAIT_FOR_CAPACITY) || self.0.send.get().is_closed() {
            return;
        }

        // capacity is available but the sender was not woken
        if self.available_send_capacity() > 0 {
            self.0.send_cap.wake();
            return;
        }

        // the capacity is claimed by streams woken while the sender waited.
        // A claim reserves capacity only until its stream runs, but a stream
        // that stopped polling `poll_send_capacity()` without calling
        // `cancel_send_capacity()` keeps its claim. Revoke the claims and
        // claim the capacity for the sender.
        let win = cmp::min(
            self.0.send_window.get().window_size(),
            self.0.con.send_window_size(),
        );
        if win > 0 {
            self.0.con.revoke_claims(win);
            self.0.claim.set(win);
            self.0.send_cap.wake();
            return;
        }

        // the sender waits in the blocked queue behind other streams while
        // the peer keeps opening the connection window
        if self.0.flags.get().contains(StreamFlags::QUEUED)
            && self.0.send_window.get().window_size() > 0
            && self.0.capacity_epoch.get() != self.0.con.send_window_updates()
        {
            self.start_capacity_timer();
            return;
        }

        log::warn!(
            "{}: Capacity availability timed-out for {:?}",
            self.0.tag(),
            self.0.id,
        );
        self.reset_with(Reason::CANCEL, StreamError::CapacityTimeout);
        self.0.failed(Error::new(
            OperationError::Stream(StreamError::CapacityTimeout),
            self.service(),
        ));
        self.0.con.capacity_timeout(self.0.id);
    }

    /// Waits until send capacity is available and returns it.
    ///
    /// Fails with [`OperationError::Closed`] if the send side is closed, and
    /// with the stream or connection error if either failed. If capacity is
    /// not available within the
    /// [capacity timeout](crate::ServiceConfig::set_capacity_timeout), the
    /// stream is reset with `CANCEL` and the wait fails with
    /// [`StreamError::CapacityTimeout`].
    ///
    /// Only one task at a time may wait for capacity or send payload on the
    /// stream, see [`StreamRef`].
    pub async fn send_capacity(&self) -> Result<WindowSize, Error<OperationError>> {
        let _guard = CapacityWaiter(self);
        poll_fn(|cx| self.poll_send_capacity(cx)).await
    }

    /// Stops waiting for send capacity.
    ///
    /// Ends a wait started by [`poll_send_capacity`](Self::poll_send_capacity)
    /// that the caller abandons: stops the capacity timeout and passes the
    /// connection send capacity reserved for the stream to other waiting
    /// streams. Does nothing if the stream does not wait for capacity.
    /// Dropping a [`send_capacity`](Self::send_capacity) future does the same.
    pub fn cancel_send_capacity(&self) {
        if self.0.flags.get().contains(StreamFlags::WAIT_FOR_CAPACITY) {
            self.cancel_capacity_wait();
            // the abandoned wait needs no wake, do not keep its task alive
            drop(self.0.send_cap.take_local());
            self.release_claim();
            self.0.con.wake_blocked();
        }
    }

    /// Closes the send side. A closed send side does not wait for capacity or
    /// keep connection capacity reserved.
    fn close_send(&self) {
        self.0.state_send_close(None);
        self.cancel_send_capacity();
    }

    /// Stops waiting for send capacity.
    fn cancel_capacity_wait(&self) {
        self.0.remove_flag(StreamFlags::WAIT_FOR_CAPACITY);
        self.stop_capacity_timer();
    }

    /// Polls for available send capacity.
    ///
    /// Starts the capacity timeout while capacity is unavailable, see
    /// [`StreamRef::send_capacity`].
    ///
    /// A wake can reserve connection send capacity for the stream, other
    /// streams cannot use it until the stream polls again, sends data,
    /// closes its send side or is reset. A caller that stops polling before
    /// the poll returns `Ready` must call
    /// [`cancel_send_capacity`](Self::cancel_send_capacity), otherwise the
    /// capacity timeout stays armed until the stream is woken, and other
    /// streams wait for the reserved capacity until their own capacity
    /// timeout, or indefinitely if the timeout is disabled.
    ///
    /// Only one task at a time may wait for capacity or send payload on the
    /// stream, see [`StreamRef`].
    pub fn poll_send_capacity(
        &self,
        cx: &Context<'_>,
    ) -> Poll<Result<WindowSize, Error<OperationError>>> {
        // the claim only reserves capacity until the woken sender runs
        self.release_claim();

        if let Err(err) = self.0.check_error().and_then(|()| self.0.con.check_error()) {
            self.cancel_capacity_wait();
            self.0.con.wake_blocked();
            return Poll::Ready(Err(err));
        }

        // nothing can be sent after the send side is closed
        if let HalfState::Closed(reason) = self.0.send.get() {
            self.cancel_capacity_wait();
            self.0.con.wake_blocked();
            return Poll::Ready(Err(Error::new(OperationError::Closed(reason), self.service())));
        }

        let win = self.available_send_capacity();
        if win > 0 {
            self.cancel_capacity_wait();
            Poll::Ready(Ok(win))
        } else {
            self.0.send_cap.register(cx.waker());
            self.0.insert_flag(StreamFlags::WAIT_FOR_CAPACITY);
            self.start_capacity_timer();
            if self.0.send_window.get().window_size() > 0 {
                // blocked on the connection window
                self.enqueue_blocked();
            } else {
                // blocked on the stream window, pass the connection capacity on
                self.0.con.wake_blocked();
            }
            Poll::Pending
        }
    }

    /// Waits until the io write back-pressure is released.
    ///
    /// Fails if the stream is reset or failed, its send side is closed, or the
    /// connection is closed.
    async fn write_ready(&self) -> Result<(), Error<OperationError>> {
        let mut ready = pin::pin!(self.0.con.io().write_ready());
        poll_fn(|cx| {
            if let Err(err) = self.0.check_error().and_then(|()| self.0.con.check_error()) {
                return Poll::Ready(Err(err));
            }
            if let HalfState::Closed(reason) = self.0.send.get() {
                return Poll::Ready(Err(Error::new(OperationError::Closed(reason), self.service())));
            }
            // stream state changes wake the send task
            self.0.send_cap.register(cx.waker());
            ready
                .as_mut()
                .poll(cx)
                .map_err(|_| Error::new(OperationError::Disconnected, self.service()))
        })
        .await
    }

    /// Returns `true` if the stream or its connection has an error.
    pub(crate) fn has_error(&self) -> bool {
        self.0.check_error().is_err() || self.0.con.check_error().is_err()
    }

    /// Returns `true` if the stream is reset by either side, has failed, or
    /// the connection is closed.
    pub fn is_reset(&self) -> bool {
        self.has_error() || self.0.con.is_closed()
    }

    /// Returns a waiter that completes when the stream state changes.
    ///
    /// The waiter completes once the receive side of the stream closes,
    /// which includes a reset by either side and a stream failure, and while
    /// the connection is closed. A wake does not always mean a reset, check
    /// [`is_reset`](Self::is_reset) after it completes and poll again to
    /// keep waiting. The waiter registers on its first poll and misses
    /// earlier changes, check [`is_reset`](Self::is_reset) before waiting.
    pub fn on_reset(&self) -> Waiter<'_> {
        self.0.con.io().waiter(waiter_tag(self.0.id))
    }
}

/// Returns the io waiter tag of the stream.
pub(crate) fn waiter_tag(id: StreamId) -> usize {
    u32::from(id) as usize
}

/// Stops the capacity wait if the `send_capacity()` future is dropped.
struct CapacityWaiter<'a>(&'a StreamRef);

impl Drop for CapacityWaiter<'_> {
    fn drop(&mut self) {
        // an abandoned wait passes its claim on. After a successful wait the
        // capacity is passed on once the stream sends data, closes its send
        // side or is dropped.
        self.0.cancel_send_capacity();
    }
}

/// Wakes streams waiting for connection capacity when sending stops.
struct PassCapacity<'a>(&'a Connection);

impl Drop for PassCapacity<'_> {
    fn drop(&mut self) {
        self.0.wake_blocked();
    }
}

impl Eq for StreamRef {}

impl PartialEq for StreamRef {
    fn eq(&self, other: &StreamRef) -> bool {
        Rc::as_ptr(&self.0) == Rc::as_ptr(&other.0)
    }
}

impl hash::Hash for StreamRef {
    fn hash<H: hash::Hasher>(&self, state: &mut H) {
        Rc::as_ptr(&self.0).hash(state);
    }
}

impl ops::Deref for Stream {
    type Target = StreamRef;

    #[inline]
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        if !self.0.0.flags.get().contains(StreamFlags::NO_RESET_ON_DROP) {
            self.0.reset(Reason::CANCEL);
        }
    }
}

impl fmt::Debug for Stream {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut builder = f.debug_struct("Stream");
        builder
            .field("stream_id", &self.0.0.id)
            .field("recv_state", &self.0.0.recv.get())
            .field("send_state", &self.0.0.send.get())
            .finish()
    }
}

impl fmt::Debug for StreamState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut builder = f.debug_struct("StreamState");
        builder
            .field("id", &self.id)
            .field("recv", &self.recv.get())
            .field("recv_window", &self.recv_window.get())
            .field("recv_size", &self.recv_size.get())
            .field("send", &self.send.get())
            .field("send_window", &self.send_window.get())
            .field("flags", &self.flags.get())
            .finish()
    }
}

pub(super) fn parse_u64(src: &[u8]) -> Option<u64> {
    // a value has at least one digit (RFC 9110 §8.6); up to 19 digits cannot overflow
    if src.is_empty() || src.len() > 19 {
        None
    } else {
        let mut ret = 0;
        for &d in src {
            if !d.is_ascii_digit() {
                return None;
            }

            ret *= 10;
            ret += u64::from(d - b'0');
        }

        Some(ret)
    }
}

/// Payload for [`StreamRef::send_pages`], created from `Bytes` or
/// `BytePages`.
#[derive(Debug)]
pub struct StreamData(Either<Bytes, BytePages>);

impl From<Bytes> for StreamData {
    fn from(bytes: Bytes) -> Self {
        Self(Either::Left(bytes))
    }
}

impl From<BytePages> for StreamData {
    fn from(bytes: BytePages) -> Self {
        Self(Either::Right(bytes))
    }
}

impl StreamData {
    fn len(&self) -> usize {
        match &self.0 {
            Either::Left(b) => b.len(),
            Either::Right(b) => b.len(),
        }
    }

    fn is_empty(&self) -> bool {
        match &self.0 {
            Either::Left(b) => b.is_empty(),
            Either::Right(b) => b.is_empty(),
        }
    }

    #[allow(clippy::used_underscore_binding)]
    fn encode(
        &mut self,
        _tag: &'static str,
        id: StreamId,
        mut size: usize,
        eof: bool,
        dst: &mut BytePages,
    ) -> bool {
        #[cfg(feature = "trace")]
        log::trace!("{_tag}: {id:?} sending {size} out of {} bytes", self.len());

        if size >= self.len() {
            let head = Head::new(Kind::Data, u8::from(eof), id).to_bytes(size);
            match &mut self.0 {
                Either::Left(b) if b.is_empty() => {
                    dst.extend_from_slice(&head);
                }
                Either::Left(b) if b.len() <= frame::SMALL_DATA_SIZE => {
                    dst.put_slices(&[&head, b]);
                    *b = Bytes::new();
                }
                Either::Left(b) => {
                    dst.extend_from_slice(&head);
                    dst.append(mem::take(b));
                }
                Either::Right(pages) => {
                    dst.extend_from_slice(&head);
                    pages.move_to(dst);
                }
            }
            true
        } else {
            let head = Head::new(Kind::Data, 0, id).to_bytes(size);
            match &mut self.0 {
                Either::Left(b) if size <= frame::SMALL_DATA_SIZE => {
                    dst.put_slices(&[&head, &b[..size]]);
                    b.advance_to(size);
                }
                Either::Left(b) => {
                    dst.extend_from_slice(&head);
                    dst.append(b.split_to(size));
                }
                Either::Right(pages) => {
                    dst.extend_from_slice(&head);
                    // a frame that ends at a page boundary must not touch the
                    // next page; splitting a page may copy it
                    while size > 0
                        && let Some(mut page) = pages.take()
                    {
                        if page.len() <= size {
                            size -= page.len();
                            dst.append(page);
                        } else {
                            dst.append(page.split_to(size));
                            pages.prepend(page);
                            break;
                        }
                    }
                }
            }
            false
        }
    }
}

/// Returns the name of the first pseudo-header present.
fn pseudo_name(pseudo: &PseudoHeaders) -> Option<&'static str> {
    if pseudo.method.is_some() {
        Some("method")
    } else if pseudo.scheme.is_some() {
        Some("scheme")
    } else if pseudo.authority.is_some() {
        Some("authority")
    } else if pseudo.path.is_some() {
        Some("path")
    } else if pseudo.protocol.is_some() {
        Some("protocol")
    } else if pseudo.status.is_some() {
        Some("status")
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use ntex_bytes::{BytePages, Bytes, BytesMut};
    use ntex_codec::Decoder;

    use super::*;
    use crate::{Codec, frame::Frame};

    /// STATEMENT: `StreamData::encode` frames `Bytes` payloads across the small-data copy
    /// threshold for both complete and split sends without corrupting payload bytes or flags.
    ///
    /// HOW:
    /// - Encode payloads of 0, 13, 4096, and 4097 bytes as complete frames with `eof = true` and
    ///   verify decoded payload and `END_STREAM`.
    /// - Encode a 6000-byte payload split into chunks of 1000, 4096, and 904 bytes (covering both
    ///   the `put_slices` + `advance_to` path and the `append` + `split_to` path on a second
    ///   9000-byte payload split at 4097 bytes), verifying exact reassembly and `END_STREAM` only
    ///   on the final frame.
    #[test]
    fn stream_data_encode_small_and_large_frames() {
        let codec = Codec::default();
        let id = StreamId::from(1);

        for len in [0usize, 13, frame::SMALL_DATA_SIZE, frame::SMALL_DATA_SIZE + 1] {
            let payload = Bytes::from((0..len).map(|i| (i % 251) as u8).collect::<Vec<_>>());
            let mut data = StreamData::from(payload.clone());
            let mut dst = BytePages::default();
            assert!(data.encode("test", id, len, true, &mut dst));
            assert!(data.is_empty());

            let mut wire = BytesMut::copy_from_slice(dst.freeze());
            let Some(Frame::Data(frm)) = codec.decode(&mut wire).unwrap() else {
                panic!("expected DATA frame for len={len}")
            };
            assert!(frm.is_end_stream());
            assert_eq!(frm.payload(), &payload);
            assert!(wire.is_empty());
        }

        // Split sends covering both `<= SMALL_DATA_SIZE` (`advance_to`) and `> SMALL_DATA_SIZE` (`split_to`)
        for (total, chunks) in [
            (6000usize, &[1000usize, frame::SMALL_DATA_SIZE, 904][..]),
            (9000usize, &[frame::SMALL_DATA_SIZE + 1, 4903][..]),
        ] {
            let expected: Vec<u8> = (0..total).map(|i| (i % 251) as u8).collect();
            let mut data = StreamData::from(Bytes::from(expected.clone()));
            let mut dst = BytePages::default();

            for (idx, &chunk) in chunks.iter().enumerate() {
                let is_last = idx + 1 == chunks.len();
                let done = data.encode("test", id, chunk, true, &mut dst);
                assert_eq!(done, is_last);
            }
            assert!(data.is_empty());

            let mut wire = BytesMut::copy_from_slice(dst.freeze());
            let mut reassembled = Vec::new();
            for (idx, &chunk) in chunks.iter().enumerate() {
                let Some(Frame::Data(frm)) = codec.decode(&mut wire).unwrap() else {
                    panic!("expected DATA chunk {idx}")
                };
                assert_eq!(frm.payload().len(), chunk);
                assert_eq!(frm.is_end_stream(), idx + 1 == chunks.len());
                reassembled.extend_from_slice(frm.payload());
            }
            assert!(wire.is_empty());
            assert_eq!(reassembled, expected);
        }
    }

    /// STATEMENT: A paged `DATA` frame that ends exactly at a page boundary leaves the next
    /// page untouched.
    ///
    /// HOW:
    /// - Encode the first 16 KiB of two `Vec`-backed 16 KiB pages as a non-final frame.
    /// - Verify the frame carries the first page, and the remaining page keeps its
    ///   allocation, which splitting it would replace with a copy.
    #[test]
    fn stream_data_encode_page_boundary_keeps_next_page() {
        let (first, second) = (vec![1u8; 16_384], vec![2u8; 16_384]);
        let second_ptr = second.as_ptr();
        let mut pages = BytePages::default();
        pages.append(first.clone());
        pages.append(second);
        let mut data = StreamData::from(pages);
        let mut dst = BytePages::default();
        assert!(!data.encode("test", StreamId::from(1), 16_384, false, &mut dst));

        let mut wire = BytesMut::copy_from_slice(dst.freeze());
        let Some(Frame::Data(frm)) = Codec::default().decode(&mut wire).unwrap() else {
            panic!("expected DATA frame")
        };
        assert!(!frm.is_end_stream());
        assert_eq!(frm.payload(), &first[..]);

        let Either::Right(rest) = &data.0 else {
            panic!("expected pages")
        };
        let rest: Vec<_> = rest.iter().collect();
        assert_eq!(rest.len(), 1);
        assert_eq!(rest[0].len(), 16_384);
        assert_eq!(rest[0].as_ptr(), second_ptr);
    }
}
