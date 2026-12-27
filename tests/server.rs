use std::{cell::Cell, io, rc::Rc, time::Duration, time::Instant};

use ntex::http::{HeaderMap, Method, StatusCode};
use ntex::io::{CloseReason, Io, IoBoxed, testing::IoTest};
use ntex::service::{Ctx, Pipeline, Service, ServiceFactory, cfg::SharedCfg};
use ntex::time::{Millis, Seconds};
use ntex::util::{BytePages, BytesMut};
use ntex_codec::{Decoder, Encoder};
use ntex_h2::client::SimpleClient;
use ntex_h2::server::{Server, ServerError, handle_one, handle_one2};
use ntex_h2::{Codec, Control, ControlAck, Message, MessageKind, OperationError, ServiceConfig, frame};

const PREFACE: &[u8; 24] = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n";

/// STATEMENT: Server errors expose the expected display messages and preserve converted I/O
/// errors.
///
/// HOW:
/// - Format frame, publish-init, control-init, handshake-timeout, control-service, and
///   disconnected errors and compare their exact messages.
/// - Convert a connection-reset I/O error into `ServerError` and assert it remains the source
///   of `ServerError::Disconnected`.
#[test]
fn server_error_display_and_conversion() {
    let err = ServerError::<()>::Frame(frame::FrameError::InvalidPreface);
    assert_eq!(err.to_string(), "Http/2 codec error: An invalid preface");

    let err = ServerError::<()>::PublishService(Box::new(io::Error::other("publish")));
    assert_eq!(err.to_string(), "Publish service init error");

    let err = ServerError::<()>::ControlService(Box::new(io::Error::other("control")));
    assert_eq!(err.to_string(), "Control service init error");

    let err = ServerError::<()>::HandshakeTimeout;
    assert_eq!(err.to_string(), "Handshake timeout");

    let err = ServerError::Service("control");
    assert_eq!(err.to_string(), "Control service error");

    let err = ServerError::<()>::Disconnected(None);
    assert_eq!(err.to_string(), "Peer is disconnected, error: None");

    let err: ServerError<()> = io::Error::new(io::ErrorKind::ConnectionReset, "gone").into();
    assert!(matches!(
        err,
        ServerError::Disconnected(Some(ref source))
            if source.kind() == io::ErrorKind::ConnectionReset
    ));
}

/// STATEMENT: The server distinguishes invalid prefaces, peer disconnection, and handshake
/// timeout failures.
///
/// HOW:
/// - Feed an invalid preface through a server pipeline and assert `FrameError::InvalidPreface`.
/// - Close a peer before running the server and assert `ServerError::Disconnected`.
/// - Keep a peer open without sending a preface, configure a one-second handshake timeout, and
///   assert `ServerError::HandshakeTimeout`.
#[ntex::test]
async fn server_handshake_failures() {
    let (io, peer) = IoTest::create();
    peer.remote_buffer_cap(1024 * 1024);
    peer.write([0; 24]);
    let server = Pipeline::new((), Server::new(async |_msg: Message| Ok::<_, ()>(())));
    let err = server.call(Io::new(io, SharedCfg::default())).await.unwrap_err();
    assert!(matches!(
        err,
        ServerError::Frame(frame::FrameError::InvalidPreface)
    ));

    let (io, peer) = IoTest::create();
    peer.close().await;
    let err = Server::new(async |_msg: Message| Ok::<_, ()>(()))
        .run(Io::new(io, SharedCfg::default()))
        .await
        .unwrap_err();
    assert!(matches!(err, ServerError::Disconnected(_)));

    let (io, _peer) = IoTest::create();
    let cfg = SharedCfg::new("SRV")
        .add(ServiceConfig::new().set_handshake_timeout(Seconds(1)))
        .build();
    let err = Server::new(async |_msg: Message| Ok::<_, ()>(()))
        .run(Io::new(io, cfg))
        .await
        .unwrap_err();
    assert!(matches!(err, ServerError::HandshakeTimeout));
}

#[derive(Debug)]
struct PublishService;

impl Service<(), Message> for PublishService {
    type Res = ();
    type Error = ();

