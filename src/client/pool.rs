use std::collections::VecDeque;
use std::future::poll_fn;
use std::task::{Context, Poll, Waker};
use std::time::{Duration, SystemTime};
use std::{cell::Cell, cell::RefCell, fmt, marker::PhantomData, rc::Rc};

use ntex_bytes::ByteString;
use ntex_error::Error;
use ntex_http::{HeaderMap, Method};
use ntex_io::IoBoxed;
use ntex_net::connect::{Address, Connect, ConnectError, Connector as DefaultConnector};
use ntex_service::{IntoService, Pipeline, Service, cfg::SharedCfg};
use ntex_util::time::{Millis, Seconds, system_time, timeout_checked};
use ntex_util::{channel::Canceled, channel::oneshot, channel::pool, future::BoxFuture};

use super::stream::{InflightStorage, RecvStream, SendStream};
use super::{ClientError, simple::SimpleClient};

type Fut = BoxFuture<'static, Result<IoBoxed, Error<ConnectError>>>;
type Connector = Box<dyn Fn() -> Fut>;
/// Capacity notification, or the error of a failed connection attempt.
type Notify = Result<(), Error<ClientError>>;

#[derive(Clone)]
/// Pool of HTTP/2 client connections.
///
/// Connections are opened on demand, one at a time. Clones share the pool.
pub struct Client {
    inner: Rc<Inner>,
    waiters: Rc<RefCell<Waiters>>,
}

struct Inner {
    cfg: SharedCfg,
    config: InnerConfig,
    connector: Connector,
}

#[derive(Default)]
struct Waiters {
    queue: VecDeque<pool::Sender<Notify>>,
    /// Waiters cancelled since the queue was last pruned.
    cancelled: usize,
}

struct Waiter<'a> {
    rx: Option<pool::Receiver<Notify>>,
    waiters: &'a RefCell<Waiters>,
}

impl Drop for Waiter<'_> {
    fn drop(&mut self) {
        let rx = self.rx.take().unwrap();
        match rx.poll_recv(&mut Context::from_waker(Waker::noop())) {
            Poll::Pending => {
                // Dropping the receiver cancels the queued sender; `notify` skips it.
                // Prune once cancelled waiters are as many as live ones, so a
                // cancellation does not scan the queue each time.
                drop(rx);
                let mut waiters = self.waiters.borrow_mut();
                waiters.cancelled += 1;
                if waiters.cancelled * 2 >= waiters.queue.len() {
                    waiters.queue.retain(|tx| !tx.is_canceled());
                    waiters.cancelled = 0;
                }
            }
            Poll::Ready(Ok(Ok(()))) => notify(&mut self.waiters.borrow_mut()),
            // a failed attempt is sent to all waiters
            Poll::Ready(Ok(Err(_)) | Err(_)) => (),
        }
    }
}

/// Notifies one waiter that is still waiting.
fn notify(waiters: &mut Waiters) {
    #[cfg(feature = "trace")]
    log::debug!("Notify waiter, total {:?}", waiters.queue.len());
    while let Some(waiter) = waiters.queue.pop_front() {
        if waiter.send(Ok(())).is_ok() {
            break;
        }
    }
}

impl Client {
    #[inline]
    /// Creates a pool builder for a remote address.
    ///
    /// See [`ClientBuilder::new`].
    pub fn builder<A, U>(addr: U) -> ClientBuilder<A, DefaultConnector<A>>
    where
        A: Address + Clone,
        Connect<A>: From<U>,
    {
        ClientBuilder::new(addr)
    }

    /// Sends a request using a pool connection.
    ///
    /// Gets a connection with [`client`](Self::client), then sends the request with
    /// [`SimpleClient::send`], which describes the arguments.
    // `async fn` would store the arguments twice, as captures and as locals
    #[allow(clippy::manual_async_fn)]
    pub fn send(
        &self,
        method: Method,
        path: ByteString,
        headers: HeaderMap,
        eof: bool,
    ) -> impl Future<Output = Result<(SendStream, RecvStream), Error<ClientError>>> {
        async move {
            self.client()
                .await?
                .send(method, path, headers, eof)
                .await
                .map_err(|e| e.map(ClientError::from))
        }
    }

