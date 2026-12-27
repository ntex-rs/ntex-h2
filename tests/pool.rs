//! Client pool behavior over in-memory connections.
use std::{
    cell::{Cell, RefCell},
    future::{Future, poll_fn},
    rc::Rc,
    sync::{Arc, atomic::AtomicUsize, atomic::Ordering},
    task::{Context, Poll, Wake, Waker},
};

use ntex::http::header::{HeaderName, HeaderValue};
use ntex::http::{HeaderMap, Method};
use ntex::io::{Io, IoBoxed, testing::IoTest};
use ntex::service::{Ctx, Pipeline, Service, cfg::SharedCfg};
use ntex::time::{Millis, Seconds, sleep, timeout};
use ntex::util::{BytePages, Bytes, BytesMut};
use ntex_codec::{Decoder, Encoder};
use ntex_h2::client::{Client, ClientError, Connector, SimpleClient};
use ntex_h2::frame::{self, Frame, Reason};
use ntex_h2::{Codec, ConnectionError, OperationError, ServiceConfig};
use ntex_net::connect::{Connect, ConnectError};

type Peers = Rc<RefCell<Vec<IoTest>>>;

#[derive(Default)]
struct WakeCount(AtomicUsize);

impl Wake for WakeCount {
    fn wake(self: Arc<Self>) {
        self.0.fetch_add(1, Ordering::Relaxed);
    }
}

fn encode(frm: impl Into<Frame>) -> Bytes {
    let mut buf = BytePages::default();
    Codec::default().encode(frm.into(), &mut buf).unwrap();
    buf.freeze()
}

/// Creates an in-memory connection, the raw peer sends `settings`.
fn connect(
    peers: &Peers,
    settings: &frame::Settings,
) -> Result<IoBoxed, ntex_error::Error<ConnectError>> {
    let (cli, srv) = IoTest::create();
    cli.remote_buffer_cap(1024 * 1024);
    srv.remote_buffer_cap(1024 * 1024);
    srv.write(encode(*settings));
    peers.borrow_mut().push(srv);
    Ok(Io::new(cli, SharedCfg::default()).into())
}

fn settings(max_streams: Option<u32>) -> frame::Settings {
    let mut settings = frame::Settings::default();
    settings.set_max_concurrent_streams(max_streams);
    settings
}

async fn wait_for_connections(pool: &Client, num: usize) {
    timeout(Millis(1_000), async {
        while pool.stat_active_connections() != num {
            sleep(Millis(1)).await;
        }
    })
    .await
    .expect("connections were not opened");
}

async fn wait_for_stream_limit(client: &SimpleClient, limit: u32) {
    timeout(Millis(1_000), async {
        while client.max_streams() != Some(limit) {
            sleep(Millis(1)).await;
        }
    })
    .await
    .expect("peer stream limit was not applied");
}

/// Frames sent by the client to a raw peer.
fn client_frames(peer: &IoTest) -> Vec<Frame> {
    let out = peer.read_any();
    let mut buf = BytesMut::copy_from_slice(&out[24..]);
    let codec = Codec::default();
    let mut frames = Vec::new();
    while let Some(frm) = codec.decode(&mut buf).unwrap() {
        frames.push(frm);
    }
    frames
}

/// STATEMENT: Client error conversions preserve protocol failures and classify canceled
/// channels as disconnects.
///
/// HOW:
/// - Convert `ConnectionError::MissingSettings` and assert it remains the payload of
///   `ClientError::Protocol`.
/// - Convert `Canceled` and assert `ClientError::Disconnected`; also construct the default
///   `Connector`.
#[test]
fn client_error_conversions() {
    let err = ClientError::from(ConnectionError::MissingSettings);
    assert!(matches!(
        err,
        ClientError::Protocol(ConnectionError::MissingSettings)
    ));

    let err = ClientError::from(ntex::channel::Canceled);
    assert!(matches!(err, ClientError::Disconnected(_)));

    let _ = ntex_h2::client::Connector::<&'static str, _>::default();
}