    async fn call(&self, _: Message, _: Ctx<'_, Self, ()>) -> Result<(), ()> {
        Ok(())
    }
}

#[derive(Debug)]
struct FailingPublishFactory;

impl ServiceFactory<(), Message> for FailingPublishFactory {
    type Res = ();
    type Error = ();
    type Service = PublishService;
    type InitError = io::Error;

    async fn create(&self, _: &()) -> Result<Self::Service, Self::InitError> {
        Err(io::Error::other("publish init"))
    }
}

/// STATEMENT: A publish-service initialization failure is returned with its original source
/// error.
///
/// HOW:
/// - Send a valid connection preface and run a server using `FailingPublishFactory`.
/// - Assert the result is `ServerError::PublishService` whose source displays "publish init".
#[ntex::test]
async fn server_publish_service_init_error() {
    let (io, peer) = IoTest::create();
    peer.remote_buffer_cap(1024 * 1024);
    peer.write(PREFACE);

    let err = Server::new(FailingPublishFactory)
        .run(Io::new(io, SharedCfg::default()))
        .await
        .unwrap_err();
    let ServerError::PublishService(source) = err else {
        panic!("unexpected server error: {err:?}")
    };
    assert_eq!(source.to_string(), "publish init");
}

#[derive(Debug, Default)]
struct ControlCounters {
    created: Cell<usize>,
    shutdown: Cell<usize>,
}

#[derive(Debug)]
struct ControlService(Rc<ControlCounters>);

impl Service<(), Control<()>> for ControlService {
    type Res = ControlAck;
    type Error = ();

    async fn call(&self, msg: Control<()>, _: Ctx<'_, Self, ()>) -> Result<ControlAck, ()> {
        Ok(msg.ack())
    }

    async fn shutdown(&self, _: Ctx<'_, Self, ()>) {
        self.0.shutdown.set(self.0.shutdown.get() + 1);
    }
}

#[derive(Debug, Clone)]
struct ControlFactory(Option<Rc<ControlCounters>>);

impl ServiceFactory<(), Control<()>> for ControlFactory {
    type Res = ControlAck;
    type Error = ();
    type Service = ControlService;
    type InitError = io::Error;

    async fn create(&self, _: &()) -> Result<Self::Service, Self::InitError> {
        if let Some(ref counters) = self.0 {
            counters.created.set(counters.created.get() + 1);
            Ok(ControlService(counters.clone()))
        } else {
            Err(io::Error::other("control init"))
        }
    }
}

/// STATEMENT: A control-service initialization failure is returned with its original source
/// error.
///
/// HOW:
/// - Send a valid connection preface and configure `ControlFactory` to fail during creation.
/// - Assert the result is `ServerError::ControlService` whose source displays "control init".
#[ntex::test]
async fn server_control_service_init_error() {
    let (io, peer) = IoTest::create();
    peer.remote_buffer_cap(1024 * 1024);
    peer.write(PREFACE);

    let err = Server::new(async |_msg: Message| Ok::<_, ()>(()))
        .control(ControlFactory(None))
        .run(Io::new(io, SharedCfg::default()))
        .await
        .unwrap_err();
    let ServerError::ControlService(source) = err else {
        panic!("unexpected server error: {err:?}")
    };
    assert_eq!(source.to_string(), "control init");
}

/// STATEMENT: Each server connection creates its own control service and shuts it down on
/// disconnect.
///
/// HOW:
/// - Run two connections through a shared server with control-service creation and shutdown
///   counters.
/// - After sending both prefaces, assert two services were created and neither was shut down.
/// - Close both peers and assert both control services were shut down.
#[ntex::test]
async fn server_control_service_per_connection() {
    let counters = Rc::new(ControlCounters::default());
    let server = Rc::new(
        Server::new(async |_msg: Message| Ok::<_, ()>(()))
            .control(ControlFactory(Some(counters.clone()))),
    );

    let mut peers = Vec::new();
    for _ in 0..2 {
        let (io, peer) = IoTest::create();
        peer.remote_buffer_cap(1024 * 1024);
        peer.write(PREFACE);
        let server = server.clone();
        ntex::rt::spawn(async move {
            let _ = server.run(Io::new(io, SharedCfg::default())).await;
        });
        peers.push(peer);
    }
    ntex::time::sleep(Millis(100)).await;
    assert_eq!(counters.created.get(), 2);
    assert_eq!(counters.shutdown.get(), 0);

    // control services are shut down with their connections
    for peer in peers {
        peer.close().await;
    }
    ntex::time::sleep(Millis(100)).await;
    assert_eq!(counters.shutdown.get(), 2);
}