    /// Returns a connection that can open a stream.
    ///
    /// Returns the first ready connection that uses at most half of its stream limit, or
    /// else a random ready connection. If no connection is ready, opens a new one within the
    /// [`connection_limit`](ClientBuilder::connection_limit), or waits for capacity. Only
    /// one connection is opened at a time; other callers wait for it.
    ///
    /// If a connection is ready but the pool has fewer than
    /// [`minconn`](ClientBuilder::minconn) connections, also starts opening another one in
    /// the background. The call does not wait for it, and does not fail if it cannot be
    /// opened.
    ///
    /// If a connection attempt fails, the call that made it and all calls waiting for it fail
    /// with [`ClientError::Connect`] or [`ClientError::HandshakeTimeout`], unless a connection
    /// is ready by then. If a connection is at its stream limit, only the call that made the
    /// attempt fails. The others keep waiting for a stream, and one of them makes the next
    /// attempt.
    ///
    /// The pool sets [`SimpleClient::on_capacity`] on its connections. Replacing the
    /// callback stops waking the pool's waiters.
    ///
    /// Dropping this future removes its queued waiter and passes any unused
    /// capacity notification to another waiter. An in-progress connection
    /// attempt continues independently.
    pub async fn client(&self) -> Result<SimpleClient, Error<ClientError>> {
        let cfg = &self.inner.config;
        let mut woken = false;
        let mut failed = None;
        loop {
            let (client, num) = self.get_client();

            if let Some(client) = client {
                if num < cfg.minconn && cfg.can_connect(num) {
                    // the attempt does not need its receiver
                    drop(self.open_connection());
                }
                // one notification can free capacity for several waiters, pass
                // it on while capacity is left after this caller's stream
                if woken && self.has_capacity(Some(&client)) {
                    notify(&mut self.waiters.borrow_mut());
                }
                return Ok(client);
            }
            if let Some(err) = failed {
                return Err(err);
            }
            match self.connect(num).await {
                Ok(waited) => woken |= waited,
                // a stream could be released during the attempt, check once more
                Err(err) => failed = Some(err),
            }
        }
    }

    /// Opens a connection or waits for capacity; returns `true` if it waited.
    async fn connect(&self, num: usize) -> Result<bool, Error<ClientError>> {
        let cfg = &self.inner.config;

        if cfg.can_connect(num) {
            self.open_connection()
                .await
                .map_err(|e| Error::new(e, self.inner.cfg.service()))??;
            Ok(false)
        } else {
            #[cfg(feature = "trace")]
            log::debug!(
                "New connection is being established {:?} or number of existing cons {num} greater than allowed {}",
                cfg.connecting.get(),
                cfg.maxconn
            );

            self.wait_for_capacity()
                .await
                .map_err(|e| Error::new(e, self.inner.cfg.service()))??;
            Ok(true)
        }
    }

    async fn wait_for_capacity(&self) -> Result<Notify, Canceled> {
        let (tx, rx) = self.inner.config.waiters_pool.channel();
        self.waiters.borrow_mut().queue.push_back(tx);
        let waiter = Waiter {
            rx: Some(rx),
            waiters: &self.waiters,
        };
        poll_fn(|cx| waiter.rx.as_ref().unwrap().poll_recv(cx)).await
    }

