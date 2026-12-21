use std::{convert::Infallible, fmt, future::Future, pin::Pin, rc::Rc};
use std::{task::Context, task::Poll, time::SystemTime};

use ntex_bytes::{BufMut, ByteString, BytesMut};
use ntex_dispatcher::Dispatcher as IoDispatcher;
use ntex_error::Error;
use ntex_http::{HeaderMap, Method};
use ntex_io::{IoBoxed, IoRef, Waiter};
use ntex_service::{Pipeline, cfg::Cfg};
use ntex_util::{channel::pool, time::Millis, time::Sleep, time::system_time};

use crate::{OperationError, ServiceConfig, codec::Codec, stream::Stream};
use crate::{connection::Connection, dispatcher::Dispatcher};

use super::stream::{HandleService, InflightStorage, RecvStream, SendStream};

/// Client for one HTTP/2 connection.
///
/// Clones share the connection. Dropping the last clone starts a graceful
/// disconnect: the connection closes after its open streams complete.
#[derive(Clone)]
pub struct SimpleClient(Rc<ClientRef>);

/// Shared state for an HTTP/2 client connection.
struct ClientRef {
    id: ByteString,
    con: Connection,
    authority: ByteString,
    storage: InflightStorage,
    created: SystemTime,
}

impl SimpleClient {
    /// Creates a client over an established HTTP/2 transport.
    ///
    /// The transport must be ready for the HTTP/2 connection preface; the client sends the
    /// preface and its `SETTINGS` at once. The [`ServiceConfig`] is taken from the
    /// transport's shared configuration. `authority` is the `:authority` of requests. If
    /// `secure` is `true`, requests use the `https` `:scheme`, otherwise `http`.
    pub fn new<T>(io: T, secure: bool, authority: ByteString) -> Self
    where
        IoBoxed: From<T>,
    {
        let io: IoBoxed = io.into();
        let cfg = io.shared().get();
        SimpleClient::with_params(
            io,
            cfg,
            secure,
            authority,
            false,
            InflightStorage::default(),
            pool::new(),
        )
    }

    pub(super) fn with_params(
        io: IoBoxed,
        cfg: Cfg<ServiceConfig>,
        secure: bool,
        authority: ByteString,
        skip_unknown_streams: bool,
        storage: InflightStorage,
        pool: pool::Pool<()>,
    ) -> Self {
        let codec = Codec::default();
        codec.set_max_headers(cfg.max_headers);

        let con = Connection::new(false, io.get_ref(), codec, cfg, false, skip_unknown_streams, pool);
        con.set_secure(secure);

        let disp = Pipeline::new(
            (),
            Dispatcher::<Infallible, _>::new(
                con.clone(),
                Pipeline::new((), HandleService::new(storage.clone())),
                None,
            ),
        );

        let fut = IoDispatcher::new(io, con.codec().clone(), disp);
        let con2 = con.clone();
        ntex_util::spawn(async move {
            let _ = fut.await;
            con2.release();
        });

        SimpleClient(Rc::new(ClientRef {
            con,
            authority,
            storage,
            id: gen_id(),
            created: system_time(),
        }))
    }

    #[inline]
    /// Returns the client identifier, a random string generated on creation.
    pub fn id(&self) -> &ByteString {
        &self.0.id
    }