/// STATEMENT: A failing control service stops the server and returns its error to the caller.
///
/// HOW:
/// - Run a server whose publish handler fails and whose control handler returns "control
///   failed".
/// - Send a client request and wait for the server result with a one-second timeout.
/// - Assert the returned error is `ServerError::Service("control failed")`.
#[ntex::test]
async fn server_control_error_is_returned() {
    let (client_io, server_io) = IoTest::create();
    client_io.remote_buffer_cap(1024 * 1024);
    server_io.remote_buffer_cap(1024 * 1024);

    let server = Server::new(async |_msg: Message| Err::<(), ()>(()))
        .control(async |_msg: Control<()>| Err::<ControlAck, _>("control failed"));
    let (tx, rx) = ntex::channel::oneshot::channel();
    ntex::rt::spawn(async move {
        let result = server.run(Io::new(server_io, SharedCfg::default())).await;
        let _ = tx.send(result);
    });

    let client = SimpleClient::new(
        Io::new(client_io, SharedCfg::default()),
        false,
        "localhost".into(),
    );
    let _ = client.send(Method::GET, "/".into(), HeaderMap::new(), true).await;

    let err = ntex::time::timeout(Millis(1_000), rx)
        .await
        .expect("server did not stop")
        .unwrap()
        .unwrap_err();
    assert!(matches!(err, ServerError::Service("control failed")));
}

/// STATEMENT: Without a control service, a failing publish service closes the connection
/// and the server completes without an error.
///
/// HOW:
/// - Serve a connection with `Server::new` and with `handle_one2(.., None)`, using a publish
///   handler that fails.
/// - Send a client request and wait for the server result with a one-second timeout.
/// - Assert the server returns `Ok(())`, the response stream receives
///   `OperationError::Disconnected` and the client connection is closed.
#[ntex::test]
async fn server_without_control_service() {
    for use_server in [true, false] {
        let (client_io, server_io) = IoTest::create();
        client_io.remote_buffer_cap(1024 * 1024);
        server_io.remote_buffer_cap(1024 * 1024);

        let (tx, rx) = ntex::channel::oneshot::channel();
        ntex::rt::spawn(async move {
            let io = Io::new(server_io, SharedCfg::default());
            let result = if use_server {
                Server::new(async |_msg: Message| Err::<(), ()>(())).run(io).await
            } else {
                let publish = Pipeline::new((), async |_msg: Message| Err::<(), ()>(()));
                handle_one2(io.into(), publish, None).await
            };
            let _ = tx.send(result);
        });

        let client = SimpleClient::new(
            Io::new(client_io, SharedCfg::default()),
            false,
            "localhost".into(),
        );
        let (_snd, rcv) = client
            .send(Method::GET, "/".into(), HeaderMap::new(), true)
            .await
            .unwrap();

        ntex::time::timeout(Millis(1_000), rx)
            .await
            .expect("server did not stop")
            .unwrap()
            .unwrap();
        let msg = rcv.recv().await.unwrap();
        assert!(
            matches!(
                &msg.kind,
                MessageKind::Disconnect(err) if matches!(**err, OperationError::Disconnected)
            ),
            "{msg:?}"
        );
        assert!(client.is_closed());
    }
}