    fn get_client(&self) -> (Option<SimpleClient>, usize) {
        let cfg = &self.inner.config;
        let now = system_time();
        let mut connections = cfg.connections.borrow_mut();

        // cleanup connections, keeping the order of the rest
        connections.retain(|con| {
            if con.is_closed() {
                false
            } else if con.is_disconnecting() {
                let con = con.clone();
                let timeout = cfg.disconnect_timeout;
                ntex_util::spawn(async move {
                    let _ = con.disconnect().disconnect_timeout(timeout).await;
                });
                false
            } else if cfg.is_expired(con, now) {
                con.close();
                false
            } else {
                true
            }
        });

        let num = connections.len();

        // prefer the first connection that uses at most half of its stream limit,
        // otherwise pick a random ready one
        let mut available = 0;
        for item in connections.iter().filter(|item| item.is_ready()) {
            let cap = item.max_streams().unwrap_or(cfg.max_streams) >> 1;
            if item.active_streams() <= cap {
                return (Some(item.clone()), num);
            }
            available += 1;
        }

        let client = if available > 0 {
            let idx = fastrand::usize(..available);
            connections
                .iter()
                .filter(|item| item.is_ready())
                .nth(idx)
                .cloned()
        } else {
            None
        };
        (client, num)
    }

    /// Starts a connection attempt, which continues if the receiver is dropped.
    fn open_connection(&self) -> oneshot::Receiver<Result<(), Error<ClientError>>> {
        self.inner.config.connecting.set(true);
        let (tx, rx) = oneshot::channel();

        let cfg = self.inner.cfg.get();
        let inner = self.inner.clone();
        let waiters = self.waiters.clone();

        ntex_util::spawn(async move {
            let res = match timeout_checked(inner.config.conn_timeout, (*inner.connector)()).await {
                Ok(Ok(io)) => {
                    let client = SimpleClient::with_params(
                        io,
                        cfg,
                        inner.config.secure,
                        inner.config.authority.clone(),
                        inner.config.skip_unknown_streams,
                        InflightStorage::default(),
                        inner.config.pool.clone(),
                    );
                    // called when a stream is released, the peer changes its stream limit,
                    // or the connection starts disconnecting, fails or closes
                    let waiters2 = waiters.clone();
                    client.on_capacity(move || {
                        notify(&mut waiters2.borrow_mut());
                    });
                    inner.config.connections.borrow_mut().push(client);
                    inner
                        .config
                        .total_connections
                        .set(inner.config.total_connections.get() + 1);
                    Ok(())
                }
                Ok(Err(err)) => Err(err.map(ClientError::from)),
                Err(()) => Err(Error::from(ClientError::HandshakeTimeout)),
            };
            inner.config.connecting.set(false);

            // a full connection can still release a stream, its waiters do not depend
            // on this attempt
            let result = if inner.config.has_full_connection() {
                Ok(())
            } else {
                res.clone()
            };
            for waiter in waiters.borrow_mut().queue.drain(..) {
                let _ = waiter.send(result.clone());
            }

            if let Err(err) = &res {
                log::trace!("{}: Cannot open http/2 connection: {err:?}", inner.cfg.tag());
                inner
                    .config
                    .connect_errors
                    .set(inner.config.connect_errors.get() + 1);
            }
            let _ = tx.send(res);
        });

        rx
    }

    #[inline]
    /// Returns whether a request can get a connection without waiting for capacity.
    ///
    /// The pool is ready if a connection can open a stream, or a new connection can be
    /// opened: no connection attempt is in progress and the
    /// [`connection_limit`](ClientBuilder::connection_limit) is not reached. Closed,
    /// disconnecting and expired connections do not count toward the limit;
    /// [`client`](Self::client) removes them.
    pub fn is_ready(&self) -> bool {
        self.has_capacity(None)
    }

    /// Returns whether a request can be started, counting one more stream on `taken`.
    fn has_capacity(&self, taken: Option<&SimpleClient>) -> bool {
        let cfg = &self.inner.config;
        let now = system_time();
        let connections = cfg.connections.borrow();
        let mut num = 0;
        for client in connections.iter().filter(|c| cfg.is_usable(c, now)) {
            let ready = client.is_ready()
                && (taken.is_none_or(|t| t.id() != client.id())
                    || client
                        .max_streams()
                        .is_none_or(|max| client.active_streams() + 1 < max));
            if ready {
                return true;
            }
            num += 1;
        }

        cfg.can_connect(num)
    }

