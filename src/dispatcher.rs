use std::task::{Context, Poll, ready};
use std::{cell::Cell, future, future::Future, pin::Pin, pin::pin, rc::Rc};

use ntex_dispatcher::{DispatchItem, Dispatcher as IoDispatcher, Reason as DispReason};
use ntex_error::Error;
use ntex_io::{CloseReason, IoBoxed};
use ntex_service::pipeline::Pipeline;
use ntex_service::{Ctx, Service};
use ntex_util::{HashMap, future::BoxFuture, future::Either, future::join, spawn};

use crate::connection::{Connection, EitherError, RecvHalfConnection};
use crate::control::{Control, ControlAck, Reason as DisconnectReason};
use crate::error::{ConnectionError, OperationError, StreamError};
use crate::frame::{Frame, GoAway, Ping, Reason, Reset, Settings, StreamId};
use crate::message::Message;
use crate::{codec::Codec, consts, stream::StreamRef};

type CallResult<Err> = Result<Option<Frame>, Err>;
type ReadyOrBoxed<'a, Err> = Either<future::Ready<CallResult<Err>>, BoxFuture<'a, CallResult<Err>>>;

fn boxed<'a, T>(fut: impl Future<Output = T> + 'a) -> BoxFuture<'a, T> {
    Box::pin(fut)
}

/// Creates the I/O dispatcher of a connection, for both client and server.
///
/// It keeps reading during write backpressure (RFC 9113 §5.2.2). Otherwise two
/// endpoints that send to each other can both stop reading, and neither output
/// drains. Payload senders wait for the end of backpressure, so mostly headers
/// and replies to received frames add output. The dispatcher stops reading once
/// they add as much as the backpressure watermark.
///
/// The connection timer reports only a peer that is gone, so its timeouts also stop
/// the dispatcher while handlers run.
///
/// Reading pauses at `ServiceConfig::max_inflight_calls()`. Calls are tracked with
/// `Connection::track_call()`, so the connection timer knows about the pause.
pub(crate) fn io_dispatcher<Err: 'static, PErr: 'static>(
    io: IoBoxed,
    codec: Codec,
    disp: Dispatcher<Err, PErr>,
) -> IoDispatcher<Codec, Err> {
    let extra = io.cfg().write_backpressure().max(consts::MIN_BACKPRESSURE_OUTPUT);
    let max_inflight = disp.inner.connection.config().max_inflight_calls();
    IoDispatcher::new(io, codec, Pipeline::new((), disp))
        .read_during_backpressure(extra)
        .stop_on_notify_timeout()
        .max_inflight(max_inflight)
}

/// HTTP/2 connection dispatcher service, for both client and server.
pub(crate) struct Dispatcher<Err, PErr> {
    inner: Rc<Inner<Err, PErr>>,
    connection: RecvHalfConnection,
}

struct Inner<Err, PErr> {
    publish: Pipeline<Message, (), PErr>,
    /// Without control service, control events get default responses.
    control: Option<Pipeline<Control<PErr>, ControlAck, Err>>,
    connection: Connection,
    disconnected: Cell<bool>,
    /// A service failed; the connection is released and closed.
    failed: Cell<bool>,
}

impl<Err: 'static, PErr: 'static> Dispatcher<Err, PErr> {
    pub(crate) fn new(
        connection: Connection,
        publish: Pipeline<Message, (), PErr>,
        control: Option<Pipeline<Control<PErr>, ControlAck, Err>>,
    ) -> Self {
        Dispatcher {
            connection: connection.recv_half(),
            inner: Rc::new(Inner {
                publish,
                connection,
                control,
                disconnected: Cell::new(false),
                failed: Cell::new(false),
            }),
        }
    }