/// STATEMENT: After `ServiceConfig::shutdown` is requested, a connection served by
/// `Server::run` disconnects gracefully: it announces the shutdown, sends the final `GoAway`
/// once the peer confirms it or after two seconds, and the server returns.
///
/// HOW:
/// - Run `Server::new` with a publish handler that requests `ServiceConfig::shutdown` when it
///   receives request headers and then sends a 200 response.
/// - From a raw peer, send the preface, settings and a request on stream 1.
/// - After 100ms send a `Ping` so the dispatcher is polled again and sees the shutdown flag.
/// - Acknowledge the server's `Ping` and assert the server returns `Ok(())` within one second.
/// - Repeat without the acknowledgment on a new connection. Its shutdown starts before the
///   request is read, because the flag stays set. Assert the server returns `Ok(())` after about
///   two seconds.
/// - Decode the server output and assert it contains the stream 1 response headers and two
///   `GoAway` frames with `Reason::NO_ERROR`: for `StreamId::MAX`, then for stream 1.
#[ntex::test]
async fn server_run_disconnects_on_shutdown() {
    let elapsed = shutdown_idle_connection(true).await;
    assert!(elapsed < Duration::from_secs(1), "{elapsed:?}");

    let elapsed = shutdown_idle_connection(false).await;
    assert!(
        elapsed > Duration::from_millis(1_500) && elapsed < Duration::from_secs(4),
        "{elapsed:?}"
    );
}

/// Shuts down a server connection after its only request, returns how long it took.
async fn shutdown_idle_connection(confirm: bool) -> Duration {
    let (io, peer) = IoTest::create();
    io.remote_buffer_cap(1024 * 1024);
    peer.remote_buffer_cap(1024 * 1024);

    // the shutdown flag is per thread, every test runs on its own thread
    let server = Server::new(async |msg: Message| {
        if let MessageKind::Headers { .. } = msg.kind {
            ServiceConfig::shutdown();
            msg.stream()
                .send_response(StatusCode::OK, HeaderMap::new(), true)
                .unwrap();
        }
        Ok::<_, ()>(())
    });

    let codec = Codec::default();
    let mut buf = BytePages::default();
    let pseudo = frame::PseudoHeaders {
        method: Some(Method::GET),
        scheme: Some("http".into()),
        authority: Some("localhost".into()),
        path: Some("/".into()),
        ..Default::default()
    };
    codec.encode(frame::Settings::default().into(), &mut buf).unwrap();
    let hdrs = frame::Headers::new(1.into(), pseudo, HeaderMap::new(), true);
    codec.encode(hdrs.into(), &mut buf).unwrap();
    peer.write(PREFACE);
    peer.write(buf.freeze());
    let (tx, rx) = ntex::channel::oneshot::channel();
    ntex::rt::spawn(async move {
        let _ = tx.send(server.run(Io::new(io, SharedCfg::default())).await);
    });
    ntex::time::sleep(Millis(100)).await;

    // the flag is checked when the dispatcher is polled, a ping wakes it
    let mut buf = BytePages::default();
    codec.encode(frame::Ping::new([0; 8]).into(), &mut buf).unwrap();
    peer.write(buf.freeze());
    let start = Instant::now();
    ntex::time::sleep(Millis(100)).await;

    let read = || {
        let mut buf = BytesMut::copy_from_slice(peer.read_any());
        let mut frames = Vec::new();
        while let Some(frm) = codec.decode(&mut buf).unwrap() {
            frames.push(frm);
        }
        frames
    };
    let mut frames = read();
    if confirm {
        let payload = frames
            .iter()
            .find_map(|frm| match frm {
                frame::Frame::Ping(ping) if !ping.is_ack() => Some(*ping.payload()),
                _ => None,
            })
            .expect("no ping");
        let mut buf = BytePages::default();
        codec.encode(frame::Ping::pong(payload).into(), &mut buf).unwrap();
        peer.write(buf.freeze());
    }

    ntex::time::timeout(Millis(5_000), rx)
        .await
        .expect("server did not stop")
        .unwrap()
        .unwrap();
    let elapsed = start.elapsed();

    frames.extend(read());
    assert!(
        frames.iter().any(|frm| matches!(
            frm,
            frame::Frame::Headers(hdrs)
                if hdrs.stream_id() == 1 && hdrs.pseudo().status == Some(StatusCode::OK)
        )),
        "{frames:?}"
    );
    let goaways: Vec<_> = frames
        .iter()
        .filter_map(|frm| match frm {
            frame::Frame::GoAway(frm) => Some((frm.reason(), frm.last_stream_id())),
            _ => None,
        })
        .collect();
    assert_eq!(
        goaways,
        [
            (frame::Reason::NO_ERROR, frame::StreamId::MAX),
            (frame::Reason::NO_ERROR, 1.into())
        ]
    );
    elapsed
}