    #[inline]
    /// Waits until the pool is [ready](Self::is_ready).
    ///
    /// Does not reserve capacity; another request can take it first. Dropping this future
    /// removes its queued waiter and passes any unused capacity notification to another
    /// waiter.
    pub async fn ready(&self) {
        while !self.is_ready() {
            let _ = self.wait_for_capacity().await;
            // the pool may still be unready if another request took the capacity.
            // Keep waiting without waking the next waiter, so that unready
            // waiters do not wake each other in a loop.
            if self.is_ready() {
                // waiting for readiness does not take the capacity, pass it on
                notify(&mut self.waiters.borrow_mut());
                break;
            }
        }
    }
}

#[doc(hidden)]
impl Client {
    pub fn stat_active_connections(&self) -> usize {
        self.inner.config.connections.borrow().len()
    }

    pub fn stat_total_connections(&self) -> usize {
        self.inner.config.total_connections.get()
    }

    pub fn stat_connect_errors(&self) -> usize {
        self.inner.config.connect_errors.get()
    }

    pub fn stat_connections<F, R>(&self, f: F) -> R
    where
        F: FnOnce(&[SimpleClient]) -> R,
    {
        f(&self.inner.config.connections.borrow())
    }
}

/// Builder for a [`Client`] pool.
///
/// Created by [`Client::builder`]; [`build`](Self::build) creates the pool.
pub struct ClientBuilder<A, S> {
    connect: Connect<A>,
    connector: S,
    inner: InnerConfig,
    _t: PhantomData<A>,
}

struct InnerConfig {
    minconn: usize,
    maxconn: usize,
    conn_timeout: Millis,
    conn_lifetime: Seconds,
    conn_lifetime_dur: Duration,
    disconnect_timeout: Millis,
    max_streams: u32,
    skip_unknown_streams: bool,
    secure: bool,
    authority: ByteString,
    connecting: Cell<bool>,
    connections: RefCell<Vec<SimpleClient>>,
    total_connections: Cell<usize>,
    connect_errors: Cell<usize>,
    pool: pool::Pool<()>,
    waiters_pool: pool::Pool<Notify>,
}

impl InnerConfig {
    /// Returns whether a new connection can be opened while the pool has `num` connections.
    fn can_connect(&self, num: usize) -> bool {
        !self.connecting.get() && (num < self.maxconn || (self.minconn > 0 && num < self.minconn))
    }

    /// Returns whether the connection accepts requests, now or once a stream is released.
    fn is_usable(&self, client: &SimpleClient, now: SystemTime) -> bool {
        !client.is_closed() && !client.is_disconnecting() && !self.is_expired(client, now)
    }

    /// Returns whether a usable connection is at its stream limit.
    fn has_full_connection(&self) -> bool {
        let now = system_time();
        self.connections
            .borrow()
            .iter()
            .any(|c| self.is_usable(c, now) && !c.is_ready())
    }

    /// Returns whether the connection is older than the configured lifetime.
    fn is_expired(&self, client: &SimpleClient, now: SystemTime) -> bool {
        self.conn_lifetime.non_zero()
            && now.duration_since(client.created()).unwrap_or_default() > self.conn_lifetime_dur
    }
}

impl<A> ClientBuilder<A, DefaultConnector<A>>
where
    A: Address + Clone,
{
    /// Creates a builder using the default transport connector.
    ///
    /// The address host is the `:authority` of requests.
    pub fn new<U>(addr: U) -> Self
    where
        Connect<A>: From<U>,
    {
        let connect = Connect::from(addr);
        let authority = ByteString::from(connect.host());

        ClientBuilder {
            connect,
            connector: DefaultConnector::new(),
            inner: InnerConfig {
                authority,
                conn_timeout: Millis(1_000),
                conn_lifetime: Seconds::ZERO,
                conn_lifetime_dur: Duration::from_secs(0),
                disconnect_timeout: Millis(15_000),
                max_streams: 100,
                skip_unknown_streams: false,
                minconn: 1,
                maxconn: 16,
                secure: false,
                connecting: Cell::new(false),
                connections: RefCell::default(),
                total_connections: Cell::new(0),
                connect_errors: Cell::new(0),
                pool: pool::new(),
                waiters_pool: pool::new(),
            },
            _t: PhantomData,
        }
    }
}