    fn handle_message(
        &self,
        result: Result<Option<(StreamRef, Message)>, EitherError>,
    ) -> Either<impl Future<Output = CallResult<Err>>, ReadyOrBoxed<'_, Err>> {
        match result {
            Ok(Some((stream, msg))) => Either::Left(publish(msg, stream, &self.inner)),
            Ok(None) => Either::Right(Either::Left(future::ready(Ok(None)))),
            Err(err) => Either::Right(Either::Right(boxed(self.handle_error(err)))),
        }
    }

    async fn handle_error(&self, err: EitherError) -> CallResult<Err> {
        match err {
            Either::Left(err) => {
                log::error!(
                    "{}: Connection failed during message handling: {err:?}",
                    self.connection.tag()
                );
                let streams = self.connection.proto_error(&err);
                self.handle_connection_error(streams, &err.clone().map(OperationError::from));
                control(
                    Control::proto_error(err, self.connection.last_stream_id()),
                    &self.inner,
                )
                .await
            }
            Either::Right(err) => {
                let (stream, kind) = err.into_inner();

                if matches!(&*kind, StreamError::Reset(_)) {
                    // a received RST_STREAM must not be answered with
                    // another RST_STREAM (RFC 9113 §5.4.2)
                    stream.set_failed_stream(kind.clone().map(OperationError::from));
                } else {
                    log::error!(
                        "{}: Failed to handle frame, err: {kind:?} stream: {stream:?}",
                        stream.tag(),
                    );
                    // the stream is still tracked, so a side is open and
                    // `RST_STREAM` is always sent
                    stream.reset_silent(kind.reason());
                }
                publish(Message::error(kind, &stream), stream, &self.inner).await
            }
        }
    }

    async fn codec_error(&self, err: ConnectionError) -> Result<Option<Frame>, Err> {
        let err = Error::new(err, self.connection.service());
        let streams = self.connection.proto_error(&err);
        self.handle_connection_error(streams, &err.clone().map(OperationError::from));
        control(
            Control::proto_error(err, self.connection.last_stream_id()),
            &self.inner,
        )
        .await
    }

    fn handle_connection_error(
        &self,
        streams: HashMap<StreamId, StreamRef>,
        err: &Error<OperationError>,
    ) {
        // notifications are independent; a stalled handler must not delay or
        // retain the remaining streams
        for stream in streams.into_values() {
            let call = self
                .inner
                .publish
                .call_static(Message::disconnect(err.clone(), stream));
            spawn(async move {
                let _ = call.await;
            });
        }
    }

    /// Fails the open streams, sends `GOAWAY` and closes the connection
    /// once a service fails.
    ///
    /// The dispatcher delivers no further items, so stream notifications are
    /// spawned and do not block the shutdown.
    fn service_failed(&self) {
        if self.inner.failed.replace(true) {
            return;
        }
        let streams = self.connection.disconnect();
        self.handle_connection_error(
            streams,
            &Error::new(OperationError::Disconnected, self.connection.service()),
        );
        self.inner.connection.encode(
            GoAway::new(Reason::INTERNAL_ERROR)
                .set_last_stream_id(self.inner.connection.last_stream_id()),
        );
        self.inner.connection.close();
    }

    async fn settings(&self, settings: Settings) -> CallResult<Err> {
        match self.connection.recv_settings(settings) {
            Err(Either::Left(err)) => {
                let streams = self.connection.proto_error(&err);
                self.handle_connection_error(streams, &err.clone().map(OperationError::from));
                control(
                    Control::proto_error(err, self.connection.last_stream_id()),
                    &self.inner,
                )
                .await
            }
            Err(Either::Right(errs)) => {
                // stream receive windows overflowed when the local initial
                // window size took effect
                for err in errs {
                    let (stream, kind) = err.into_inner();
                    stream.set_failed_stream(kind.clone().map(OperationError::from));

                    self.connection.encode(Reset::new(stream.id(), kind.reason()));
                    let _ = publish(Message::error(kind, &stream), stream, &self.inner).await;
                }
                Ok(None)
            }
            Ok(()) => Ok(None),
        }
    }

    async fn go_away(&self, frm: GoAway) -> CallResult<Err> {
        log::trace!("{}: Processing GoAway: {:#?}", self.connection.tag(), frm);
        let _call = self.inner.connection.track_call();
        // without open streams `recv_go_away()` closes the connection
        self.inner.connection.io().set_close_reason(CloseReason::PeerGone);
        let reason = frm.reason();
        let streams = self
            .connection
            .recv_go_away(reason, frm.last_stream_id(), frm.data());
        self.handle_connection_error(
            streams,
            &Error::new(ConnectionError::GoAway(reason), self.connection.service()),
        );
        // remaining streams complete; the connection closes when they are done
        go_away(Control::go_away(frm), &self.inner).await
    }

    async fn stop(&self, reason: DispReason<Codec>) -> CallResult<Err> {
        match reason {
            DispReason::Encoder(err) => self.codec_error(err.into()).await,
            DispReason::Decoder(err) => self.codec_error(err.into()).await,
            DispReason::KeepAlive if self.connection.is_settings_timeout() => {
                log::warn!(
                    "{}: did not receive settings ack in time, closing connection",
                    self.connection.tag(),
                );
                let streams = self.connection.settings_timeout();
                let err: Error<ConnectionError> =
                    Error::new(ConnectionError::SettingsTimeout, self.connection.service());
                self.handle_connection_error(streams, &err.clone().map(OperationError::from));
                control(
                    Control::proto_error(err, self.connection.last_stream_id()),
                    &self.inner,
                )
                .await
            }
            DispReason::KeepAlive => {
                log::warn!(
                    "{}: did not receive pong response in time, closing connection",
                    self.connection.tag(),
                );
                let streams = self.connection.ping_timeout();
                let err: Error<ConnectionError> =
                    Error::new(ConnectionError::KeepaliveTimeout, self.connection.service());
                self.handle_connection_error(streams, &err.clone().map(OperationError::from));
                control(
                    Control::proto_error(err, self.connection.last_stream_id()),
                    &self.inner,
                )
                .await
            }
            DispReason::ReadTimeout => {
                log::warn!(
                    "{}: did not receive complete frame in time, closing connection",
                    self.connection.tag(),
                );
                let streams = self.connection.read_timeout();
                let err: Error<ConnectionError> =
                    Error::new(ConnectionError::ReadTimeout, self.connection.service());
                self.handle_connection_error(streams, &err.clone().map(OperationError::from));
                control(
                    Control::proto_error(err, self.connection.last_stream_id()),
                    &self.inner,
                )
                .await
            }
            DispReason::WriteTimeout => {
                log::warn!(
                    "{}: did not send write buffer in time, closing connection",
                    self.connection.tag(),
                );
                let streams = self.connection.write_timeout();
                let err: Error<ConnectionError> =
                    Error::new(ConnectionError::WriteTimeout, self.connection.service());
                self.handle_connection_error(streams, &err.clone().map(OperationError::from));
                control(
                    Control::proto_error(err, self.connection.last_stream_id()),
                    &self.inner,
                )
                .await
            }
            DispReason::Io(err) => {
                let streams = self.connection.disconnect();
                self.handle_connection_error(
                    streams,
                    &Error::new(OperationError::Disconnected, self.connection.service()),
                );
                control(Control::peer_gone(err), &self.inner).await
            }
            DispReason::Service => {
                self.service_failed();
                Ok(None)
            }
        }
    }
}