/// STATEMENT: A disconnecting connection is replaced and then closed gracefully despite an open
/// stream.
///
/// HOW:
/// - Acquire a client, open a request, and send `GoAway` while keeping the stream open; assert
///   the client is disconnecting.
/// - Acquire another client and assert its ID differs, only it remains active, and two total
///   connections have been created.
/// - Wait for the replaced client to close gracefully.
#[ntex::test]
async fn disconnecting_connection_is_replaced() {
    let peers = Peers::default();
    let (p, s) = (peers.clone(), settings(None));
    let pool = Client::builder("localhost")
        .disconnect_timeout(Millis(100))
        .connector(async move |_| connect(&p, &s))
        .build(SharedCfg::default());

    let client1 = pool.client().await.unwrap();
    client1.ready().await.unwrap();
    assert_eq!(pool.stat_active_connections(), 1);
    let (_snd, _rcv) = client1
        .send(Method::POST, "/".into(), HeaderMap::new(), false)
        .await
        .unwrap();

    // the open stream keeps the connection
    peers.borrow()[0].write(encode(
        frame::GoAway::new(Reason::NO_ERROR).set_last_stream_id(1.into()),
    ));
    sleep(Millis(50)).await;
    assert!(client1.is_disconnecting());

    let client2 = pool.client().await.unwrap();
    assert_ne!(client1.id(), client2.id());
    assert_eq!(pool.stat_active_connections(), 1);
    assert_eq!(pool.stat_total_connections(), 2);
    pool.stat_connections(|cons| {
        assert_eq!(cons.len(), 1);
        assert_eq!(cons[0].id(), client2.id());
    });

    // the replaced connection is closed gracefully
    ntex::time::timeout(Millis(1_000), async {
        while !client1.is_closed() {
            sleep(Millis(10)).await;
        }
    })
    .await
    .expect("connection is not closed");
}

/// STATEMENT: Connections over half their stream capacity are shared once the connection limit
/// is reached.
///
/// HOW:
/// - Configure a pool limit of two connections and peer limits of four streams each.
/// - Acquire clients and keep seven requests open; assert exactly two connections were created
///   and seven streams are active across them.
#[ntex::test]
async fn busy_connections_are_shared() {
    let peers = Peers::default();
    let (p, s) = (peers.clone(), settings(Some(4)));
    let pool = Client::builder("localhost")
        .connection_limit(2)
        .connector(async move |_| connect(&p, &s))
        .build(SharedCfg::default());

    let mut streams = Vec::new();
    for _ in 0..7 {
        let client = pool.client().await.unwrap();
        sleep(Millis(20)).await;
        streams.push(
            client
                .send(Method::POST, "/".into(), HeaderMap::new(), false)
                .await
                .unwrap(),
        );
    }
    assert_eq!(pool.stat_total_connections(), 2);
    let active: u32 = pool.stat_connections(|cons| cons.iter().map(|c| c.active_streams()).sum());
    assert_eq!(active, 7);
}

/// STATEMENT: Pool selection skips zero-capacity connections in both preferred and fallback
/// selection paths.
///
/// HOW:
/// - Create two connections with three-stream limits, then lower the first connection's limit
///   to zero and assert it is not ready.
/// - With zero and then two reservations on the second connection, assert pool acquisition
///   selects only that connection without creating another.
/// - Check reservation counts and assert dropping reservations restores the second connection
///   to zero active streams.
#[ntex::test]
async fn zero_capacity_connection_is_skipped() {
    let peers = Peers::default();
    let (p, s) = (peers.clone(), settings(Some(3)));
    let pool = Client::builder("localhost")
        .minconn(2)
        .connection_limit(2)
        .connector(async move |_| connect(&p, &s))
        .build(SharedCfg::default());

    let client1 = pool.client().await.unwrap();
    wait_for_connections(&pool, 2).await;
    let client2 = pool.stat_connections(|cons| cons[1].clone());
    peers.borrow()[0].write(encode(settings(Some(0))));
    wait_for_stream_limit(&client1, 0).await;
    wait_for_stream_limit(&client2, 3).await;
    assert!(!client1.is_ready());

    let mut reservations = Vec::new();
    for active in [0, 2] {
        // Exercise both the preferred path and the ready-connection fallback.
        while reservations.len() < active {
            reservations.push(client2.reserve().unwrap());
        }
        let selected = timeout(Millis(1_000), pool.client()).await.unwrap().unwrap();
        assert_eq!(selected.id(), client2.id());
        assert_eq!(selected.active_streams() as usize, active);
        assert_eq!(client1.active_streams(), 0);
        assert_eq!(pool.stat_total_connections(), 2);
    }
    drop(reservations);
    assert_eq!(client2.active_streams(), 0);
}

/// STATEMENT: A zero-capacity connection causes the pool to open another connection when the
/// limit allows it.
///
/// HOW:
/// - Acquire a connection from a pool limited to two, then lower that connection's advertised
///   stream limit to zero.
/// - Acquire again and assert a different client ID, two active and total connections, and a
///   ready replacement with a one-stream limit.
#[ntex::test]
async fn zero_capacity_connection_opens_another() {
    let peers = Peers::default();
    let (p, s) = (peers.clone(), settings(Some(1)));
    let pool = Client::builder("localhost")
        .connection_limit(2)
        .connector(async move |_| connect(&p, &s))
        .build(SharedCfg::default());

    let client1 = pool.client().await.unwrap();
    peers.borrow()[0].write(encode(settings(Some(0))));
    wait_for_stream_limit(&client1, 0).await;

    let client2 = timeout(Millis(1_000), pool.client()).await.unwrap().unwrap();
    assert_ne!(client1.id(), client2.id());
    assert_eq!(pool.stat_total_connections(), 2);
    assert_eq!(pool.stat_active_connections(), 2);
    wait_for_stream_limit(&client2, 1).await;
    assert!(client2.is_ready());
}