impl<A, S> ClientBuilder<A, S>
where
    A: Address + Clone,
{
    #[must_use]
    /// Sets whether requests use the `https` `:scheme`.
    ///
    /// The default is `false`: requests use the `http` `:scheme`.
    pub fn secure(mut self, secure: bool) -> Self {
        self.inner.secure = secure;
        self
    }

    #[must_use]
    /// Sets the stream limit assumed for connections whose peer sets no
    /// `MAX_CONCURRENT_STREAMS` limit.
    ///
    /// The pool prefers connections that use at most half of their stream limit. It uses
    /// the peer's `MAX_CONCURRENT_STREAMS` when the peer sets one. The value is used only for
    /// connection selection; it does not limit the streams of a connection.
    ///
    /// The default is 100.
    pub fn max_streams(mut self, limit: u32) -> Self {
        self.inner.max_streams = limit;
        self
    }

    #[must_use]
    /// Handles frames for unknown streams as frames for closed streams.
    ///
    /// By default, `HEADERS`, `DATA`, `WINDOW_UPDATE` and `RST_STREAM` frames for idle
    /// streams are connection errors (RFC 9113 §5.1). With this option they do not fail the
    /// connection: `RST_STREAM` is ignored and the other frames get `RST_STREAM` with
    /// `STREAM_CLOSED`. Locally reset streams are not remembered, so late frames for them
    /// are handled the same way.
    pub fn skip_unknown_streams(mut self) -> Self {
        self.inner.skip_unknown_streams = true;
        self
    }

    #[must_use]
    /// Sets the maximum lifetime of a connection.
    ///
    /// A connection older than the lifetime is not used for new requests and
    /// is disconnected gracefully, regardless of its activity. The lifetime is
    /// checked when the pool selects a connection for a request.
    ///
    /// By default connections have no lifetime limit.
    pub fn lifetime<U: Into<Seconds>>(mut self, dur: U) -> Self {
        let dur = dur.into();
        self.inner.conn_lifetime = dur;
        self.inner.conn_lifetime_dur = dur.into();
        self
    }

    #[must_use]
    /// Sets the timeout for opening a connection.
    ///
    /// Covers the transport connector, including a TLS handshake it performs. On expiry the
    /// attempt fails with [`ClientError::HandshakeTimeout`]; see [`Client::client`] for the
    /// requests that fail with it. The pool does not use
    /// [`ServiceConfig::set_handshake_timeout`](crate::ServiceConfig::set_handshake_timeout).
    ///
    /// A zero duration disables the timeout. The default is 1 second.
    pub fn connect_timeout<U: Into<Millis>>(mut self, timeout: U) -> Self {
        self.inner.conn_timeout = timeout.into();
        self
    }

    #[must_use]
    /// Sets the timeout for gracefully closing a connection that is
    /// disconnecting, for example after receiving `GOAWAY`.
    ///
    /// The connection is closed when the timeout expires, see
    /// [`ClientDisconnect::disconnect_timeout`](super::ClientDisconnect::disconnect_timeout).
    /// The default is 15 seconds.
    pub fn disconnect_timeout<U: Into<Millis>>(mut self, timeout: U) -> Self {
        self.inner.disconnect_timeout = timeout.into();
        self
    }

    #[must_use]
    /// Sets the number of connections the pool keeps for requests.
    ///
    /// While the pool has fewer connections, each request can open one more, one at a time.
    /// A request that finds a ready connection uses it and opens the other one in the
    /// background. Connections are opened only for requests, not in advance. A larger value
    /// than [`connection_limit`](Self::connection_limit) raises the limit to it.
    ///
    /// The default is one connection.
    pub fn minconn(mut self, num: usize) -> Self {
        self.inner.minconn = num;
        self
    }

    #[must_use]
    /// Sets the maximum number of simultaneous connections.
    ///
    /// Beyond [`minconn`](Self::minconn) connections, a new connection is
    /// opened only when no existing connection can open a stream. The default
    /// is 16 connections.
    pub fn connection_limit(mut self, num: usize) -> Self {
        self.inner.maxconn = num;
        self
    }

    /// Replaces the underlying transport connector.
    ///
    /// The connector must return a transport ready for the HTTP/2 connection preface, for
    /// example a TLS stream that negotiated `h2` with ALPN.
    pub fn connector<U>(self, f: impl IntoService<U, SharedCfg, Connect<A>>) -> ClientBuilder<A, U>
    where
        U: Service<SharedCfg, Connect<A>, Error = Error<ConnectError>> + 'static,
        IoBoxed: From<U::Res>,
    {
        ClientBuilder {
            connect: self.connect,
            connector: f.into_service(),
            inner: self.inner,
            _t: PhantomData,
        }
    }
}