/// STATEMENT: A shutdown does not raise the last stream ID of a `GOAWAY` that is already sent
/// (RFC 9113 §6.8).
///
/// HOW:
/// - From a raw peer, send a request on stream 1 and a `GOAWAY`, which the server answers with
///   its final `GOAWAY`.
/// - Request `ServiceConfig::shutdown` 100ms later while the request is open, wake the server
///   with a `Ping`, then complete the request.
/// - Assert the server returns and its only `GOAWAY` has last stream 1.
#[ntex::test]
async fn shutdown_after_peer_goaway() {
    let (io, peer) = IoTest::create();
    io.remote_buffer_cap(1024 * 1024);
    peer.remote_buffer_cap(1024 * 1024);

    let server = Server::new(async |msg: Message| {
        if let MessageKind::Headers { .. } = msg.kind {
            ntex::time::sleep(Millis(100)).await;
            ServiceConfig::shutdown();
            ntex::time::sleep(Millis(200)).await;
            msg.stream()
                .send_response(StatusCode::OK, HeaderMap::new(), true)
                .unwrap();
        }
        Ok::<_, ()>(())
    });

    let codec = Codec::default();
    let pseudo = frame::PseudoHeaders {
        method: Some(Method::GET),
        scheme: Some("http".into()),
        authority: Some("localhost".into()),
        path: Some("/".into()),
        ..Default::default()
    };
    let mut buf = BytePages::default();
    codec.encode(frame::Settings::default().into(), &mut buf).unwrap();
    let hdrs = frame::Headers::new(1.into(), pseudo, HeaderMap::new(), true);
    codec.encode(hdrs.into(), &mut buf).unwrap();
    codec
        .encode(frame::GoAway::new(frame::Reason::NO_ERROR).into(), &mut buf)
        .unwrap();
    peer.write(PREFACE);
    peer.write(buf.freeze());
    let (tx, rx) = ntex::channel::oneshot::channel();
    ntex::rt::spawn(async move {
        let _ = tx.send(server.run(Io::new(io, SharedCfg::default())).await);
    });
    ntex::time::sleep(Millis(200)).await;

    let mut buf = BytePages::default();
    codec.encode(frame::Ping::new([0; 8]).into(), &mut buf).unwrap();
    peer.write(buf.freeze());
    ntex::time::timeout(Millis(1_000), rx)
        .await
        .expect("server did not stop")
        .unwrap()
        .unwrap();

    let mut buf = BytesMut::copy_from_slice(peer.read_any());
    let mut goaways = Vec::new();
    while let Some(frm) = codec.decode(&mut buf).unwrap() {
        if let frame::Frame::GoAway(frm) = frm {
            goaways.push(frm.last_stream_id());
        }
    }
    assert_eq!(goaways, [1]);
}

