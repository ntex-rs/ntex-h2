use std::task::{Context, Poll};
use std::{borrow::Borrow, cell::RefCell, collections::VecDeque, fmt, future::poll_fn, pin::Pin, rc::Rc};

use ntex_bytes::Bytes;
use ntex_error::Error;
use ntex_http::HeaderMap;
use ntex_io::Waiter;
use ntex_service::{Ctx, Service};
use ntex_util::{HashMap, Stream as FutStream, future::Either, task::LocalWaker};

use crate::consts::MAX_QUEUED_INTERIM;
use crate::error::OperationError;
use crate::frame::{Reason, StreamId, WindowSize};
use crate::message::{Message, MessageKind};
use crate::{StreamData, StreamRef, stream::Stream};

#[derive(Clone, Default)]
pub(super) struct InflightStorage(Rc<InflightStorageInner>);

#[derive(Default)]
struct InflightStorageInner {
    inflight: RefCell<HashMap<StreamId, Inflight>>,
}

#[derive(Debug)]
pub(super) struct Inflight {
    _stream: Stream,
    response: Option<Either<Message, VecDeque<Message>>>,
    waker: LocalWaker,
    /// The final message is received, or the stream is reset locally.
    last: bool,
}

impl Inflight {
    fn pop(&mut self) -> Option<Message> {
        match self.response.take() {
            None => None,
            Some(Either::Left(msg)) => Some(msg),
            Some(Either::Right(mut msgs)) => {
                let msg = msgs.pop_front();
                if !msgs.is_empty() {
                    self.response = Some(Either::Right(msgs));
                }
                msg
            }
        }
    }

    fn push(&mut self, item: Message) {
        // the response is complete, a later failure only affects the send side
        if self.last {
            return;
        }
        self.last = matches!(
            item.kind(),
            MessageKind::Headers { eof: true, .. } | MessageKind::Eof(_) | MessageKind::Disconnect(_)
        );
        match self.response.take() {
            Some(Either::Left(msg)) => {
                let mut msgs = VecDeque::with_capacity(8);
                msgs.push_back(msg);
                msgs.push_back(item);
                self.response = Some(Either::Right(msgs));
            }
            Some(Either::Right(mut messages)) => {
                // only interim responses are queued before an interim response, and a
                // client may ignore them (RFC 9110 §15.2)
                if messages.len() >= MAX_QUEUED_INTERIM && item.is_interim() {
                    log::debug!(
                        "{}: too many unread interim responses on {:?}, dropping the oldest",
                        item.stream().tag(),
                        item.id()
                    );
                    messages.pop_front();
                }
                messages.push_back(item);
                self.response = Some(Either::Right(messages));
            }
            None => self.response = Some(Either::Left(item)),
        }
        self.waker.wake();
    }
}

#[derive(Debug)]
/// Sending half of a client-initiated HTTP/2 stream.
///
/// Dropping it before its send side is closed resets the stream with [`Reason::CANCEL`].
/// Sending can continue after the [`RecvStream`] is dropped only if the response is fully
/// received; dropping it earlier resets the whole stream with [`Reason::CANCEL`].
pub struct SendStream(StreamRef);

impl Drop for SendStream {
    fn drop(&mut self) {
        self.0.set_reset_on_drop(true);
        if !self.0.send_state().is_closed() {
            self.0.reset(Reason::CANCEL);

            if self.0.is_disconnect_on_drop() {
                self.0.0.con.disconnect_when_ready();
            }
        }
    }
}

impl SendStream {
    #[inline]
    /// Returns the stream identifier.
    pub fn id(&self) -> StreamId {
        self.0.id()
    }