    #[inline]
    /// Returns the tag of the transport's shared configuration.
    pub fn tag(&self) -> &'static str {
        self.0.con.tag()
    }

    #[inline]
    /// Returns the service name of the connection's [`ServiceConfig`].
    pub fn service(&self) -> &'static str {
        self.0.con.service()
    }

    #[inline]
    /// Returns when this client was created.
    pub fn created(&self) -> SystemTime {
        self.0.created
    }

    #[inline]
    /// Opens a stream and sends request headers to the peer.
    ///
    /// Waits until the peer's concurrent stream limit allows a new stream.
    /// `path` is the `:path` pseudo-header including the query. For `CONNECT`,
    /// `:path` and `:scheme` are omitted (RFC 9113 §8.5). If `eof` is `true`, the
    /// headers end the request; otherwise the body is sent with the returned
    /// [`SendStream`].
    ///
    /// Fails if the connection is failed, closing or disconnecting, or received `GOAWAY`,
    /// and with [`OperationError::HeaderListTooLarge`] if the headers exceed the peer's
    /// `SETTINGS_MAX_HEADER_LIST_SIZE`.
    pub fn send(
        &self,
        method: Method,
        path: ByteString,
        headers: HeaderMap,
        eof: bool,
    ) -> impl Future<Output = Result<(SendStream, RecvStream), Error<OperationError>>> {
        SendFut {
            fut: self
                .0
                .con
                .send_request(self.0.authority.clone(), method, path, headers, eof),
            storage: &self.0.storage,
        }
    }

    /// Reserves a stream for a later request.
    ///
    /// The reserved stream is counted by [`active_streams`](Self::active_streams)
    /// until the reservation is dropped or the request's stream is closed.
    /// Returns `None` if the connection is not [ready](Self::is_ready).
    ///
    /// Graceful disconnect waits for outstanding reservations; a reserved
    /// stream can be opened after [`close`](Self::close) is called. A
    /// reservation does not hold a stream if the peer lowers its limit, see
    /// [`StreamReservation::send`].
    pub fn reserve(&self) -> Option<StreamReservation> {
        if self.0.con.reserve_stream() {
            Some(StreamReservation(Some(self.clone())))
        } else {
            None
        }
    }

    #[inline]
    /// Returns whether the connection can open another stream.
    ///
    /// The connection is ready if the [active streams](Self::active_streams) are below the
    /// peer's concurrent stream limit, and the connection is not failed, closing or
    /// disconnecting and has not received `GOAWAY`.
    pub fn is_ready(&self) -> bool {
        self.0.con.is_ready()
    }

    #[inline]
    /// Waits until the connection can open another stream.
    ///
    /// The stream is not reserved; another request can take it first. Use
    /// [`reserve`](Self::reserve) to keep it. Fails if the connection is
    /// failed, closing or disconnecting, or received `GOAWAY`.
    pub async fn ready(&self) -> Result<(), Error<OperationError>> {
        self.0.con.ready().await
    }

    #[inline]
    /// Starts a graceful disconnect.
    ///
    /// New requests are refused. The connection closes after its open streams and
    /// reservations complete. The client does not send `GOAWAY`.
    pub fn close(&self) {
        log::debug!("Closing client");
        self.0.con.disconnect_when_ready();
    }

    #[inline]
    /// Closes the connection without waiting for open streams.
    ///
    /// New requests, and requests waiting for a stream, fail at once with
    /// [`OperationError::Disconnected`]. Open streams fail once the connection
    /// is closed.
    pub fn force_close(&self) {
        self.0.con.close();
    }

    #[inline]
    /// Starts a graceful disconnect and returns a future that waits for it.
    ///
    /// Dropping the returned [`ClientDisconnect`] before completion closes the connection
    /// without waiting for open streams.
    pub fn disconnect(&self) -> ClientDisconnect {
        ClientDisconnect::new(self.clone())
    }

    #[inline]
    /// Returns whether the connection is closed.
    pub fn is_closed(&self) -> bool {
        self.0.con.is_closed()
    }

    #[inline]
    /// Returns whether a graceful disconnect is in progress.
    ///
    /// Also `true` after the peer sent `GOAWAY`.
    pub fn is_disconnecting(&self) -> bool {
        self.0.con.is_disconnecting()
    }

    #[inline]
    /// Returns a future that completes when the connection is closed.
    pub fn on_disconnect(&self) -> Waiter<'static> {
        self.0.con.io().on_disconnect()
    }

    #[inline]
    /// Returns the authority used for requests.
    pub fn authority(&self) -> &ByteString {
        &self.0.authority
    }

    /// Returns the peer's maximum concurrent stream count.
    ///
    /// Until the peer's first `SETTINGS` frame is received, the limit is assumed to be 100.
    /// `None` means the peer sets no limit.
    pub fn max_streams(&self) -> Option<u32> {
        self.0.con.max_streams()
    }

    /// Returns the number of active client-initiated streams, including reservations.
    ///
    /// A stream is active from [`send`](Self::send) until both of its sides
    /// are closed or it is reset.
    pub fn active_streams(&self) -> u32 {
        self.0.con.active_streams()
    }

    /// Sets a callback that is called when the connection's stream capacity changes.
    ///
    /// The callback is called when a client-initiated stream or reservation is released,
    /// when the peer changes its maximum concurrent stream count, and when the connection
    /// starts disconnecting, fails or is closed. It runs inside the connection's dispatcher
    /// or inside the call that triggers the change, such as dropping a stream or
    /// [`close`](Self::close), so it should only schedule work, for example wake a task.
    /// Setting a new callback replaces the previous one. The callback must not hold the
    /// client; it would keep the connection alive.
    pub fn on_capacity<F>(&self, f: F)
    where
        F: Fn() + 'static,
    {
        self.0.con.set_on_capacity(Some(Rc::new(f)));
    }

    #[doc(hidden)]
    /// Returns the number of keep-alive `PING` frames sent, saturating at [`u16::MAX`].
    pub fn pings_count(&self) -> u16 {
        self.0.con.pings_count()
    }

    #[doc(hidden)]
    /// Returns the underlying I/O object.
    pub fn io_ref(&self) -> &IoRef {
        self.0.con.io()
    }
}