impl<Err, PErr> Service<(), DispatchItem<Codec>> for Dispatcher<Err, PErr>
where
    Err: 'static,
    PErr: 'static,
{
    type Res = Option<Frame>;
    type Error = Err;

    // `bind` is not forwarded on purpose, so readiness is checked only when the
    // connection starts. Otherwise a publish service at its in-flight limit stops
    // reading, and a handler that waits for `WINDOW_UPDATE` keeps its slot until the
    // capacity timeout (RFC 9113 §5.2.2). Publish calls wait for readiness themselves.
    #[inline]
    async fn ready(&self, _: Ctx<'_, Self, ()>) -> Result<(), Self::Error> {
        let mut ready = pin!(async {
            if let Some(ctl) = &self.inner.control {
                join(self.inner.publish.ready(), ctl.ready()).await
            } else {
                (self.inner.publish.ready().await, Ok(()))
            }
        });
        let mut pause = None;
        let (res1, res2) = future::poll_fn(|cx| {
            let result = ready.as_mut().poll(cx);
            if result.is_pending() && pause.is_none() {
                pause = Some(self.inner.connection.pause_read());
            }
            result
        })
        .await;
        drop(pause);

        match (res1, res2) {
            // the control service failed, so connection events cannot be
            // handled. The dispatcher stop item waits for readiness, so it is
            // not delivered while the failure persists.
            (_, Err(e)) => {
                self.service_failed();
                Err(e)
            }
            // the publish service failed, so streams cannot be processed. The
            // control service decides on the `GOAWAY` frame, then the
            // connection is closed.
            (Err(e), Ok(())) => {
                self.connection.disconnect();
                control(
                    Control::error(e, self.inner.connection.last_stream_id()),
                    &self.inner,
                )
                .await
                .map(|_| ())
            }
            (Ok(()), Ok(())) => Ok(()),
        }
    }

    async fn shutdown(&self, _: Ctx<'_, Self, ()>) {
        self.inner.publish.shutdown().await;
        if let Some(ctl) = &self.inner.control {
            ctl.shutdown().await;
        }
        self.connection.disconnect();
    }

    #[allow(clippy::used_underscore_binding)]
    fn call(
        &self,
        req: DispatchItem<Codec>,
        _: Ctx<'_, Self, ()>,
    ) -> impl Future<Output = Result<Self::Res, Self::Error>> {
        #[cfg(feature = "trace")]
        log::debug!("{}: Handle h2 message: {req:?}", self.connection.tag());

        let frame = match req {
            DispatchItem::Item(frame) => frame,
            DispatchItem::Stop(reason) => {
                return Either::Right(Either::Right(boxed(self.stop(reason))));
            }
            DispatchItem::Control(_) => return Either::Right(Either::Left(future::ready(Ok(None)))),
        };
        // frames that are already buffered have no effect once the connection failed
        if self.connection.is_failed() {
            return Either::Right(Either::Left(future::ready(Ok(None))));
        }
        if let Err(err) = self.connection.frame_received(&frame) {
            return self.handle_message(Err(Either::Left(err)));
        }
        match frame {
            Frame::Headers(hdrs) => self.handle_message(self.connection.recv_headers(hdrs)),
            Frame::Data(data) => self.handle_message(self.connection.recv_data(data)),
            Frame::Settings(settings) => Either::Right(Either::Right(boxed(self.settings(settings)))),
            Frame::WindowUpdate(update) => {
                self.handle_message(self.connection.recv_window_update(update).map(|()| None))
            }
            Frame::Reset(reset) => {
                self.handle_message(self.connection.recv_rst_stream(reset).map(|()| None))
            }
            Frame::Ping(ping) => {
                #[cfg(feature = "trace")]
                log::trace!("{}: Processing PING: {:#?}", self.connection.tag(), ping);
                if ping.is_ack() {
                    self.connection.recv_pong(&ping);
                    Either::Right(Either::Left(future::ready(Ok(None))))
                } else {
                    Either::Right(Either::Left(future::ready(Ok(Some(
                        Ping::pong(ping.into_payload()).into(),
                    )))))
                }
            }
            Frame::GoAway(frm) => Either::Right(Either::Right(boxed(self.go_away(frm)))),
            Frame::Invalid(frm) => self.handle_message(self.connection.recv_invalid_frame(frm)),
            Frame::Priority(_prio) => {
                #[cfg(feature = "trace")]
                log::debug!(
                    "{}: PRIORITY frame is not supported: {_prio:#?}",
                    self.connection.tag(),
                );
                Either::Right(Either::Left(future::ready(Ok(None))))
            }
        }
    }
}