    #[inline]
    /// Returns the tag of the transport's shared configuration.
    pub fn tag(&self) -> &'static str {
        self.0.tag()
    }

    #[inline]
    /// Returns the underlying stream reference.
    pub fn stream(&self) -> &StreamRef {
        &self.0
    }

    #[inline]
    /// Returns the currently available stream and connection send capacity.
    ///
    /// See [`StreamRef::available_send_capacity`](crate::StreamRef::available_send_capacity).
    pub fn available_send_capacity(&self) -> WindowSize {
        self.0.available_send_capacity()
    }

    #[inline]
    /// Waits until send capacity is available.
    ///
    /// Fails with [`OperationError::Closed`] if the
    /// send side is closed. Fails with
    /// [`StreamError::CapacityTimeout`](crate::StreamError::CapacityTimeout)
    /// and resets the stream if capacity is not available within the configured
    /// capacity timeout. See [`StreamRef::send_capacity`](crate::StreamRef::send_capacity).
    pub async fn send_capacity(&self) -> Result<WindowSize, Error<OperationError>> {
        self.0.send_capacity().await
    }

    #[inline]
    /// Sends payload bytes, waiting for flow-control capacity as needed.
    ///
    /// If `eof` is `true`, the last `DATA` frame ends the request. See
    /// [`StreamRef::send_pages`](crate::StreamRef::send_pages).
    pub fn send_payload<D>(
        &self,
        data: D,
        eof: bool,
    ) -> impl Future<Output = Result<(), Error<OperationError>>>
    where
        Bytes: From<D>,
    {
        self.0.send_payload(data, eof)
    }

    #[inline]
    /// Sends paged payload data, waiting for flow-control capacity as needed.
    ///
    /// See [`StreamRef::send_pages`](crate::StreamRef::send_pages).
    pub fn send_pages<D>(
        &self,
        data: D,
        eof: bool,
    ) -> impl Future<Output = Result<(), Error<OperationError>>>
    where
        StreamData: From<D>,
    {
        self.0.send_pages(data, eof)
    }

    #[inline]
    /// Sends trailers and closes the send side of the stream.
    ///
    /// See [`StreamRef::send_trailers`](crate::StreamRef::send_trailers).
    pub fn send_trailers<H>(&self, map: H) -> Result<(), Error<OperationError>>
    where
        H: Borrow<HeaderMap>,
    {
        self.0.send_trailers(map)
    }

    /// Resets the stream with the specified reason.
    ///
    /// Returns `true` if the stream state is updated and `RST_STREAM` is sent to the
    /// peer. If the response is not complete, the [`RecvStream`] then returns `None`
    /// without a final message.
    #[inline]
    pub fn reset(&self, reason: Reason) -> bool {
        self.0.reset(reason)
    }

    #[inline]
    /// Returns `true` if the stream is reset by either side, has failed, or
    /// the connection is closed.
    pub fn is_reset(&self) -> bool {
        self.0.is_reset()
    }

    #[inline]
    /// Returns a waiter that completes when the stream state changes.
    ///
    /// See [`StreamRef::on_reset`](crate::StreamRef::on_reset).
    pub fn on_reset(&self) -> Waiter<'_> {
        self.0.on_reset()
    }

    #[inline]
    /// Configures the connection to disconnect if the stream is dropped unfinished.
    ///
    /// Applies to both halves of the stream: dropping the [`SendStream`] before
    /// its send side is closed, or the [`RecvStream`] before the response is
    /// fully received, resets the stream and starts a graceful disconnect. The
    /// connection refuses new streams and closes after its other streams
    /// finish. Halves dropped after they finish do not disconnect it.
    pub fn disconnect_on_drop(&self) {
        self.0.disconnect_on_drop();
    }

    #[inline]
    /// Polls for available send capacity.
    ///
    /// Starts the capacity timeout while capacity is unavailable, see
    /// [`SendStream::send_capacity`]. A caller that stops polling before the
    /// poll returns `Ready` must call
    /// [`cancel_send_capacity`](Self::cancel_send_capacity), see
    /// [`StreamRef::poll_send_capacity`](crate::StreamRef::poll_send_capacity).
    pub fn poll_send_capacity(
        &self,
        cx: &Context<'_>,
    ) -> Poll<Result<WindowSize, Error<OperationError>>> {
        self.0.poll_send_capacity(cx)
    }

    #[inline]
    /// Stops waiting for send capacity.
    ///
    /// See [`StreamRef::cancel_send_capacity`](crate::StreamRef::cancel_send_capacity).
    pub fn cancel_send_capacity(&self) {
        self.0.cancel_send_capacity();
    }
}