impl Drop for SimpleClient {
    fn drop(&mut self) {
        if Rc::strong_count(&self.0) == 1 {
            self.0.con.disconnect_when_ready();
        }
    }
}

/// Reserved stream of an HTTP/2 client connection.
///
/// Created by [`SimpleClient::reserve`]. Dropping the reservation without
/// sending a request releases the stream. The reservation keeps the client alive.
pub struct StreamReservation(Option<SimpleClient>);

impl StreamReservation {
    /// Opens the reserved stream and sends request headers to the peer.
    ///
    /// Fails with [`OperationError::LocalReset`] and `REFUSED_STREAM` if the
    /// peer lowered its concurrent stream limit and the open streams reach it.
    /// The request is not sent and can be retried with
    /// [`SimpleClient::send`], which waits for a free stream.
    ///
    /// Also fails if the connection is failed or closing, or received `GOAWAY`, or the
    /// headers exceed the peer's `SETTINGS_MAX_HEADER_LIST_SIZE`. The reservation is
    /// released on failure.
    pub fn send(
        mut self,
        method: Method,
        path: ByteString,
        headers: HeaderMap,
        eof: bool,
    ) -> Result<(SendStream, RecvStream), Error<OperationError>> {
        let Some(client) = self.0.take() else { unreachable!() };
        match client
            .0
            .con
            .send_reserved_request(client.0.authority.clone(), method, path, headers, eof)
        {
            Ok(stream) => Ok(client.0.storage.inflight(stream)),
            Err(err) => {
                client.0.con.release_reserved_stream();
                Err(err)
            }
        }
    }
}

impl Drop for StreamReservation {
    fn drop(&mut self) {
        if let Some(client) = self.0.take() {
            client.0.con.release_reserved_stream();
        }
    }
}

impl fmt::Debug for StreamReservation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ntex_h2::StreamReservation").finish()
    }
}

impl fmt::Debug for SimpleClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ntex_h2::SimpleClient")
            .field("authority", &self.0.authority)
            .field("connection", &self.0.con)
            .finish()
    }
}

/// Future that waits for a graceful disconnect of a client connection.
///
/// Created by [`SimpleClient::disconnect`]. Resolves to `Err` once the connection is
/// closed, with the error that closed it; a clean close reports
/// [`OperationError::Disconnected`]. Dropping the future closes the connection without
/// waiting for open streams.
#[derive(Debug)]
pub struct ClientDisconnect {
    client: SimpleClient,
    disconnect: Waiter<'static>,
    timeout: Option<Sleep>,
}

impl ClientDisconnect {
    fn new(client: SimpleClient) -> Self {
        log::debug!("Disconnecting client");

        client.0.con.disconnect_when_ready();
        ClientDisconnect {
            disconnect: client.on_disconnect(),
            timeout: None,
            client,
        }
    }

    #[must_use]
    /// Sets the maximum time to wait for the graceful disconnect.
    ///
    /// When it expires, the connection is closed without waiting for open streams and the
    /// future fails with [`OperationError::Disconnected`].
    pub fn disconnect_timeout<T>(mut self, timeout: T) -> Self
    where
        Millis: From<T>,
    {
        self.timeout = Some(Sleep::new(timeout.into()));
        self
    }
}

impl Drop for ClientDisconnect {
    fn drop(&mut self) {
        self.client.0.con.close();
    }
}

impl Future for ClientDisconnect {
    type Output = Result<(), Error<OperationError>>;

    #[inline]
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let mut this = self.as_mut();

        if Pin::new(&mut this.disconnect).poll(cx).is_ready() {
            return Poll::Ready(this.client.0.con.check_error_with_disconnect());
        } else if let Some(ref mut sleep) = this.timeout
            && sleep.poll_elapsed(cx).is_ready()
        {
            this.client.0.con.close();
            return Poll::Ready(Err(Error::new(
                OperationError::Disconnected,
                self.client.0.con.service(),
            )));
        }
        Poll::Pending
    }
}

pin_project_lite::pin_project! {
    /// Send request future that registers the opened stream.
    struct SendFut<'a, F> {
        #[pin]
        fut: F,
        storage: &'a InflightStorage,
    }
}

impl<F> Future for SendFut<'_, F>
where
    F: Future<Output = Result<Stream, Error<OperationError>>>,
{
    type Output = Result<(SendStream, RecvStream), Error<OperationError>>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.project();
        this.fut.poll(cx).map_ok(|stream| this.storage.inflight(stream))
    }
}

fn gen_id() -> ByteString {
    const BASE: &[u8] = b"abcdefghijklmnopqrstuvwxyz234567";

    let mut id = BytesMut::with_capacity(16);
    for _ in 0..16 {
        id.put_u8(BASE[fastrand::usize(..BASE.len())]);
    }
    ByteString::try_from(id).unwrap()
}