fn publish<Err, PErr>(
    msg: Message,
    stream: StreamRef,
    inner: &Inner<Err, PErr>,
) -> impl Future<Output = CallResult<Err>>
where
    Err: 'static,
    PErr: 'static,
{
    // only peer-initiated streams are watched for resets; a failed stream
    // is not, so its final message is always published
    let watch_reset = stream.is_remote() && !stream.has_error();
    // created eagerly so the future does not retain `msg`
    let call = inner.publish.call(msg);
    publish_inner(call, stream, inner, watch_reset)
}

async fn publish_inner<Err, PErr, F>(
    call: F,
    stream: StreamRef,
    inner: &Inner<Err, PErr>,
    watch_reset: bool,
) -> CallResult<Err>
where
    Err: 'static,
    PErr: 'static,
    F: Future<Output = Result<(), PErr>>,
{
    let _call = inner.connection.track_call();
    let result = if watch_reset {
        // a reset or a closed connection wakes all publish calls of the stream
        let waiter = stream.on_reset();
        let mut pinned = std::pin::pin!(call);
        let mut first = true;
        let result = future::poll_fn(|cx| {
            if first {
                first = false;
                if let Poll::Ready(result) = pinned.as_mut().poll(cx) {
                    return Poll::Ready(Some(result));
                }

                // the waiter registers only now; check for a reset or I/O close
                // during the first poll
                let _ = waiter.poll_ready(cx);
                return if stream.is_reset() {
                    Poll::Ready(None)
                } else {
                    Poll::Pending
                };
            }

            // stop the call once the stream is reset or the connection is
            // closed; the request body can outlive the response. A closed io
            // keeps the waiter ready without registering, because the
            // dispatcher fails the stream later and wakes nothing.
            while waiter.poll_ready(cx).is_ready() {
                if stream.is_reset() {
                    log::trace!("{}: Stream is closed {:?}", stream.tag(), stream.id());
                    return Poll::Ready(None);
                }
            }
            pinned.as_mut().poll(cx).map(Some)
        })
        .await;

        // a stream reset by the local side gets the final message once the
        // publish call is dropped or completed
        match result {
            Some(Err(e)) => Err(e),
            _ => match stream.take_local_close() {
                Some(err) => inner.publish.call(Message::error(err, &stream)).await,
                None => Ok(()),
            },
        }
    } else {
        call.await
    };

    match result {
        Ok(()) => Ok(None),
        Err(e) => control(Control::error(e, inner.connection.last_stream_id()), inner).await,
    }
}

impl<Err, PErr> Inner<Err, PErr> {
    fn can_disconnect(&self) -> bool {
        if self.disconnected.get() {
            false
        } else {
            self.disconnected.set(true);
            true
        }
    }
}