#[derive(Debug)]
/// Receiving half of a client-initiated HTTP/2 stream.
///
/// Yields the response as [`Message`]s. Dropping it before the response is fully received
/// resets the stream with [`Reason::CANCEL`].
pub struct RecvStream(StreamRef, InflightStorage, Waiter<'static>);

impl RecvStream {
    #[inline]
    /// Returns the stream identifier.
    pub fn id(&self) -> StreamId {
        self.0.id()
    }

    #[inline]
    /// Returns the tag of the transport's shared configuration.
    pub fn tag(&self) -> &'static str {
        self.0.tag()
    }

    #[inline]
    /// Returns the underlying stream reference.
    pub fn stream(&self) -> &StreamRef {
        &self.0
    }

    #[inline]
    /// Configures the connection to disconnect if the stream is dropped unfinished.
    ///
    /// Applies to both halves of the stream: dropping the [`SendStream`] before
    /// its send side is closed, or the [`RecvStream`] before the response is
    /// fully received, resets the stream and starts a graceful disconnect. The
    /// connection refuses new streams and closes after its other streams
    /// finish. Halves dropped after they finish do not disconnect it.
    pub fn disconnect_on_drop(&self) {
        self.0.disconnect_on_drop();
    }

    /// Waits for the next message of the response.
    ///
    /// Returns `None` after the final message, or if the stream is reset locally.
    pub async fn recv(&self) -> Option<Message> {
        poll_fn(|cx| self.poll_recv(cx)).await
    }

    /// Checks if the stream is reset locally while the receive side is open, and marks the
    /// response as finished if so.
    fn local_close(&self, inflight: &mut Inflight) -> bool {
        inflight.last = self.0.recv_state().is_closed() && self.0.take_local_close().is_some();
        inflight.last
    }

    /// Polls for the next message of the response.
    ///
    /// Returns `None` after the final message, or if the stream is reset locally.
    pub fn poll_recv(&self, cx: &mut Context<'_>) -> Poll<Option<Message>> {
        if let Some(inflight) = self.1.0.inflight.borrow_mut().get_mut(&self.0.id()) {
            if let Some(msg) = inflight.pop() {
                Poll::Ready(Some(msg))
            } else if inflight.last || self.local_close(inflight) {
                Poll::Ready(None)
            } else {
                inflight.waker.register(cx.waker());
                // woken when the stream closes; only a local reset does not
                // publish the final message
                while self.2.poll_ready(cx).is_ready() {
                    if self.local_close(inflight) {
                        return Poll::Ready(None);
                    }
                    // a closed io keeps the waiter ready
                    if self.0.recv_state().is_closed() || self.0.0.con.io().is_closed() {
                        break;
                    }
                }
                Poll::Pending
            }
        } else {
            log::warn!("{}: Stream does not exists, {:?}", self.0.tag(), self.0.id());
            Poll::Ready(None)
        }
    }
}

impl Drop for RecvStream {
    fn drop(&mut self) {
        if !self.0.recv_state().is_closed() {
            self.0.reset(Reason::CANCEL);

            if self.0.is_disconnect_on_drop() {
                self.0.0.con.disconnect_when_ready();
            }
        }
        self.1.0.inflight.borrow_mut().remove(&self.0.id());
    }
}

impl FutStream for RecvStream {
    type Item = Message;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.poll_recv(cx)
    }
}

pub(super) struct HandleService(InflightStorage);

impl HandleService {
    pub(super) fn new(storage: InflightStorage) -> Self {
        Self(storage)
    }
}

impl Service<(), Message> for HandleService {
    type Res = ();
    type Error = ();

    fn call(&self, msg: Message, _: Ctx<'_, Self, ()>) -> impl Future<Output = Result<(), ()>> {
        let id = msg.id();
        if let Some(inflight) = self.0.0.inflight.borrow_mut().get_mut(&id) {
            inflight.push(msg);
        } else if !matches!(msg.kind(), MessageKind::Disconnect(_)) {
            log::error!(
                "{}: Received message for unknown stream, {msg:?}",
                msg.stream().tag(),
            );
        }
        std::future::ready(Ok(()))
    }
}

impl InflightStorage {
    pub(super) fn inflight(&self, stream: Stream) -> (SendStream, RecvStream) {
        let id = stream.id();
        // the send half resets the stream on drop
        stream.set_reset_on_drop(false);
        let snd = SendStream(stream.clone());
        let rcv = RecvStream(stream.clone(), self.clone(), stream.on_reset().into_static());
        let inflight = Inflight {
            _stream: stream,
            response: None,
            waker: LocalWaker::default(),
            last: false,
        };
        self.0.inflight.borrow_mut().insert(id, inflight);
        (snd, rcv)
    }
}

impl fmt::Debug for InflightStorage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("InflightStorage")
            .field("inflight", &self.0.inflight)
            .finish()
    }
}