/// STATEMENT: A pool at its connection limit waits for settings to restore stream capacity.
///
/// HOW:
/// - Use a single-connection pool, lower its stream limit to zero, and assert the pool is not
///   ready and acquisition remains pending.
/// - Restore a one-stream limit and assert the pending acquisition returns the original client
///   without opening another connection.
/// - Reserve its capacity and assert the pool becomes unready, then drop the reservation and
///   assert readiness returns.
#[ntex::test]
async fn zero_capacity_connection_waits_for_settings() {
    let peers = Peers::default();
    let (p, s) = (peers.clone(), settings(Some(1)));
    let pool = Client::builder("localhost")
        .connection_limit(1)
        .connector(async move |_| connect(&p, &s))
        .build(SharedCfg::default());

    let client = pool.client().await.unwrap();
    peers.borrow()[0].write(encode(settings(Some(0))));
    wait_for_stream_limit(&client, 0).await;
    assert!(!pool.is_ready());

    let mut waiting = Box::pin(pool.client());
    poll_fn(|cx| {
        assert!(waiting.as_mut().poll(cx).is_pending());
        Poll::Ready(())
    })
    .await;
    assert_eq!(pool.stat_total_connections(), 1);

    peers.borrow()[0].write(encode(settings(Some(1))));
    let selected = timeout(Millis(1_000), waiting).await.unwrap().unwrap();
    assert_eq!(selected.id(), client.id());
    assert_eq!(pool.stat_total_connections(), 1);
    let reservation = selected.reserve().unwrap();
    assert_eq!(client.active_streams(), 1);
    assert!(!pool.is_ready());
    drop(reservation);
    assert_eq!(client.active_streams(), 0);
    assert!(pool.is_ready());
}

/// STATEMENT: Canceling a pool waiter transfers its notification to the next waiter without
/// waking later waiters.
///
/// HOW:
/// - Exhaust a one-stream connection and queue three waiters, varying whether the first uses
///   `ready` or `client` and whether it is notified before cancellation.
/// - Cancel the first waiter and release capacity; assert only the second waiter wakes and it
///   receives the original client.
/// - Reserve the second waiter's capacity and assert acquisition does not wake the third;
///   release it and assert the third wakes and reuses the sole connection.
#[ntex::test]
async fn cancelled_waiter_passes_notification() {
    for ready in [false, true] {
        for notified in [false, true] {
            let peers = Peers::default();
            let (p, s) = (peers.clone(), settings(Some(1)));
            let pool = Client::builder("localhost")
                .connection_limit(1)
                .connector(async move |_| connect(&p, &s))
                .build(SharedCfg::default());
            let client = pool.client().await.unwrap();
            wait_for_stream_limit(&client, 1).await;
            let reservation = client.reserve().unwrap();

            let mut first = Box::pin(async {
                if ready {
                    pool.ready().await;
                } else {
                    pool.client().await.unwrap();
                }
            });
            let second_wakes = Arc::new(WakeCount::default());
            let third_wakes = Arc::new(WakeCount::default());
            let second_waker = Waker::from(second_wakes.clone());
            let third_waker = Waker::from(third_wakes.clone());
            let mut second = Box::pin(pool.client());
            let mut third = Box::pin(pool.client());
            assert!(
                first
                    .as_mut()
                    .poll(&mut Context::from_waker(Waker::noop()))
                    .is_pending()
            );
            assert!(
                second
                    .as_mut()
                    .poll(&mut Context::from_waker(&second_waker))
                    .is_pending()
            );
            assert!(
                third
                    .as_mut()
                    .poll(&mut Context::from_waker(&third_waker))
                    .is_pending()
            );

            if notified {
                drop(reservation);
                assert_eq!(second_wakes.0.load(Ordering::Relaxed), 0);
                drop(first);
            } else {
                drop(first);
                assert_eq!(second_wakes.0.load(Ordering::Relaxed), 0);
                drop(reservation);
            }
            assert!(pool.is_ready());
            assert!(second_wakes.0.load(Ordering::Relaxed) > 0);
            assert_eq!(third_wakes.0.load(Ordering::Relaxed), 0);

            let selected = timeout(Millis(1_000), second).await.unwrap().unwrap();
            assert_eq!(selected.id(), client.id());
            let reservation = selected.reserve().unwrap();
            // Successful acquisition must not pass its notification on.
            assert_eq!(third_wakes.0.load(Ordering::Relaxed), 0);
            drop(reservation);
            assert!(third_wakes.0.load(Ordering::Relaxed) > 0);
            let selected = timeout(Millis(1_000), third).await.unwrap().unwrap();
            assert_eq!(selected.id(), client.id());
            assert_eq!(pool.stat_total_connections(), 1);
        }
    }
}