fn control<Err, PErr>(
    pkt: Control<PErr>,
    inner: &Inner<Err, PErr>,
) -> impl Future<Output = CallResult<Err>>
where
    Err: 'static,
    PErr: 'static,
{
    match &pkt {
        Control::Disconnect(DisconnectReason::ProtocolError(_)) => {
            inner.connection.io().set_close_reason(CloseReason::Decoder);
        }
        Control::Disconnect(DisconnectReason::Error(_)) => {
            inner.connection.io().set_close_reason(CloseReason::Service);
        }
        _ => (),
    }
    // buffered requests are handled until the connection is closed
    inner.connection.refuse_new_streams();

    let fut = if inner.can_disconnect()
        && let Some(ctl) = &inner.control
    {
        Some(ctl.call(pkt))
    } else {
        // the control service is already notified (graceful `GOAWAY`) or it
        // is not set; use the default response
        default_ack(pkt, inner);
        inner.connection.close();
        None
    };
    CallControl {
        fut,
        inner,
        close: true,
    }
}

fn go_away<Err, PErr>(
    pkt: Control<PErr>,
    inner: &Inner<Err, PErr>,
) -> impl Future<Output = CallResult<Err>>
where
    Err: 'static,
    PErr: 'static,
{
    let fut = if !inner.can_disconnect() {
        None
    } else if let Some(ctl) = &inner.control {
        Some(ctl.call(pkt))
    } else {
        default_ack(pkt, inner);
        None
    };
    CallControl {
        fut,
        inner,
        close: false,
    }
}

/// Sends the default response for a control event that is not passed to the control service.
fn default_ack<Err, PErr>(pkt: Control<PErr>, inner: &Inner<Err, PErr>) {
    if inner.control.is_none() {
        log::trace!(
            "{}: Control service is not set, use default response",
            inner.connection.tag()
        );
    }
    if let Some(frm) = pkt.ack().frame {
        inner.connection.encode(frm);
    }
}

pin_project_lite::pin_project! {
    /// Control service call, resolves to `Ok(None)` without a call.
    struct CallControl<'a, F, Err, PErr> {
        #[pin]
        fut: Option<F>,
        inner: &'a Inner<Err, PErr>,
        close: bool,
    }
}

