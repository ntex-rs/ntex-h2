use std::task::{Context, Poll, ready};
use std::{future::Future, marker::PhantomData, pin::Pin};

use ntex_bytes::ByteString;
use ntex_error::Error;
use ntex_io::IoBoxed;
use ntex_net::connect::{Address, Connect, ConnectError, Connector as DefaultConnector};
use ntex_service::{BindCtx, Ctx, IntoService, Service, cfg::SharedCfg};
use ntex_util::{channel::pool, time::timeout_checked};

use crate::client::{ClientError, SimpleClient, stream::InflightStorage};
use crate::config::ServiceConfig;

#[derive(Debug)]
/// Service that opens a transport and returns a [`SimpleClient`] for it.
///
/// The address host is the `:authority` of requests. Opening the transport, including a TLS
/// handshake done by the transport connector, is limited by
/// [`ServiceConfig::set_handshake_timeout`](crate::ServiceConfig::set_handshake_timeout) and
/// fails with [`ClientError::HandshakeTimeout`].
pub struct Connector<A: Address, S> {
    svc: S,
    secure: bool,
    pool: pool::Pool<()>,
    _t: PhantomData<A>,
}

impl<A> Default for Connector<A, DefaultConnector<A>>
where
    A: Address,
{
    /// Creates a connector with default settings.
    fn default() -> Self {
        Self::new()
    }
}

impl<A> Connector<A, DefaultConnector<A>>
where
    A: Address,
{
    /// Creates a connector using the default TCP connector.
    pub fn new() -> Self {
        Connector {
            svc: DefaultConnector::new(),
            secure: false,
            pool: pool::new(),
            _t: PhantomData,
        }
    }
}

impl<A, S> Connector<A, S>
where
    A: Address,
{
    #[must_use]
    /// Sets whether requests of the resulting client use the `https` `:scheme`.
    ///
    /// The default is `false`: requests use the `http` `:scheme`.
    pub fn secure(mut self, secure: bool) -> Self {
        self.secure = secure;
        self
    }

    #[must_use]
    /// Replaces the underlying transport connector.
    ///
    /// The connector must return a transport ready for the HTTP/2 connection preface, for
    /// example a TLS stream that negotiated `h2` with ALPN.
    pub fn connector<U>(self, svc: impl IntoService<U, SharedCfg, Connect<A>>) -> Connector<A, U>
    where
        U: Service<SharedCfg, Connect<A>, Error = Error<ConnectError>>,
        IoBoxed: From<U::Res>,
    {
        Connector {
            svc: svc.into_service(),
            secure: self.secure,
            pool: self.pool,
            _t: PhantomData,
        }
    }
}

impl<A, S> Service<SharedCfg, A> for Connector<A, S>
where
    A: Address,
    S: Service<SharedCfg, Connect<A>, Error = Error<ConnectError>>,
    IoBoxed: From<S::Res>,
{
    type Res = SimpleClient;
    type Error = Error<ClientError>;

    /// Connects to an HTTP/2 server.
    fn call(
        &self,
        req: A,
        ctx: Ctx<'_, Self, SharedCfg>,
    ) -> impl Future<Output = Result<Self::Res, Self::Error>> {
        let authority = ByteString::from(req.host());

        let cfg = ctx.st().get::<ServiceConfig>();
        let timeout = cfg.handshake_timeout;
        let service = cfg.service();

        let fut = async move {
            let io = ctx
                .call(&self.svc, Connect::new(req))
                .await
                .map_err(|e| e.map(ClientError::from))?;

            Ok::<_, Error<ClientError>>(SimpleClient::with_params(
                io.into(),
                cfg,
                self.secure,
                authority,
                false,
                InflightStorage::default(),
                self.pool.clone(),
            ))
        };

        ConnectFut {
            fut: timeout_checked(timeout, fut),
            service,
        }
    }

    #[inline]
    fn bind(&self, ctx: BindCtx<'_>) {
        ctx.bind(&self.svc);
    }

    #[inline]
    async fn ready(&self, ctx: Ctx<'_, Self, SharedCfg>) -> Result<(), Self::Error> {
        ctx.ready(&self.svc).await.map_err(|e| e.map(ClientError::from))
    }

    #[inline]
    async fn shutdown(&self, ctx: Ctx<'_, Self, SharedCfg>) {
        ctx.shutdown(&self.svc).await;
    }
}

pin_project_lite::pin_project! {
    /// Connect future that maps the handshake timeout to an error.
    struct ConnectFut<F> {
        #[pin]
        fut: F,
        service: &'static str,
    }
}

impl<F> Future for ConnectFut<F>
where
    F: Future<Output = Result<Result<SimpleClient, Error<ClientError>>, ()>>,
{
    type Output = Result<SimpleClient, Error<ClientError>>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.project();
        Poll::Ready(
            ready!(this.fut.poll(cx))
                .map_err(|()| Error::from(ClientError::HandshakeTimeout).with_service(this.service))
                .and_then(|item| item),
        )
    }
}