/// STATEMENT: Completing a pool readiness waiter passes the available-capacity notification to
/// an acquisition waiter.
///
/// HOW:
/// - Exhaust a single-connection pool, then poll `ready` and `client` waiters to pending.
/// - Release the reservation and assert the acquisition waiter has not yet woken.
/// - Complete the readiness waiter, assert acquisition wakes, and verify it returns the
///   original client.
#[ntex::test]
async fn ready_waiter_passes_notification_on_completion() {
    let peers = Peers::default();
    let (p, s) = (peers.clone(), settings(Some(1)));
    let pool = Client::builder("localhost")
        .connection_limit(1)
        .connector(async move |_| connect(&p, &s))
        .build(SharedCfg::default());
    let client = pool.client().await.unwrap();
    wait_for_stream_limit(&client, 1).await;
    let reservation = client.reserve().unwrap();

    let mut ready = Box::pin(pool.ready());
    let mut waiting = Box::pin(pool.client());
    let wakes = Arc::new(WakeCount::default());
    let waker = Waker::from(wakes.clone());
    assert!(
        ready
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
            .is_pending()
    );
    assert!(
        waiting
            .as_mut()
            .poll(&mut Context::from_waker(&waker))
            .is_pending()
    );
    drop(reservation);
    assert_eq!(wakes.0.load(Ordering::Relaxed), 0);
    timeout(Millis(1_000), ready).await.unwrap();
    assert!(wakes.0.load(Ordering::Relaxed) > 0);
    let selected = timeout(Millis(1_000), waiting).await.unwrap().unwrap();
    assert_eq!(selected.id(), client.id());
}

/// STATEMENT: A full connection that starts disconnecting no longer counts toward the
/// connection limit, so a readiness waiter completes and wakes the acquisition waiter queued
/// behind it, which opens a replacement connection.
///
/// HOW:
/// - Reserve the only stream of a single-connection pool and assert the pool is not ready.
/// - Poll `ready` and `client` waiters to pending, then let the peer send `GoAway` and wait
///   until the connection is disconnecting while the reservation keeps it open.
/// - Assert the pool is ready, the readiness waiter completes and the acquisition waiter is
///   woken and receives a second connection.
#[ntex::test]
async fn disconnecting_connection_wakes_waiters() {
    let peers = Peers::default();
    let (p, s) = (peers.clone(), settings(Some(1)));
    let pool = Client::builder("localhost")
        .connection_limit(1)
        .connector(async move |_| connect(&p, &s))
        .build(SharedCfg::default());
    let client = pool.client().await.unwrap();
    wait_for_stream_limit(&client, 1).await;
    let _reservation = client.reserve().unwrap();
    assert!(!pool.is_ready());

    let mut ready = Box::pin(pool.ready());
    let mut waiting = Box::pin(pool.client());
    let wakes = Arc::new(WakeCount::default());
    let waker = Waker::from(wakes.clone());
    assert!(
        ready
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
            .is_pending()
    );
    assert!(
        waiting
            .as_mut()
            .poll(&mut Context::from_waker(&waker))
            .is_pending()
    );

    peers.borrow()[0].write(encode(frame::GoAway::new(Reason::NO_ERROR)));
    timeout(Millis(1_000), async {
        while !client.is_disconnecting() {
            sleep(Millis(1)).await;
        }
    })
    .await
    .expect("connection is not disconnecting");
    assert!(pool.is_ready());
    timeout(Millis(1_000), ready).await.unwrap();
    assert!(wakes.0.load(Ordering::Relaxed) > 0);
    let selected = timeout(Millis(1_000), waiting).await.unwrap().unwrap();
    assert_ne!(selected.id(), client.id());
    assert_eq!(pool.stat_total_connections(), 2);
}