/// Serves one connection with `Server::run` or `handle_one2`, sends the preface, a request on
/// stream 1 and then `frm`, and returns the close reason of the connection.
async fn close_reason(
    run: bool,
    publish: impl AsyncFn(Message) -> Result<(), ()> + Clone + 'static,
    frm: frame::Frame,
) -> Option<CloseReason> {
    let (io, peer) = IoTest::create();
    io.remote_buffer_cap(1024 * 1024);
    peer.remote_buffer_cap(1024 * 1024);
    let io = Io::new(io, SharedCfg::default());
    let io_ref = io.get_ref();

    let codec = Codec::default();
    let pseudo = frame::PseudoHeaders {
        method: Some(Method::GET),
        scheme: Some("http".into()),
        authority: Some("localhost".into()),
        path: Some("/".into()),
        ..Default::default()
    };
    let mut buf = BytePages::default();
    codec.encode(frame::Settings::default().into(), &mut buf).unwrap();
    let hdrs = frame::Headers::new(1.into(), pseudo, HeaderMap::new(), true);
    codec.encode(hdrs.into(), &mut buf).unwrap();
    peer.write(PREFACE);
    peer.write(buf.freeze());

    let (tx, rx) = ntex::channel::oneshot::channel();
    ntex::rt::spawn(async move {
        if run {
            let _ = Server::new(publish).run(io).await;
        } else {
            let _ = handle_one2::<(), _>(io.into(), Pipeline::new((), publish), None).await;
        }
        let _ = tx.send(());
    });
    ntex::time::sleep(Millis(100)).await;

    let mut buf = BytePages::default();
    codec.encode(frm, &mut buf).unwrap();
    peer.write(buf.freeze());
    ntex::time::timeout(Millis(1_000), rx)
        .await
        .expect("server did not stop")
        .unwrap();
    io_ref.close_reason()
}

/// STATEMENT: The server reports why it closed a connection, only a peer `GOAWAY` is counted
/// as closed by the peer.
///
/// HOW:
/// - Serve a request with `Server::run` and `handle_one2` while the peer keeps its side open,
///   and check `IoRef::close_reason()` after the server returns.
/// - Send a `GOAWAY` without open streams, overflow the connection send window, and fail the
///   publish call; expect `PeerGone`, `Decoder` and `Service`.
/// - Request `ServiceConfig::shutdown` from the publish call and wake the server with a peer
///   `GOAWAY`, which also ends the shutdown notice; expect `Shutdown`.
#[ntex::test]
async fn server_close_reasons() {
    async fn respond(msg: Message) -> Result<(), ()> {
        if let MessageKind::Headers { .. } = msg.kind {
            msg.stream()
                .send_response(StatusCode::OK, HeaderMap::new(), true)
                .unwrap();
        }
        Ok(())
    }

    for run in [true, false] {
        let frm = frame::GoAway::new(frame::Reason::NO_ERROR);
        let reason = close_reason(run, respond, frm.into()).await;
        assert_eq!(reason, Some(CloseReason::PeerGone));

        let frm = frame::WindowUpdate::new(0.into(), 0x7fff_ffff);
        let reason = close_reason(run, respond, frm.into()).await;
        assert_eq!(reason, Some(CloseReason::Decoder));

        let frm = frame::Ping::new([0; 8]);
        let reason = close_reason(run, async |_| Err(()), frm.into()).await;
        assert_eq!(reason, Some(CloseReason::Service));
    }

    // the shutdown flag is per thread and stays set, every test runs on its own thread
    for run in [true, false] {
        let shutdown = async |msg: Message| {
            ServiceConfig::shutdown();
            respond(msg).await
        };
        let frm = frame::GoAway::new(frame::Reason::NO_ERROR);
        let reason = close_reason(run, shutdown, frm.into()).await;
        assert_eq!(reason, Some(CloseReason::Shutdown));
    }
}

/// STATEMENT: `handle_one` rejects an invalid connection preface before processing requests.
///
/// HOW:
/// - Write 24 zero bytes to an in-memory peer and create publish and acknowledging control
///   pipelines.
/// - Call `handle_one` with boxed I/O and assert it returns `ServerError::Frame` containing
///   `FrameError::InvalidPreface`.
#[ntex::test]
async fn handle_one_rejects_invalid_preface() {
    let (io, peer) = IoTest::create();
    peer.remote_buffer_cap(1024 * 1024);
    peer.write([0; 24]);

    let publish = Pipeline::new((), async |_msg: Message| Ok::<_, ()>(()));
    let control = Pipeline::new((), async |msg: Control<()>| Ok::<_, ()>(msg.ack()));
    let io: IoBoxed = Io::new(io, SharedCfg::default()).into();

    let err = handle_one(io, publish, control).await.unwrap_err();
    assert!(matches!(
        err,
        ServerError::Frame(frame::FrameError::InvalidPreface)
    ));
}