impl<A, S> ClientBuilder<A, S>
where
    A: Address + Clone,
    S: Service<SharedCfg, Connect<A>, Error = Error<ConnectError>> + 'static,
    IoBoxed: From<S::Res>,
{
    /// Builds the pool with the shared configuration.
    ///
    /// Connections read their [`ServiceConfig`](crate::ServiceConfig) from `cfg`. No
    /// connection is opened until the first request.
    pub fn build(self, cfg: impl Into<SharedCfg>) -> Client {
        let cfg = cfg.into();
        let tag = cfg.tag();
        let connect = self.connect;

        let svc = Pipeline::new(cfg.clone(), self.connector.map(IoBoxed::from));
        let connector = Box::new(move || {
            log::trace!("{tag}: Opening http/2 connection to {}", connect.host());
            let pl = svc.bind();
            let connect = connect.clone();
            Box::pin(async move { pl.call(connect).await }) as Fut
        });

        Client {
            inner: Rc::new(Inner {
                cfg,
                connector,
                config: self.inner,
            }),
            waiters: Rc::default(),
        }
    }
}

impl fmt::Debug for Client {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Client")
            .field("secure", &self.inner.config.secure)
            .field("authority", &self.inner.config.authority)
            .field("conn_timeout", &self.inner.config.conn_timeout)
            .field("conn_lifetime", &self.inner.config.conn_lifetime)
            .field("disconnect_timeout", &self.inner.config.disconnect_timeout)
            .field("minconn", &self.inner.config.minconn)
            .field("connection_limit", &self.inner.config.maxconn)
            .field("max-streams", &self.inner.config.max_streams)
            .finish()
    }
}