/// STATEMENT: A full connection closed locally no longer counts toward the connection limit, so
/// a queued acquisition is woken and opens a replacement connection.
///
/// HOW:
/// - Reserve the only stream of a single-connection pool and poll `client` to pending.
/// - Call `close` on the connection while the reservation keeps it open, and assert the pool is
///   ready.
/// - Assert the queued acquisition completes with a second connection instead of stalling.
#[ntex::test]
async fn closed_connection_wakes_waiters() {
    let peers = Peers::default();
    let (p, s) = (peers.clone(), settings(Some(1)));
    let pool = Client::builder("localhost")
        .connection_limit(1)
        .connector(async move |_| connect(&p, &s))
        .build(SharedCfg::default());
    let client = pool.client().await.unwrap();
    wait_for_stream_limit(&client, 1).await;
    let _reservation = client.reserve().unwrap();
    assert!(!pool.is_ready());

    let mut waiting = Box::pin(pool.client());
    poll_fn(|cx| {
        assert!(waiting.as_mut().poll(cx).is_pending());
        Poll::Ready(())
    })
    .await;

    client.close();
    assert!(pool.is_ready());
    let selected = timeout(Millis(1_000), waiting)
        .await
        .expect("acquisition stalled")
        .unwrap();
    assert_ne!(selected.id(), client.id());
    assert_eq!(pool.stat_total_connections(), 2);
}

/// STATEMENT: A stream limit increase that frees several slots wakes a queued request for each
/// slot.
///
/// HOW:
/// - Lower the stream limit of a single-connection pool to zero and poll two `send` futures to
///   pending.
/// - Raise the limit to two with one settings notification.
/// - Assert both requests complete on the original connection without opening another one.
#[ntex::test]
async fn stream_limit_increase_wakes_queued_requests() {
    let peers = Peers::default();
    let (p, s) = (peers.clone(), settings(Some(1)));
    let pool = Client::builder("localhost")
        .connection_limit(1)
        .connector(async move |_| connect(&p, &s))
        .build(SharedCfg::default());
    let client = pool.client().await.unwrap();
    peers.borrow()[0].write(encode(settings(Some(0))));
    wait_for_stream_limit(&client, 0).await;

    let mut first = Box::pin(pool.send(Method::GET, "/".into(), HeaderMap::new(), true));
    let mut second = Box::pin(pool.send(Method::GET, "/".into(), HeaderMap::new(), true));
    poll_fn(|cx| {
        assert!(first.as_mut().poll(cx).is_pending());
        assert!(second.as_mut().poll(cx).is_pending());
        Poll::Ready(())
    })
    .await;

    peers.borrow()[0].write(encode(settings(Some(2))));
    let (first, second) =
        ntex::util::join(timeout(Millis(1_000), first), timeout(Millis(1_000), second)).await;
    let _first = first.expect("first request stalled").unwrap();
    let _second = second.expect("second request stalled").unwrap();
    assert_eq!(client.active_streams(), 2);
    assert_eq!(pool.stat_total_connections(), 1);
}

/// STATEMENT: Without a peer stream limit, the configured pool stream limit determines
/// connection selection.
///
/// HOW:
/// - Create two connections whose peer settings omit the stream limit, with either no pool
///   override or `max_streams(2)`.
/// - Open two requests on the first client and assert two connections exist and its peer limit
///   remains unset.
/// - Acquire again and assert the first client is reused without an override but a different
///   client is chosen with the override.
#[ntex::test]
async fn pool_max_streams() {
    for (limit, same) in [(None, true), (Some(2), false)] {
        let peers = Peers::default();
        let (p, s) = (peers.clone(), settings(None));
        let builder = Client::builder("localhost").minconn(2);
        let builder = if let Some(limit) = limit {
            builder.max_streams(limit)
        } else {
            builder
        };
        let pool = builder
            .connector(async move |_| connect(&p, &s))
            .build(SharedCfg::default());

        let client1 = pool.client().await.unwrap();
        sleep(Millis(20)).await;
        assert_eq!(pool.stat_total_connections(), 2);
        assert_eq!(client1.max_streams(), None);
        let _s1 = client1
            .send(Method::POST, "/".into(), HeaderMap::new(), false)
            .await
            .unwrap();
        let _s2 = client1
            .send(Method::POST, "/".into(), HeaderMap::new(), false)
            .await
            .unwrap();

        let client2 = pool.client().await.unwrap();
        assert_eq!(client1.id() == client2.id(), same, "{limit:?}");
    }
}

