//! Client pool behavior over in-memory connections.
use std::{
    cell::RefCell,
    future::{Future, poll_fn},
    rc::Rc,
    sync::{Arc, atomic::AtomicUsize, atomic::Ordering},
    task::{Context, Poll, Wake, Waker},
};

use ntex::http::{HeaderMap, Method};
use ntex::io::{Io, IoBoxed, testing::IoTest};
use ntex::service::cfg::SharedCfg;
use ntex::time::{Millis, sleep, timeout};
use ntex::util::{BytePages, Bytes, BytesMut};
use ntex_codec::{Decoder, Encoder};
use ntex_h2::client::{Client, ClientError, SimpleClient};
use ntex_h2::frame::{self, Frame, Reason};
use ntex_h2::{Codec, ConnectionError};
use ntex_net::connect::ConnectError;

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