impl<A, S> fmt::Debug for ClientBuilder<A, S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ClientBuilder")
            .field("secure", &self.inner.secure)
            .field("authority", &self.inner.authority)
            .field("conn_timeout", &self.inner.conn_timeout)
            .field("conn_lifetime", &self.inner.conn_lifetime)
            .field("disconnect_timeout", &self.inner.disconnect_timeout)
            .field("minconn", &self.inner.minconn)
            .field("connection_limit", &self.inner.maxconn)
            .field("max-streams", &self.inner.max_streams)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, atomic::AtomicUsize, atomic::Ordering};
    use std::{future::Future, task::Wake};

    use super::*;

    #[derive(Default)]
    struct WakeCount(AtomicUsize);

    impl Wake for WakeCount {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// STATEMENT: A readiness waiter woken while the pool is still unready waits again without
    /// waking the next waiter, so two such waiters do not wake each other in a loop.
    ///
    /// HOW:
    /// - Disable connections and poll two `ready` waiters with counting wakers to pending.
    /// - Send one capacity notification and poll both waiters several times.
    /// - Assert only the notified waiter was woken, once, and both remain pending and queued.
    #[test]
    fn unready_waiters_do_not_wake_each_other() {
        let pool = Client::builder("localhost")
            .minconn(0)
            .connection_limit(0)
            .build(SharedCfg::default());
        let counts = [Arc::new(WakeCount::default()), Arc::new(WakeCount::default())];
        let wakers = counts.each_ref().map(|w| Waker::from(w.clone()));
        let mut waiters = [Box::pin(pool.ready()), Box::pin(pool.ready())];
        let mut poll_all = || {
            for (waiter, waker) in waiters.iter_mut().zip(&wakers) {
                assert!(waiter.as_mut().poll(&mut Context::from_waker(waker)).is_pending());
            }
        };

        poll_all();
        notify(&mut pool.waiters.borrow_mut());
        for _ in 0..4 {
            poll_all();
        }
        assert_eq!(counts[0].0.load(Ordering::Relaxed), 1);
        assert_eq!(counts[1].0.load(Ordering::Relaxed), 0);
        assert_eq!(pool.waiters.borrow().queue.len(), 2);
    }

    /// STATEMENT: Canceled readiness and acquisition waiters are pruned from the pool queue once
    /// they are as many as the live waiters, so the queue stays below twice the live waiters
    /// without scanning it on each cancellation.
    ///
    /// HOW:
    /// - Disable connections and keep one or four pending readiness waiters.
    /// - Repeatedly enqueue and cancel 2,048 `ready` or `client` waiters, checking after the
    ///   `n`-th cancellation that the queue holds the live waiters plus `n % live` cancelled ones.
    /// - Drop the live waiters and assert the queue is empty.
    #[test]
    fn cancelled_waiters_are_removed() {
        for (ready, live) in [(false, 1), (true, 1), (false, 4), (true, 4)] {
            let pool = Client::builder("localhost")
                .minconn(0)
                .connection_limit(0)
                .build(SharedCfg::default());
            let mut cx = Context::from_waker(Waker::noop());
            let mut waiters: Vec<_> = (0..live).map(|_| Box::pin(pool.ready())).collect();
            for waiter in &mut waiters {
                assert!(waiter.as_mut().poll(&mut cx).is_pending());
            }

            for n in 1..=2048 {
                let mut cancelled = Box::pin(async {
                    if ready {
                        pool.ready().await;
                    } else {
                        pool.client().await.unwrap();
                    }
                });
                assert!(cancelled.as_mut().poll(&mut cx).is_pending());
                drop(cancelled);
                assert_eq!(pool.waiters.borrow().queue.len(), live + n % live, "{n}");
            }
            drop(waiters);
            assert_eq!(pool.waiters.borrow().queue.len(), 0);
        }
    }

    /// STATEMENT: A canceled pool-waiter channel fails acquisition with a disconnected-client
    /// error.
    ///
    /// HOW:
    /// - Disable connections, poll a `client` acquisition to pending, and clear the waiter
    ///   queue to cancel its channel.
    /// - Poll again and assert `ClientError::Disconnected` is returned and no waiters remain.
    #[test]
    fn cancelled_waiter_channel_reports_error() {
        let pool = Client::builder("localhost")
            .minconn(0)
            .connection_limit(0)
            .build(SharedCfg::default());
        let mut cx = Context::from_waker(Waker::noop());
        let mut waiting = Box::pin(pool.client());
        assert!(waiting.as_mut().poll(&mut cx).is_pending());
        pool.waiters.borrow_mut().queue.clear();
        let Poll::Ready(Err(err)) = waiting.as_mut().poll(&mut cx) else {
            panic!("cancelled waiter channel did not fail");
        };
        assert!(matches!(*err, ClientError::Disconnected(_)));
        assert_eq!(pool.waiters.borrow().queue.len(), 0);
    }
}