/// STATEMENT: Skipping unknown streams turns invalid stream frames into stream resets instead
/// of connection errors.
///
/// HOW:
/// - Run pools with and without `skip_unknown_streams`, then send `WindowUpdate` for unknown
///   stream 11.
/// - With skipping enabled, assert the client stays open and sends `Reset` for stream 11 with
///   `Reason::STREAM_CLOSED`.
/// - Without skipping, assert the client closes and sends `GoAway` with
///   `Reason::PROTOCOL_ERROR`.
#[ntex::test]
async fn skip_unknown_streams() {
    for skip in [false, true] {
        let peers = Peers::default();
        let (p, s) = (peers.clone(), settings(None));
        let builder = Client::builder("localhost");
        let builder = if skip { builder.skip_unknown_streams() } else { builder };
        let pool = builder
            .connector(async move |_| connect(&p, &s))
            .build(SharedCfg::default());

        let client = pool.client().await.unwrap();
        sleep(Millis(20)).await;
        peers.borrow()[0].write(encode(frame::WindowUpdate::new(11.into(), 1)));
        sleep(Millis(50)).await;

        let frames = client_frames(&peers.borrow()[0]);
        if skip {
            assert!(!client.is_closed());
            assert!(
                frames.iter().any(|frm| matches!(
                    frm,
                    Frame::Reset(rst) if rst.stream_id() == 11 && rst.reason() == Reason::STREAM_CLOSED
                )),
                "{frames:?}"
            );
        } else {
            assert!(client.is_closed());
            assert!(
                frames.iter().any(|frm| matches!(
                    frm,
                    Frame::GoAway(frm) if frm.reason() == Reason::PROTOCOL_ERROR
                )),
                "{frames:?}"
            );
        }
    }
}

/// STATEMENT: A request rejected by the selected connection is returned from `Client::send` as
/// the operation error that caused it.
///
/// HOW:
/// - Let the peer advertise a ten-stream limit and a 64-byte `SETTINGS_MAX_HEADER_LIST_SIZE`,
///   and wait for the stream limit to apply.
/// - Send a request through the pool with a 100-byte header value.
/// - Assert the error is `ClientError::Operation` with `OperationError::HeaderListTooLarge`
///   and a limit of 64, and the connection stays open with no active streams.
#[ntex::test]
async fn pool_send_returns_operation_error() {
    let mut settings = settings(Some(10));
    settings.set_max_header_list_size(Some(64));
    let peers = Peers::default();
    let p = peers.clone();
    let pool = Client::builder("localhost")
        .connector(async move |_| connect(&p, &settings))
        .build(SharedCfg::default());
    let client = pool.client().await.unwrap();
    wait_for_stream_limit(&client, 10).await;

    let mut headers = HeaderMap::new();
    headers.insert(
        HeaderName::from_static("x-large"),
        HeaderValue::from_str(&"a".repeat(100)).unwrap(),
    );
    let err = pool
        .send(Method::GET, "/".into(), headers, true)
        .await
        .unwrap_err();
    assert!(
        matches!(
            *err,
            ClientError::Operation(OperationError::HeaderListTooLarge { max: 64, .. })
        ),
        "{err:?}"
    );
    assert!(!client.is_closed());
    assert_eq!(client.active_streams(), 0);
}

/// STATEMENT: A closed connection is removed from the pool and no longer counts toward the
/// connection limit.
///
/// HOW:
/// - Acquire the only connection of a single-connection pool, call `force_close` and wait
///   until it is closed.
/// - Acquire again within one second and assert a different client is returned, two
///   connections were created in total, and the pool tracks only the new one.
#[ntex::test]
async fn closed_connection_is_removed() {
    let peers = Peers::default();
    let (p, s) = (peers.clone(), settings(None));
    let pool = Client::builder("localhost")
        .connection_limit(1)
        .connector(async move |_| connect(&p, &s))
        .build(SharedCfg::default());
    let client1 = pool.client().await.unwrap();
    client1.force_close();
    timeout(Millis(1_000), async {
        while !client1.is_closed() {
            sleep(Millis(1)).await;
        }
    })
    .await
    .expect("connection is not closed");

    let client2 = timeout(Millis(1_000), pool.client())
        .await
        .expect("closed connection blocks the pool")
        .unwrap();
    assert_ne!(client1.id(), client2.id());
    assert_eq!(pool.stat_total_connections(), 2);
    pool.stat_connections(|cons| {
        assert_eq!(cons.len(), 1);
        assert_eq!(cons[0].id(), client2.id());
    });
}

/// STATEMENT: Requests that arrive while the pool opens its first connection wait for that
/// attempt and share the new connection instead of failing or opening another.
///
/// HOW:
/// - Use a connector that sleeps 50ms before connecting, and poll a first acquisition so it
///   starts connecting.
/// - Start a second acquisition while the attempt is in progress, then await both within one
///   second.
/// - Assert both return the same client, the connector ran once and one connection exists.
#[ntex::test]
async fn waiter_shares_connection_being_opened() {
    let peers = Peers::default();
    let (p, s) = (peers.clone(), settings(None));
    let pool = Client::builder("localhost")
        .connector(async move |_| {
            sleep(Millis(50)).await;
            connect(&p, &s)
        })
        .build(SharedCfg::default());

    let mut first = Box::pin(pool.client());
    poll_fn(|cx| {
        assert!(first.as_mut().poll(cx).is_pending());
        Poll::Ready(())
    })
    .await;
    let (first, second) = timeout(Millis(1_000), ntex::util::join(first, pool.client()))
        .await
        .expect("acquisition stalled");
    assert_eq!(first.unwrap().id(), second.unwrap().id());
    assert_eq!(peers.borrow().len(), 1);
    assert_eq!(pool.stat_total_connections(), 1);
}