impl<F, Err, PErr> Future for CallControl<'_, F, Err, PErr>
where
    F: Future<Output = Result<ControlAck, Err>>,
{
    type Output = CallResult<Err>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.project();
        let Some(fut) = this.fut.as_pin_mut() else {
            return Poll::Ready(Ok(None));
        };
        let inner = *this.inner;

        Poll::Ready(match ready!(fut.poll(cx)) {
            Ok(res) => {
                if let Some(frm) = res.frame {
                    inner.connection.encode(frm);
                }
                if *this.close {
                    inner.connection.close();
                }
                Ok(None)
            }
            Err(err) => {
                // control service errors cannot be handled; close the connection
                inner.connection.encode(
                    GoAway::new(Reason::INTERNAL_ERROR)
                        .set_last_stream_id(inner.connection.last_stream_id()),
                );
                inner.connection.close();
                Err(err)
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use std::{
        future::{Future, poll_fn},
        sync::{Arc, atomic::AtomicUsize, atomic::Ordering},
        task::{Context, Wake, Waker},
    };

    use ntex_bytes::{BytePages, Bytes};
    use ntex_codec::Encoder;
    use ntex_http::{HeaderMap, Method, StatusCode};
    use ntex_io::{Handle, Io, IoContext, IoStream};
    use ntex_service::cfg::SharedCfg;
    use ntex_util::{channel::pool, task::LocalWaker, time::Seconds};

    use super::*;
    use crate::{MessageKind, ServiceConfig, StreamEof, frame};

    #[derive(Default)]
    struct WakeCount(AtomicUsize);

    impl Wake for WakeCount {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }

    struct DropCount(Rc<Cell<usize>>);

    impl Drop for DropCount {
        fn drop(&mut self) {
            self.0.set(self.0.get() + 1);
        }
    }

    struct Transport(Rc<Cell<Option<IoContext>>>);

    impl IoStream for Transport {
        fn start(self, ctx: IoContext) -> Box<dyn Handle> {
            self.0.set(Some(ctx));
            Box::new(self)
        }
    }

    impl Handle for Transport {}

    fn setup(publish: Pipeline<Message, (), ()>) -> (Inner<(), ()>, Io, IoContext) {
        let cfg = SharedCfg::new("SRV")
            .add(
                ServiceConfig::new()
                    .set_ping_timeout(Seconds::ZERO)
                    .set_settings_timeout(Seconds::ZERO),
            )
            .build();
        let ctx = Rc::new(Cell::new(None));
        let io = Io::new(Transport(ctx.clone()), cfg.clone());
        let connection = Connection::new(
            true,
            io.get_ref(),
            Codec::default(),
            cfg.get(),
            false,
            false,
            pool::new(),
        );
        let inner = Inner {
            publish,
            control: Some(Pipeline::new((), async |msg: Control<()>| Ok::<_, ()>(msg.ack()))),
            connection,
            disconnected: Cell::new(false),
            failed: Cell::new(false),
        };
        (inner, io, ctx.take().unwrap())
    }

    fn request(inner: &Inner<(), ()>, eof: bool) -> (StreamRef, Message) {
        request_id(inner, 1, eof)
    }

    fn request_id(inner: &Inner<(), ()>, id: u32, eof: bool) -> (StreamRef, Message) {
        inner
            .connection
            .recv_half()
            .recv_headers(frame::Headers::new(
                StreamId::from(id),
                frame::PseudoHeaders {
                    method: Some(Method::POST),
                    scheme: Some("http".into()),
                    path: Some("/".into()),
                    ..Default::default()
                },
                HeaderMap::new(),
                eof,
            ))
            .unwrap()
            .unwrap()
    }

    /// STATEMENT: An immediately completed response does not register a reset waiter or
    /// wake its own publish task.
    ///
    /// HOW:
    /// - Receive an end-of-stream request and use a handler that immediately completes
    ///   the response.
    /// - Poll publication once with a counting waker and assert it completes without
    ///   waking that task.
    #[ntex::test]
    async fn publish_ready_does_not_wake_itself() {
        let (inner, _io, _ctx) = setup(Pipeline::new((), async |msg: Message| {
            msg.stream
                .send_response(StatusCode::OK, HeaderMap::new(), true)
                .unwrap();
            Ok(())
        }));
        inner.publish.ready().await.unwrap();
        let (stream, msg) = request(&inner, true);
        let wakes = Arc::new(WakeCount::default());
        let waker = Waker::from(wakes.clone());
        let mut fut = std::pin::pin!(publish(msg, stream, &inner));

        assert!(matches!(
            fut.as_mut().poll(&mut Context::from_waker(&waker)),
            Poll::Ready(Ok(None))
        ));
        assert_eq!(wakes.0.load(Ordering::Relaxed), 0);
    }

    /// STATEMENT: A reset during the first handler poll cancels a pending call without
    /// losing the final local error, while a ready handler error retains precedence.
    ///
    /// HOW:
    /// - Reset an open request inside its handler and return `Pending`, `Ok`, or `Err`.
    /// - Poll publication once and assert it completes and drops the original handler.
    /// - Verify the pending and successful cases publish one `LocalReset` message,
    ///   whereas the error case notifies only the control service.
    #[ntex::test]
    async fn publish_reset_during_first_poll() {
        for result in [Poll::Pending, Poll::Ready(Ok(())), Poll::Ready(Err(()))] {
            let dropped = Rc::new(Cell::new(0));
            let errors = Rc::new(Cell::new(0));
            let controls = Rc::new(Cell::new(0));
            let dropped2 = dropped.clone();
            let errors2 = errors.clone();
            let controls2 = controls.clone();
            let (mut inner, _io, _ctx) =
                setup(Pipeline::new((), async move |msg: Message| match msg.kind {
                    MessageKind::Headers { .. } => {
                        let _guard = DropCount(dropped2.clone());
                        assert!(msg.stream.reset(Reason::CANCEL));
                        poll_fn(|_| result).await
                    }
                    MessageKind::Eof(StreamEof::Error(err)) => {
                        assert!(matches!(*err, StreamError::LocalReset(Reason::CANCEL)));
                        errors2.set(errors2.get() + 1);
                        Ok(())
                    }
                    _ => panic!("unexpected message"),
                }));
            inner.control = Some(Pipeline::new((), async move |msg: Control<()>| {
                assert!(matches!(
                    msg,
                    Control::Disconnect(crate::control::Reason::Error(_))
                ));
                controls2.set(controls2.get() + 1);
                Ok::<_, ()>(msg.ack())
            }));
            inner.publish.ready().await.unwrap();
            inner.control.as_ref().unwrap().ready().await.unwrap();
            let (stream, msg) = request(&inner, false);
            let mut fut = std::pin::pin!(publish(msg, stream, &inner));

            assert!(matches!(
                fut.as_mut().poll(&mut Context::from_waker(Waker::noop())),
                Poll::Ready(Ok(None))
            ));
            assert_eq!(dropped.get(), 1);
            let failed = matches!(result, Poll::Ready(Err(())));
            assert_eq!(errors.get(), usize::from(!failed));
            assert_eq!(controls.get(), usize::from(failed));
        }
    }

    /// STATEMENT: A pending publish call registers for later resets without being polled
    /// twice initially, and normal request EOF does not cancel it.
    ///
    /// HOW:
    /// - Poll a permanently pending handler once and assert its poll count is one.
    /// - Deliver request EOF, observe a wake, and poll again without dropping the handler.
    /// - Reset the stream, observe another wake, and assert publication completes without
    ///   polling the handler again and drops its guard.
    #[ntex::test]
    async fn publish_pending_waits_for_reset() {
        let polls = Rc::new(Cell::new(0));
        let dropped = Rc::new(Cell::new(0));
        let polls2 = polls.clone();
        let dropped2 = dropped.clone();
        let (inner, _io, _ctx) = setup(Pipeline::new((), async move |_: Message| {
            let _guard = DropCount(dropped2.clone());
            poll_fn(|_| {
                polls2.set(polls2.get() + 1);
                Poll::<Result<(), ()>>::Pending
            })
            .await
        }));
        inner.publish.ready().await.unwrap();
        let (stream, msg) = request(&inner, false);
        let wakes = Arc::new(WakeCount::default());
        let waker = Waker::from(wakes.clone());
        let mut cx = Context::from_waker(&waker);
        let mut fut = std::pin::pin!(publish(msg, stream.clone(), &inner));

        assert!(fut.as_mut().poll(&mut cx).is_pending());
        assert_eq!(polls.get(), 1);
        let mut data = frame::Data::new(stream.id(), Bytes::new());
        data.set_end_stream();
        inner.connection.recv_half().recv_data(data).unwrap();
        assert!(wakes.0.swap(0, Ordering::Relaxed) > 0);
        assert!(fut.as_mut().poll(&mut cx).is_pending());
        assert_eq!(polls.get(), 2);
        assert_eq!(dropped.get(), 0);

        assert!(stream.reset(Reason::CANCEL));
        assert!(wakes.0.load(Ordering::Relaxed) > 0);
        assert!(matches!(fut.as_mut().poll(&mut cx), Poll::Ready(Ok(None))));
        assert_eq!(polls.get(), 2);
        assert_eq!(dropped.get(), 1);
    }

    /// STATEMENT: Closing I/O during the first handler poll cancels the pending call
    /// even though the stream is already removed from the connection and not failed.
    ///
    /// HOW:
    /// - Complete a response, report its transport as stopped, and leave the handler pending.
    /// - Poll publication once and assert it completes and drops the handler.
    #[ntex::test]
    async fn publish_io_closed_during_first_poll() {
        let dropped = Rc::new(Cell::new(0));
        let dropped2 = dropped.clone();
        let transport = Rc::new(Cell::new(None::<IoContext>));
        let transport2 = transport.clone();
        let (inner, _io, ctx) = setup(Pipeline::new((), async move |msg: Message| {
            let _guard = DropCount(dropped2.clone());
            msg.stream
                .send_response(StatusCode::OK, HeaderMap::new(), true)
                .unwrap();
            transport2.take().unwrap().stopped(None);
            future::pending::<Result<(), ()>>().await
        }));
        transport.set(Some(ctx));
        inner.publish.ready().await.unwrap();
        let (stream, msg) = request(&inner, true);
        let mut fut = std::pin::pin!(publish(msg, stream, &inner));

        assert!(matches!(
            fut.as_mut().poll(&mut Context::from_waker(Waker::noop())),
            Poll::Ready(Ok(None))
        ));
        assert_eq!(dropped.get(), 1);
    }

    /// STATEMENT: Closing I/O after the first handler poll cancels the pending call
    /// without waiting for the dispatcher to fail the stream, which wakes nothing.
    ///
    /// HOW:
    /// - Leave the handler of an open request pending and poll publication once.
    /// - Report the transport as stopped and assert the publish task is woken while
    ///   the stream is not failed.
    /// - Poll again and assert publication completes and drops the handler.
    #[ntex::test]
    async fn publish_io_closed_after_first_poll() {
        let dropped = Rc::new(Cell::new(0));
        let dropped2 = dropped.clone();
        let (inner, _io, ctx) = setup(Pipeline::new((), async move |_: Message| {
            let _guard = DropCount(dropped2.clone());
            future::pending::<Result<(), ()>>().await
        }));
        inner.publish.ready().await.unwrap();
        let (stream, msg) = request(&inner, false);
        let wakes = Arc::new(WakeCount::default());
        let waker = Waker::from(wakes.clone());
        let mut cx = Context::from_waker(&waker);
        let mut fut = std::pin::pin!(publish(msg, stream.clone(), &inner));

        assert!(fut.as_mut().poll(&mut cx).is_pending());
        ctx.stopped(None);
        assert!(wakes.0.load(Ordering::Relaxed) > 0);
        assert!(!stream.has_error());
        assert!(matches!(fut.as_mut().poll(&mut cx), Poll::Ready(Ok(None))));
        assert_eq!(dropped.get(), 1);
    }

    /// STATEMENT: Connection-failure notifications are delivered independently, so a
    /// stalled handler neither delays nor retains the other streams.
    ///
    /// HOW:
    /// - Open three streams and use a handler that never completes the first
    ///   `Disconnect` message but completes every later one. The stalled handler
    ///   parks on a waker kept by the test, so the runtime does not cancel its
    ///   task as unwakeable.
    /// - Fail the connection through `handle_connection_error` and yield.
    /// - Assert all three notifications were delivered, the two non-stalled
    ///   handlers completed and dropped their `StreamRef`, and the stalled
    ///   handler still holds its `StreamRef`.
    #[ntex::test]
    async fn connection_error_notifies_streams_concurrently() {
        let delivered = Rc::new(Cell::new(0));
        let completed = Rc::new(Cell::new(0));
        let stalled = Rc::new(LocalWaker::new());
        let delivered2 = delivered.clone();
        let completed2 = completed.clone();
        let stalled2 = stalled.clone();
        let (inner, _io, _ctx) = setup(Pipeline::new((), async move |msg: Message| {
            assert!(matches!(msg.kind, MessageKind::Disconnect(_)));
            delivered2.set(delivered2.get() + 1);
            if delivered2.get() == 1 {
                poll_fn(|cx| {
                    stalled2.register(cx.waker());
                    Poll::<()>::Pending
                })
                .await;
            }
            drop(msg);
            completed2.set(completed2.get() + 1);
            Ok(())
        }));
        let streams = [1, 3, 5].map(|id| Rc::downgrade(&request_id(&inner, id, false).0.0));
        let disp = Dispatcher {
            connection: inner.connection.recv_half(),
            inner: Rc::new(inner),
        };
        let open = disp.connection.disconnect();
        assert_eq!(open.len(), 3);
        disp.handle_connection_error(
            open,
            &Error::new(OperationError::Disconnected, disp.connection.service()),
        );
        ntex_util::time::sleep(ntex_util::time::Millis(50)).await;

        assert_eq!(delivered.get(), 3);
        assert_eq!(completed.get(), 2);
        assert_eq!(streams.iter().filter(|s| s.upgrade().is_none()).count(), 2);
    }

    /// STATEMENT: Without a control service, a peer `GOAWAY` keeps the connection open,
    /// later disconnect events close it, and an application error is answered with
    /// `GOAWAY(INTERNAL_ERROR)`.
    ///
    /// HOW:
    /// - Remove the control service and discard the initial connection output.
    /// - Process a peer `GOAWAY`, assert nothing is written and the I/O stays active.
    /// - Process a peer-gone event, assert nothing is written and the I/O is closed.
    /// - On a new connection, process an application error for stream 3 and assert the
    ///   written bytes equal an encoded `GOAWAY(INTERNAL_ERROR)` with last stream 3 and the
    ///   I/O is closed.
    #[ntex::test]
    async fn no_control_service_default_responses() {
        let publish = || Pipeline::new((), async |_: Message| Ok::<_, ()>(()));

        let (mut inner, io, _ctx) = setup(publish());
        inner.control = None;
        io.with_write_dst(BytePages::freeze);

        let res = go_away(Control::go_away(GoAway::new(Reason::NO_ERROR)), &inner).await;
        assert!(matches!(res, Ok(None)));
        assert_eq!(io.with_write_dst(|buf| buf.len()), 0);
        assert!(io.is_active());

        let res = control(Control::peer_gone(None), &inner).await;
        assert!(matches!(res, Ok(None)));
        assert_eq!(io.with_write_dst(|buf| buf.len()), 0);
        assert!(!io.is_active());

        let (mut inner, io, _ctx) = setup(publish());
        inner.control = None;
        io.with_write_dst(BytePages::freeze);

        let res = control(Control::error((), StreamId::from(3)), &inner).await;
        assert!(matches!(res, Ok(None)));
        let mut expected = BytePages::default();
        Codec::default()
            .encode(
                GoAway::new(Reason::INTERNAL_ERROR)
                    .set_last_stream_id(StreamId::from(3))
                    .into(),
                &mut expected,
            )
            .unwrap();
        assert_eq!(io.with_write_dst(BytePages::freeze), expected.freeze());
        assert!(!io.is_active());
    }
}