/// STATEMENT: A failed connection attempt fails every request that waits for it, and the next
/// request makes a new attempt.
///
/// HOW:
/// - Use a connector that never completes its first attempt, with a 50ms connection timeout,
///   and start ten acquisitions and one readiness waiter.
/// - Assert all acquisitions fail with `ClientError::HandshakeTimeout` after one attempt and
///   one connection error, and the readiness waiter completes.
/// - Acquire again and assert the second attempt succeeds.
#[ntex::test]
async fn failed_attempt_fails_all_waiters() {
    let peers = Peers::default();
    let attempts = Rc::new(Cell::new(0));
    let (p, s, a) = (peers.clone(), settings(None), attempts.clone());
    let pool = Client::builder("localhost")
        .connect_timeout(Millis(50))
        .connector(async move |_| {
            a.set(a.get() + 1);
            if a.get() == 1 {
                std::future::pending::<()>().await;
            }
            connect(&p, &s)
        })
        .build(SharedCfg::default());

    let requests = ntex::util::join_all((0..10).map(|_| pool.client()));
    let (results, ()) = timeout(Millis(1_000), ntex::util::join(requests, pool.ready()))
        .await
        .expect("waiters stalled");
    for res in results {
        let err = res.unwrap_err();
        assert!(matches!(*err, ClientError::HandshakeTimeout), "{err:?}");
    }
    assert_eq!(attempts.get(), 1);
    assert_eq!(pool.stat_connect_errors(), 1);

    pool.client().await.unwrap();
    assert_eq!(attempts.get(), 2);
}

/// STATEMENT: While a connection is at its stream limit, a failed attempt fails only the request
/// that made it, and a waiting request can still get a released stream.
///
/// HOW:
/// - Reserve the only stream of the first connection. The connector fails the second attempt
///   after 50ms and never completes the third.
/// - Start three acquisitions and assert the first one fails with `ClientError::Connect`, and
///   a third attempt is made.
/// - Release the stream and assert the last acquisition gets the first connection, without a
///   fourth attempt.
#[ntex::test]
async fn failed_attempt_keeps_waiters_of_full_connection() {
    let peers = Peers::default();
    let attempts = Rc::new(Cell::new(0));
    let (p, s, a) = (peers.clone(), settings(Some(1)), attempts.clone());
    let pool = Client::builder("localhost")
        .connect_timeout(Millis::ZERO)
        .connector(async move |_| {
            a.set(a.get() + 1);
            match a.get() {
                1 => connect(&p, &s),
                2 => {
                    sleep(Millis(50)).await;
                    Err(ConnectError::NoRecords.into())
                }
                _ => std::future::pending().await,
            }
        })
        .build(SharedCfg::default());

    let client = pool.client().await.unwrap();
    wait_for_stream_limit(&client, 1).await;
    let stream = client.reserve().unwrap();

    let [first, _second, third] = [(); 3].map(|()| {
        let pool = pool.clone();
        ntex::rt::spawn(async move { pool.client().await })
    });
    let err = timeout(Millis(1_000), first)
        .await
        .expect("attempt stalled")
        .unwrap()
        .unwrap_err();
    assert!(
        matches!(*err, ClientError::Connect(ConnectError::NoRecords)),
        "{err:?}"
    );
    sleep(Millis(20)).await;
    assert_eq!(attempts.get(), 3);

    drop(stream);
    let selected = timeout(Millis(1_000), third)
        .await
        .expect("released stream was not used")
        .unwrap()
        .unwrap();
    assert_eq!(selected.id(), client.id());
    assert_eq!(attempts.get(), 3);
}

/// STATEMENT: Requests of a failed connection attempt use a connection that became ready during
/// the attempt.
///
/// HOW:
/// - Reserve the only stream of the first connection. The connector fails later attempts after
///   50ms.
/// - Start three acquisitions, then release the stream while the attempt is in progress.
/// - Assert all of them return the first connection and the attempt failed.
#[ntex::test]
async fn failed_attempt_uses_ready_connection() {
    let peers = Peers::default();
    let (p, s) = (peers.clone(), settings(Some(1)));
    let pool = Client::builder("localhost")
        .connector(async move |_| {
            if p.borrow().is_empty() {
                return connect(&p, &s);
            }
            sleep(Millis(50)).await;
            Err(ConnectError::NoRecords.into())
        })
        .build(SharedCfg::default());

    let client = pool.client().await.unwrap();
    wait_for_stream_limit(&client, 1).await;
    let stream = client.reserve().unwrap();

    let requests = ntex::util::join_all((0..3).map(|_| pool.client()));
    let release = async {
        sleep(Millis(10)).await;
        assert_eq!(pool.stat_connect_errors(), 0);
        drop(stream);
    };
    let (results, ()) = timeout(Millis(1_000), ntex::util::join(requests, release))
        .await
        .expect("acquisition stalled");
    for res in results {
        assert_eq!(res.unwrap().id(), client.id());
    }
    assert_eq!(pool.stat_connect_errors(), 1);
}

/// STATEMENT: Below `minconn`, requests use a ready connection at once, and each opens at most
/// one missing connection in the background.
///
/// HOW:
/// - Use `minconn(2)` and a connector that never completes its second attempt, with a 100ms
///   connection timeout.
/// - Acquire ten times and assert all acquisitions return the first connection while the second
///   attempt is still in progress.
/// - After that attempt times out, acquire again and assert the first connection is returned and
///   a third attempt opens the second connection.
/// - Acquire once more and assert no further attempt is made.
#[ntex::test]
async fn missing_connection_is_opened_in_background() {
    let peers = Peers::default();
    let attempts = Rc::new(Cell::new(0));
    let (p, s, a) = (peers.clone(), settings(None), attempts.clone());
    let pool = Client::builder("localhost")
        .minconn(2)
        .connect_timeout(Millis(100))
        .connector(async move |_| {
            a.set(a.get() + 1);
            if a.get() == 2 {
                std::future::pending::<()>().await;
            }
            connect(&p, &s)
        })
        .build(SharedCfg::default());

    let client = pool.client().await.unwrap();
    for _ in 0..10 {
        assert_eq!(pool.client().await.unwrap().id(), client.id());
    }
    sleep(Millis(10)).await;
    assert_eq!(attempts.get(), 2);
    assert_eq!(pool.stat_connect_errors(), 0);

    timeout(Millis(1_000), async {
        while pool.stat_connect_errors() == 0 {
            sleep(Millis(5)).await;
        }
    })
    .await
    .expect("attempt did not time out");
    assert_eq!(attempts.get(), 2);

    assert_eq!(pool.client().await.unwrap().id(), client.id());
    wait_for_connections(&pool, 2).await;
    assert_eq!(attempts.get(), 3);

    pool.client().await.unwrap();
    sleep(Millis(10)).await;
    assert_eq!(attempts.get(), 3);
}

/// Fails host `unresolved`, never completes other hosts and counts `shutdown` calls.
#[derive(Debug)]
struct TestConnector(Rc<Cell<usize>>);

impl Service<SharedCfg, Connect<&'static str>> for TestConnector {
    type Res = IoBoxed;
    type Error = ntex_error::Error<ConnectError>;

    async fn call(
        &self,
        req: Connect<&'static str>,
        _: Ctx<'_, Self, SharedCfg>,
    ) -> Result<IoBoxed, Self::Error> {
        match req.host() {
            "unresolved" => Err(ConnectError::Unresolved.into()),
            _ => std::future::pending().await,
        }
    }

    async fn shutdown(&self, _: Ctx<'_, Self, SharedCfg>) {
        self.0.set(self.0.get() + 1);
    }
}

/// STATEMENT: `Connector` maps a transport failure and a stalled transport to `ClientError`, and
/// forwards `shutdown` to the transport connector.
///
/// HOW:
/// - Use `TestConnector`, which fails `unresolved` with `ConnectError::Unresolved` and never
///   completes other hosts, with a one-second handshake timeout.
/// - Assert `unresolved` fails with `ClientError::Connect(ConnectError::Unresolved)`, and
///   `stalled` fails with `ClientError::HandshakeTimeout`.
/// - Shut down the pipeline and assert `TestConnector` was shut down once.
#[ntex::test]
async fn connector_errors_and_shutdown() {
    let shutdown = Rc::new(Cell::new(0));
    let cfg = SharedCfg::new("CONNECTOR")
        .add(ServiceConfig::new().set_handshake_timeout(Seconds(1)))
        .build();
    let connector = Pipeline::new(cfg, Connector::new().connector(TestConnector(shutdown.clone())));

    let err = connector.call("unresolved").await.unwrap_err();
    assert!(
        matches!(*err, ClientError::Connect(ConnectError::Unresolved)),
        "{err:?}"
    );

    let err = timeout(Millis(3_000), connector.call("stalled"))
        .await
        .expect("handshake timeout is not applied")
        .unwrap_err();
    assert!(matches!(*err, ClientError::HandshakeTimeout), "{err:?}");

    assert_eq!(shutdown.get(), 0);
    connector.shutdown().await;
    assert_eq!(shutdown.get(), 1);
}
