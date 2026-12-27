//! Connection level protocol handling over an in-memory transport.
use std::{cell::Cell, rc::Rc};

use ntex::channel::{condition::Condition, mpsc, oneshot};
use ntex::error::Error;
use ntex::http::{HeaderMap, Method, StatusCode};
use ntex::io::{Io, IoConfig, testing::IoTest};
use ntex::service::{cfg::SharedCfg, fn_factory};
use ntex::time::{Millis, Seconds, sleep, timeout};
use ntex::util::{Bytes, BytesMut, inflight::InFlightService};
use ntex_codec::Decoder;
use ntex_h2::control::Reason as CtlReason;
use ntex_h2::frame::{self, Frame, Reason, StreamId};
use ntex_h2::{
    Codec, Control, ControlAck, Message, MessageKind, OperationError, ServiceConfig, StreamEof,
    StreamError, StreamRef, server,
};

const PREFACE: &[u8; 24] = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n";
const ACK: u8 = 0x1;
const END_STREAM: u8 = 0x1;
const END_HEADERS: u8 = 0x4;
const PRIORITY: u8 = 0x20;

/// `:method: GET`, `:scheme: http`, `:path: /`
const REQUEST: [u8; 3] = [0x82, 0x86, 0x84];

fn raw_frame(kind: u8, flags: u8, stream_id: u32, payload: &[u8]) -> Vec<u8> {
    let len = payload.len();
    let mut buf = vec![(len >> 16) as u8, (len >> 8) as u8, len as u8, kind, flags];
    buf.extend_from_slice(&stream_id.to_be_bytes());
    buf.extend_from_slice(payload);
    buf
}

/// HEADERS frame that depends on its own stream.
fn self_dependent_headers(id: u32) -> Vec<u8> {
    let mut payload = id.to_be_bytes().to_vec();
    payload.push(16);
    payload.extend_from_slice(&REQUEST);
    raw_frame(1, END_HEADERS | END_STREAM | PRIORITY, id, &payload)
}

fn request(id: u32, path: &str, eos: bool) -> Frame {
    let pseudo = frame::PseudoHeaders {
        method: Some(Method::GET),
        scheme: Some("http".into()),
        authority: Some("localhost".into()),
        path: Some(path.into()),
        ..Default::default()
    };
    frame::Headers::new(id.into(), pseudo, HeaderMap::new(), eos).into()
}

struct Peer {
    io: Io,
    codec: Codec,
    peer: IoTest,
    events: mpsc::Receiver<String>,
    disconnects: mpsc::Receiver<String>,
    held: mpsc::Receiver<StreamRef>,
    done: oneshot::Receiver<()>,
}

impl Peer {
    fn write(&self, buf: &[u8]) {
        let _ = self.io.with_write_src(|dst| dst.extend_from_slice(buf));
    }

    async fn send(&self, frm: impl Into<Frame>) {
        self.io.send(frm.into(), &self.codec).await.unwrap();
    }

    /// Next frame that is not part of connection setup.
    async fn recv(&self) -> Option<Frame> {
        timeout(Millis(3_000), async {
            loop {
                match self.io.recv(&self.codec).await {
                    Ok(Some(Frame::Settings(_) | Frame::WindowUpdate(_))) => {}
                    Ok(frm) => return frm,
                    Err(_) => return None,
                }
            }
        })
        .await
        .expect("no frame")
    }

    async fn goaway(&self) -> frame::GoAway {
        match self.recv().await {
            Some(Frame::GoAway(frm)) => frm,
            frm => panic!("expected GOAWAY: {frm:?}"),
        }
    }

    async fn reset(&self) -> frame::Reset {
        match self.recv().await {
            Some(Frame::Reset(frm)) => frm,
            frm => panic!("expected RST_STREAM: {frm:?}"),
        }
    }

    async fn ping(&self) {
        self.send(frame::Ping::new(*b"pingpong")).await;
        match self.recv().await {
            Some(Frame::Ping(ping)) => {
                assert!(ping.is_ack());
                assert_eq!(ping.payload(), b"pingpong");
            }
            frm => panic!("expected PING ack: {frm:?}"),
        }
    }

    async fn event(&self) -> String {
        timeout(Millis(3_000), self.events.recv())
            .await
            .expect("no control event")
            .unwrap()
    }

    /// Next `Disconnect` notification of an open stream.
    async fn disconnected(&self) -> String {
        timeout(Millis(3_000), self.disconnects.recv())
            .await
            .expect("stream is not disconnected")
            .unwrap()
    }

    async fn held(&self) -> StreamRef {
        timeout(Millis(3_000), self.held.recv())
            .await
            .expect("no held stream")
            .unwrap()
    }

    async fn stopped(self) {
        timeout(Millis(3_000), self.done)
            .await
            .expect("server did not stop")
            .unwrap();
    }
}

/// Starts a server, the peer is handshaken already.
///
/// The control service reports events, `over` replaces the GOAWAY reason
/// for errors. Requests for `/hold` are passed to the peer unanswered, the
/// handler of `/hang` never completes.
async fn start(cfg: SharedCfg, over: Option<Reason>) -> Peer {
    let peer = connect(cfg, over);
    peer.write(PREFACE);
    peer.send(frame::Settings::default()).await;
    peer.send(frame::Settings::ack()).await;
    peer
}

/// Starts a server like [`start`], without sending the client preface.
fn connect(cfg: SharedCfg, over: Option<Reason>) -> Peer {
    let (cli, srv) = IoTest::create();
    cli.remote_buffer_cap(1024 * 1024);
    srv.remote_buffer_cap(1024 * 1024);

    let (tx, events) = mpsc::channel();
    let (dis_tx, disconnects) = mpsc::channel();
    let (held_tx, held) = mpsc::channel();
    let (done_tx, done) = oneshot::channel();
    ntex::rt::spawn(async move {
        let _ = server::Server::new(async move |msg: Message| {
            let pseudo = match &msg.kind {
                MessageKind::Headers { pseudo, .. } => pseudo,
                MessageKind::Disconnect(err) => {
                    let res = msg.stream().send_response(StatusCode::OK, HeaderMap::new(), true);
                    let _ = dis_tx.send(format!("{err:?} {res:?}"));
                    return Ok(());
                }
                _ => return Ok(()),
            };
            match pseudo.path.as_ref().map(AsRef::as_ref) {
                Some("/fail") => Err(()),
                Some("/big") => {
                    let stream = msg.stream();
                    stream
                        .send_response(StatusCode::OK, HeaderMap::new(), false)
                        .unwrap();
                    stream
                        .send_payload(Bytes::from(vec![b'x'; 40_000]), true)
                        .await
                        .unwrap();
                    Ok(())
                }
                Some("/open") => Ok(()),
                Some("/hold") => {
                    let _ = held_tx.send(msg.stream().clone());
                    Ok(())
                }
                Some("/hang") => std::future::pending().await,
                _ => {
                    msg.stream()
                        .send_response(StatusCode::OK, HeaderMap::new(), true)
                        .unwrap();
                    Ok(())
                }
            }
        })
        .control(async move |msg: Control<()>| {
            let Control::Disconnect(mut reason) = msg else {
                return Ok::<_, ()>(msg.ack());
            };
            let event = match &mut reason {
                CtlReason::Error(e) => format!("error: {:?}", e.get_ref()),
                CtlReason::ProtocolError(e) => format!("proto: {:?}", e.get_ref()),
                CtlReason::GoAway(g) => format!("goaway: {:?}", g.frame().reason()),
                CtlReason::PeerGone(p) => {
                    let has_err = p.err().is_some();
                    assert_eq!(p.take().is_some(), has_err);
                    assert!(p.err().is_none());
                    format!("gone: {has_err}")
                }
            };
            let _ = tx.send(event);
            Ok::<ControlAck, ()>(match (reason, over) {
                (CtlReason::Error(e), Some(r)) => e.reason(r).ack(),
                (CtlReason::ProtocolError(e), Some(r)) => e.reason(r).ack(),
                (reason, _) => reason.ack(),
            })
        })
        .run(Io::new(srv, cfg))
        .await;
        let _ = done_tx.send(());
    });

    Peer {
        io: Io::new(cli.clone(), SharedCfg::default()),
        codec: Codec::default(),
        peer: cli,
        events,
        disconnects,
        held,
        done,
    }
}

async fn start_default() -> Peer {
    start(SharedCfg::new("SRV").build(), None).await
}

/// STATEMENT: An invalid `Headers` frame resets a new stream but becomes a connection error for
/// the closed stream.
///
/// HOW:
/// - Send self-dependent headers for stream 1 and assert a `Reset` with
///   `Reason::PROTOCOL_ERROR`; confirm a ping still succeeds.
/// - Repeat those headers and assert `GoAway` has `Reason::PROTOCOL_ERROR` and last stream ID
///   1.
/// - Check the control event contains `InvalidStreamId` and the server stops.
#[ntex::test]
async fn invalid_headers_frame() {
    let peer = start_default().await;

    peer.write(&self_dependent_headers(1));
    match peer.recv().await {
        Some(Frame::Reset(rst)) => {
            assert_eq!(rst.stream_id(), 1);
            assert_eq!(rst.reason(), Reason::PROTOCOL_ERROR);
        }
        frm => panic!("expected RST_STREAM: {frm:?}"),
    }
    peer.ping().await;

    peer.write(&self_dependent_headers(1));
    let frm = peer.goaway().await;
    assert_eq!(frm.reason(), Reason::PROTOCOL_ERROR);
    assert_eq!(frm.last_stream_id(), 1);
    assert!(peer.event().await.contains("InvalidStreamId"));
    peer.stopped().await;
}

/// STATEMENT: Headers for a stream the server reset are ignored, even if invalid, only while the
/// peer has not ended the stream.
///
/// HOW:
/// - Send self-dependent headers without `END_STREAM` for stream 1 and assert a `Reset` with
///   `Reason::PROTOCOL_ERROR`.
/// - Send self-dependent headers with `END_STREAM` for stream 1 as late trailers; confirm a ping
///   still succeeds.
/// - Send a request without `:path` and with `END_STREAM` for stream 3 and assert a `Reset`.
/// - Send self-dependent headers with `END_STREAM` for stream 5, completed by a `CONTINUATION`
///   frame, and assert a `Reset`; assert data for stream 5 gets a `Reset` with
///   `Reason::STREAM_CLOSED`.
/// - Repeat stream 3 with a valid request and assert `GoAway` has `Reason::PROTOCOL_ERROR` and
///   last stream ID 5.
#[ntex::test]
async fn headers_for_reset_stream() {
    let peer = start_default().await;

    let mut frm = self_dependent_headers(1);
    frm[4] &= !END_STREAM;
    peer.write(&frm);
    let rst = peer.reset().await;
    assert_eq!(rst.stream_id(), 1);
    assert_eq!(rst.reason(), Reason::PROTOCOL_ERROR);
    peer.write(&self_dependent_headers(1));
    peer.ping().await;

    peer.write(&raw_frame(1, END_HEADERS | END_STREAM, 3, &REQUEST[..2]));
    assert_eq!(peer.reset().await.stream_id(), 3);

    let mut frm = self_dependent_headers(5);
    frm[4] &= !END_HEADERS;
    peer.write(&frm);
    peer.write(&raw_frame(9, END_HEADERS, 5, &[]));
    let rst = peer.reset().await;
    assert_eq!(rst.stream_id(), 5);
    assert_eq!(rst.reason(), Reason::PROTOCOL_ERROR);
    peer.write(&raw_frame(0, 0, 5, b"data"));
    let rst = peer.reset().await;
    assert_eq!(rst.stream_id(), 5);
    assert_eq!(rst.reason(), Reason::STREAM_CLOSED);

    peer.send(request(3, "/", true)).await;
    let frm = peer.goaway().await;
    assert_eq!(frm.reason(), Reason::PROTOCOL_ERROR);
    assert_eq!(frm.last_stream_id(), 5);
}

/// STATEMENT: A request or trailers with an invalid field name or value, or with an unknown
/// pseudo-header, reset only their stream (RFC 9113 §8.1.1).
///
/// HOW:
/// - For each field, start a fresh handshaken server, hold a request on stream 1 and open
///   stream 3 without `END_STREAM`.
/// - Send a request with the field on stream 5, adding it to the HPACK dynamic table, and
///   trailers with the same field by index on stream 3. Assert each gets a `Reset` with
///   `Reason::PROTOCOL_ERROR`.
/// - Answer the held request, send a valid one on stream 7, and assert both get `200`.
#[ntex::test]
async fn malformed_fields_reset_only_their_stream() {
    let fields: [&[u8]; 8] = [
        b"\x40\x04X-Id\x01a",
        b"\x40\x03x y\x01a",
        b"\x40\x00\x01a",
        b"\x40\x01x\x03a\nb",
        b"\x40\x04:foo\x01a",
        b"\x42\x03G T",
        b"\x48\x03abc",
        b"\x41\x01\xff",
    ];
    for field in fields {
        let label = field.escape_ascii();
        let peer = start_default().await;
        let path = [&REQUEST[..2], b"\x04\x05/hold"].concat();
        peer.write(&raw_frame(1, END_HEADERS | END_STREAM, 1, &path));
        let held = peer.held().await;
        let path = [&REQUEST[..2], b"\x04\x05/open"].concat();
        peer.write(&raw_frame(1, END_HEADERS, 3, &path));

        let block = [&REQUEST[..], field].concat();
        peer.write(&raw_frame(1, END_HEADERS | END_STREAM, 5, &block));
        peer.write(&raw_frame(1, END_HEADERS | END_STREAM, 3, &[0xbe]));
        for id in [5, 3] {
            let rst = peer.reset().await;
            assert_eq!(rst.stream_id(), id, "{label}");
            assert_eq!(rst.reason(), Reason::PROTOCOL_ERROR, "{label}");
        }

        held.send_response(StatusCode::OK, HeaderMap::new(), true)
            .unwrap();
        peer.write(&raw_frame(1, END_HEADERS | END_STREAM, 7, &REQUEST));
        for id in [1, 7] {
            match peer.recv().await {
                Some(Frame::Headers(hdrs)) => {
                    assert_eq!(hdrs.stream_id(), id, "{label}");
                    assert_eq!(hdrs.pseudo().status, Some(StatusCode::OK), "{label}");
                }
                frm => panic!("expected HEADERS for {label}: {frm:?}"),
            }
        }
    }
}

/// STATEMENT: Headers using an older stream ID cause a connection error.
///
/// HOW:
/// - Complete a request on stream 3 and check its response headers.
/// - Send headers for stream 1 and assert `GoAway` has `Reason::PROTOCOL_ERROR` and last stream
///   ID 3.
/// - Check the control event contains `InvalidStreamId` and the server stops.
#[ntex::test]
async fn headers_for_closed_stream() {
    let peer = start_default().await;

    peer.send(request(3, "/", true)).await;
    assert!(matches!(peer.recv().await, Some(Frame::Headers(h)) if h.stream_id() == 3));

    peer.send(request(1, "/", true)).await;
    let frm = peer.goaway().await;
    assert_eq!(frm.reason(), Reason::PROTOCOL_ERROR);
    assert_eq!(frm.last_stream_id(), 3);
    assert!(peer.event().await.contains("InvalidStreamId"));
    peer.stopped().await;
}

/// STATEMENT: Connection-level flow-control and invalid frame errors close the connection with
/// the matching reason.
///
/// HOW:
/// - Start a fresh handshaken server for a connection-window overflow, a stream-zero reset, an
///   idle-stream window update, a duplicate settings acknowledgment, and a self-dependent
///   priority for an idle stream.
/// - Confirm a ping succeeds before each invalid frame, then send the frame.
/// - Assert the expected `GoAway` reason and control-event text, then wait for the server to
///   stop.
#[ntex::test]
async fn connection_frame_errors() {
    let cases: [(&[u8], Reason, &str); 5] = [
        // connection window overflow
        (
            &raw_frame(8, 0, 0, &[0x7f, 0xff, 0xff, 0xff]),
            Reason::FLOW_CONTROL_ERROR,
            "WindowValueOverflow",
        ),
        // RST_STREAM for stream zero
        (
            &raw_frame(3, 0, 0, &[0, 0, 0, 8]),
            Reason::PROTOCOL_ERROR,
            "RST_STREAM-zero",
        ),
        // WINDOW_UPDATE for an idle stream
        (
            &raw_frame(8, 0, 11, &[0, 0, 0, 1]),
            Reason::PROTOCOL_ERROR,
            "WINDOW_UPDATE",
        ),
        // second SETTINGS ack
        (
            &raw_frame(4, 1, 0, &[]),
            Reason::PROTOCOL_ERROR,
            "UnexpectedSettingsAck",
        ),
        // PRIORITY for an idle stream that depends on itself
        (
            &raw_frame(2, 0, 9, &[0, 0, 0, 9, 16]),
            Reason::PROTOCOL_ERROR,
            "InvalidDependencyId",
        ),
    ];

    for (frm, reason, event) in cases {
        let peer = start_default().await;
        peer.ping().await;
        peer.write(frm);
        assert_eq!(peer.goaway().await.reason(), reason, "{event}");
        let ev = peer.event().await;
        assert!(ev.contains(event), "{ev} does not contain {event}");
        peer.stopped().await;
    }
}

/// STATEMENT: Valid priority frames are ignored, while a self-dependency on an open stream resets
/// that stream.
///
/// HOW:
/// - Open stream 1, send a valid priority frame followed by a self-dependent one, and assert a
///   `Reset` with `Reason::PROTOCOL_ERROR` for stream 1.
/// - Confirm a ping still succeeds.
#[ntex::test]
async fn priority_frames_are_ignored() {
    let peer = start_default().await;

    peer.send(request(1, "/open", false)).await;
    // valid PRIORITY for an open stream
    peer.write(&raw_frame(2, 0, 1, &[0, 0, 0, 0, 16]));
    // invalid PRIORITY for an open stream resets it
    peer.write(&raw_frame(2, 0, 1, &[0, 0, 0, 1, 16]));
    match peer.recv().await {
        Some(Frame::Reset(rst)) => {
            assert_eq!(rst.stream_id(), 1);
            assert_eq!(rst.reason(), Reason::PROTOCOL_ERROR);
        }
        frm => panic!("expected RST_STREAM: {frm:?}"),
    }
    peer.ping().await;
}

/// STATEMENT: An invalid-length `Priority` frame for a closed stream is a connection error of
/// type `FRAME_SIZE_ERROR` (RFC 9113 §6.3).
///
/// HOW:
/// - Send a request with `END_STREAM` for stream 1 and wait for its final response headers, so
///   both sides of the stream are closed.
/// - Send a four-byte priority frame for stream 1 and assert `GoAway` has
///   `Reason::FRAME_SIZE_ERROR` and last stream ID 1.
/// - Check the control event contains `InvalidPayloadLength` and the server stops.
#[ntex::test]
async fn invalid_priority_for_closed_stream() {
    let peer = start_default().await;

    peer.send(request(1, "/", true)).await;
    match peer.recv().await {
        Some(Frame::Headers(hdrs)) => {
            assert_eq!(hdrs.stream_id(), 1);
            assert!(hdrs.is_end_stream());
        }
        frm => panic!("expected HEADERS: {frm:?}"),
    }

    peer.write(&raw_frame(2, 0, 1, &[0, 0, 0, 1]));
    let frm = peer.goaway().await;
    assert_eq!(frm.reason(), Reason::FRAME_SIZE_ERROR);
    assert_eq!(frm.last_stream_id(), 1);
    assert!(peer.event().await.contains("InvalidPayloadLength"));
    peer.stopped().await;
}

/// STATEMENT: Outgoing data frames honor the peer's `SETTINGS_MAX_FRAME_SIZE`.
///
/// HOW:
/// - Advertise a 32,768-byte frame limit and request the 40,000-byte response.
/// - Collect data-frame lengths until end-of-stream and assert their sum is 40,000.
/// - Assert at least one frame exceeds 16,384 bytes and no frame exceeds 32,768 bytes.
#[ntex::test]
async fn peer_max_frame_size() {
    let mut peer = start_default().await;
    let mut settings = frame::Settings::default();
    settings.set_max_frame_size(32_768);
    peer.send(settings).await;
    peer.codec = Codec::default();
    peer.codec.set_recv_frame_size(32_768);

    peer.send(request(1, "/big", true)).await;
    let mut sizes = Vec::new();
    loop {
        match peer.recv().await {
            Some(Frame::Headers(_)) => {}
            Some(Frame::Data(data)) => {
                sizes.push(data.payload().len());
                if data.is_end_stream() {
                    break;
                }
            }
            frm => panic!("unexpected frame: {frm:?}"),
        }
    }
    assert_eq!(sizes.iter().sum::<usize>(), 40_000);
    assert!(sizes.iter().any(|sz| *sz > 16_384), "{sizes:?}");
    assert!(sizes.iter().all(|sz| *sz <= 32_768), "{sizes:?}");
}

/// STATEMENT: A server accepts a frame up to its `SETTINGS_MAX_FRAME_SIZE` received together
/// with the settings acknowledgment (RFC 9113 §6.5.3), and rejects a larger one.
///
/// HOW:
/// - Configure a 32,768-byte frame limit, send the preface and client `Settings`, and wait for
///   the server settings.
/// - Write the acknowledgment, request headers and a 32,768-byte `Data` frame at once, then
///   assert the response headers and a ping acknowledgment arrive, without a `GoAway`.
/// - Send a 32,769-byte `Data` frame and assert `GoAway` has `Reason::FRAME_SIZE_ERROR`, the
///   control event contains `MaxFrameSize` and the server stops.
#[ntex::test]
async fn max_frame_size_with_settings_ack() {
    let cfg = SharedCfg::new("SRV")
        .add(ServiceConfig::new().set_max_frame_size(32_768))
        .build();
    let peer = connect(cfg, None);
    peer.write(PREFACE);
    peer.send(frame::Settings::default()).await;
    match peer.io.recv(&peer.codec).await {
        Ok(Some(Frame::Settings(frm))) => assert_eq!(frm.max_frame_size(), Some(32_768)),
        frm => panic!("expected SETTINGS: {frm:?}"),
    }

    let mut buf = raw_frame(4, ACK, 0, &[]);
    buf.extend(raw_frame(1, END_HEADERS, 1, &REQUEST));
    buf.extend(raw_frame(0, END_STREAM, 1, &[b'x'; 32_768]));
    peer.write(&buf);
    match peer.recv().await {
        Some(Frame::Headers(hdrs)) => assert_eq!(hdrs.stream_id(), 1),
        frm => panic!("expected HEADERS: {frm:?}"),
    }
    peer.ping().await;

    peer.write(&raw_frame(0, END_STREAM, 1, &[b'x'; 32_769]));
    assert_eq!(peer.goaway().await.reason(), Reason::FRAME_SIZE_ERROR);
    assert!(peer.event().await.contains("MaxFrameSize"));
    peer.stopped().await;
}

/// STATEMENT: The control service can replace the `GoAway` reason for publish-service and
/// protocol errors.
///
/// HOW:
/// - Fail the publish service and assert the overridden `Reason::CANCEL`, last stream ID 1, and
///   the original error control event.
/// - Send a stream-zero reset and assert the overridden `Reason::ENHANCE_YOUR_CALM` and a
///   protocol-error control event.
/// - Wait for each server to stop.
#[ntex::test]
async fn control_overrides_goaway_reason() {
    // publish service error
    let peer = start(SharedCfg::new("SRV").build(), Some(Reason::CANCEL)).await;
    peer.send(request(1, "/fail", true)).await;
    loop {
        match peer.recv().await {
            Some(Frame::Reset(_)) => {}
            Some(Frame::GoAway(frm)) => {
                assert_eq!(frm.reason(), Reason::CANCEL);
                assert_eq!(frm.last_stream_id(), 1);
                break;
            }
            frm => panic!("unexpected frame: {frm:?}"),
        }
    }
    assert_eq!(peer.event().await, "error: ()");
    peer.stopped().await;

    // protocol error
    let peer = start(SharedCfg::new("SRV").build(), Some(Reason::ENHANCE_YOUR_CALM)).await;
    peer.write(&raw_frame(3, 0, 0, &[0, 0, 0, 8]));
    assert_eq!(peer.goaway().await.reason(), Reason::ENHANCE_YOUR_CALM);
    assert!(peer.event().await.starts_with("proto: "));
    peer.stopped().await;
}

/// STATEMENT: Remote `GoAway` frames and peer disconnects are reported to the control service.
///
/// HOW:
/// - Send `GoAway` with `Reason::ENHANCE_YOUR_CALM` and assert the control event reports that
///   reason.
/// - Close a separate peer and assert a peer-gone event is received; wait for both servers to
///   stop.
#[ntex::test]
async fn control_remote_events() {
    let peer = start_default().await;
    peer.ping().await;
    peer.send(frame::GoAway::new(Reason::ENHANCE_YOUR_CALM)).await;
    assert_eq!(peer.event().await, "goaway: ENHANCE_YOUR_CALM");
    peer.stopped().await;

    let peer = start_default().await;
    peer.ping().await;
    peer.peer.close().await;
    assert!(peer.event().await.starts_with("gone: "));
    peer.stopped().await;
}

/// STATEMENT: A peer that stops in the middle of a frame is disconnected after the read
/// timeout.
///
/// HOW:
/// - Configure a one-second frame-read rate timeout and confirm the handshaken peer answers a
///   ping.
/// - Flush a partial frame header and assert `GoAway` has `Reason::NO_ERROR` and the control
///   event contains `ReadTimeout`.
/// - Wait for the server to stop.
#[ntex::test]
async fn read_timeout() {
    let cfg = SharedCfg::new("SRV")
        .add(IoConfig::new().set_frame_read_rate(Seconds(1), Seconds(1), 256))
        .build();
    let peer = start(cfg, None).await;
    peer.ping().await;

    // partial frame header
    peer.write(&[0, 0, 8, 6, 0]);
    let _ = peer.io.flush(true).await;
    let frm = peer.goaway().await;
    assert_eq!(frm.reason(), Reason::NO_ERROR);
    assert!(peer.event().await.contains("ReadTimeout"));
    peer.stopped().await;
}

/// STATEMENT: A peer that does not read triggers a write timeout shared by the connection and
/// open streams.
///
/// HOW:
/// - Configure a one-second write timeout and low backpressure threshold, then leave a request
///   stream open.
/// - Stop peer reads and send pings to fill the server write buffer; assert the control event
///   contains `WriteTimeout`.
/// - Assert the stream disconnect and failed response both report `WriteTimeout`, not
///   `ReadTimeout`, and wait for server shutdown.
#[ntex::test]
async fn write_timeout() {
    let cfg = SharedCfg::new("SRV")
        .add(
            IoConfig::new()
                .set_write_timeout(Seconds(1))
                .set_write_backpressure(64),
        )
        .build();
    let peer = start(cfg, None).await;
    peer.send(request(1, "/open", false)).await;
    peer.ping().await;

    // the peer stops reading, PING acks enable write backpressure
    peer.peer.remote_buffer_cap(0);
    sleep(Millis(50)).await;
    for _ in 0..8 {
        peer.send(frame::Ping::new([0; 8])).await;
    }
    assert!(peer.event().await.contains("WriteTimeout"));
    // open streams fail with the same error
    let err = timeout(Millis(1_000), peer.disconnects.recv())
        .await
        .expect("stream is not disconnected")
        .unwrap();
    assert!(!err.contains("ReadTimeout"), "{err}");
    assert_eq!(err.matches("WriteTimeout").count(), 2, "{err}");
    peer.stopped().await;
}

/// STATEMENT: A frame the codec rejects is a connection error: the peer gets `GoAway` with the
/// decoder error's reason, the control service gets a protocol error, and open streams are
/// disconnected.
///
/// HOW:
/// - For each case, start a fresh handshaken server, open stream 1 without `END_STREAM`, and
///   confirm a ping succeeds.
/// - Send a `GoAway` on stream 1, a 4-byte `GoAway`, a `Continuation` for another stream than
///   its `Headers`, a `PushPromise`, or `Headers` with an uppercase field name followed by an
///   unknown table index.
/// - Assert `GoAway` has the expected reason and last stream ID 1, the control event is a
///   protocol error with the expected `ConnectionError::Decoder` error, the stream 1
///   `Disconnect` and the response sent from its handler both report that error, and the
///   server stops.
#[ntex::test]
async fn decoder_errors_close_connection() {
    let mut split_headers = raw_frame(1, END_STREAM, 3, &REQUEST);
    split_headers.extend(raw_frame(9, END_HEADERS, 5, &[]));
    let mut bad_index = REQUEST.to_vec();
    bad_index.extend([0x40, 1, b'X', 1, b'a', 0xff, 0]);
    let cases: [(Vec<u8>, Reason, &str); 5] = [
        (
            raw_frame(7, 0, 1, &[0; 8]),
            Reason::PROTOCOL_ERROR,
            "Decoder(InvalidStreamId)",
        ),
        (
            raw_frame(7, 0, 0, &[0; 4]),
            Reason::FRAME_SIZE_ERROR,
            "Decoder(BadFrameSize)",
        ),
        (
            split_headers,
            Reason::PROTOCOL_ERROR,
            "Decoder(Continuation(UnknownStreamId))",
        ),
        (
            raw_frame(5, END_HEADERS, 1, &[0, 0, 0, 2]),
            Reason::PROTOCOL_ERROR,
            "Decoder(UnexpectedPushPromise)",
        ),
        (
            raw_frame(1, END_HEADERS | END_STREAM, 3, &bad_index),
            Reason::COMPRESSION_ERROR,
            "Decoder(Hpack(InvalidTableIndex))",
        ),
    ];

    for (frm, reason, err) in cases {
        let peer = start_default().await;
        peer.send(request(1, "/open", false)).await;
        peer.ping().await;

        peer.write(&frm);
        let goaway = peer.goaway().await;
        assert_eq!(goaway.reason(), reason, "{err}");
        assert_eq!(goaway.last_stream_id(), 1, "{err}");
        let ev = peer.event().await;
        assert!(ev.starts_with("proto: ") && ev.contains(err), "{ev}");
        // the `Disconnect` error and the failed response both report it
        let dis = peer.disconnected().await;
        assert_eq!(dis.matches(err).count(), 2, "{dis}");
        peer.stopped().await;
    }
}

/// STATEMENT: The peer's first frame must be a non-ack `Settings`; any other first frame is a
/// connection error that is not processed.
///
/// HOW:
/// - Start a server and send only the preface, followed by a `Ping` or by a `Settings` ack.
/// - Assert the next frame is `GoAway` with `Reason::PROTOCOL_ERROR` rather than a `Ping` ack,
///   the control event contains `MissingSettings`, and the server stops.
#[ntex::test]
async fn first_frame_must_be_settings() {
    let cases: [Frame; 2] = [
        frame::Ping::new(*b"pingpong").into(),
        frame::Settings::ack().into(),
    ];

    for frm in cases {
        let peer = connect(SharedCfg::new("SRV").build(), None);
        peer.write(PREFACE);
        peer.send(frm).await;
        assert_eq!(peer.goaway().await.reason(), Reason::PROTOCOL_ERROR);
        let ev = peer.event().await;
        assert!(ev.contains("MissingSettings"), "{ev}");
        peer.stopped().await;
    }
}

/// STATEMENT: A peer that does not acknowledge the server settings in time is disconnected with
/// `SETTINGS_TIMEOUT`, also while a handler runs.
///
/// HOW:
/// - For a handler that completes and one that does not, configure a one-second settings
///   timeout, send the preface and client `Settings` without acknowledging the server settings,
///   and open stream 1 without `END_STREAM`.
/// - Assert `GoAway` has `Reason::SETTINGS_TIMEOUT` and last stream ID 1.
/// - Assert the control event contains `SettingsTimeout`, the stream 1 `Disconnect` and the
///   response sent from its handler both report `SettingsTimeout`, and the server stops.
#[ntex::test]
async fn settings_ack_timeout() {
    for path in ["/open", "/hang"] {
        let cfg = SharedCfg::new("SRV")
            .add(ServiceConfig::new().set_settings_timeout(Seconds(1)))
            .build();
        let peer = connect(cfg, None);
        peer.write(PREFACE);
        peer.send(frame::Settings::default()).await;
        peer.send(request(1, path, false)).await;

        let frm = peer.goaway().await;
        assert_eq!(frm.reason(), Reason::SETTINGS_TIMEOUT);
        assert_eq!(frm.last_stream_id(), 1);
        let ev = peer.event().await;
        assert!(ev.contains("SettingsTimeout"), "{ev}");
        // the `Disconnect` error and the failed response both report it
        let dis = peer.disconnected().await;
        assert_eq!(dis.matches("SettingsTimeout").count(), 2, "{dis}");
        peer.stopped().await;
    }
}

/// STATEMENT: A peer that does not answer a keep-alive `Ping` is disconnected after the ping
/// timeout, also while a handler runs.
///
/// HOW:
/// - For a handler that completes and one that does not, configure a one-second ping timeout
///   and open stream 1 without `END_STREAM`.
/// - Assert the server sends a keep-alive `Ping` that is not an ack, and do not answer it.
/// - Assert `GoAway` has `Reason::NO_ERROR` and last stream ID 1, the control event contains
///   `KeepaliveTimeout`, the stream 1 `Disconnect` and the response sent from its handler both
///   report `KeepaliveTimeout`, and the server stops.
#[ntex::test]
async fn keepalive_ping_timeout() {
    for path in ["/open", "/hang"] {
        let cfg = SharedCfg::new("SRV")
            .add(ServiceConfig::new().set_ping_timeout(Seconds(1)))
            .build();
        let peer = start(cfg, None).await;
        peer.send(request(1, path, false)).await;

        match peer.recv().await {
            Some(Frame::Ping(ping)) => assert!(!ping.is_ack()),
            frm => panic!("expected PING: {frm:?}"),
        }
        let frm = peer.goaway().await;
        assert_eq!(frm.reason(), Reason::NO_ERROR);
        assert_eq!(frm.last_stream_id(), 1);
        let ev = peer.event().await;
        assert!(ev.contains("KeepaliveTimeout"), "{ev}");
        // the `Disconnect` error and the failed response both report it
        let dis = peer.disconnected().await;
        assert_eq!(dis.matches("KeepaliveTimeout").count(), 2, "{dis}");
        peer.stopped().await;
    }
}

/// STATEMENT: A peer that reads slowly is not disconnected while a keep-alive `Ping` waits
/// behind queued output, and a peer that stops reading is.
///
/// HOW:
/// - Configure a one-second ping timeout, request a 40,000-byte body, and let the peer take
///   1,000 bytes every 100 ms, either to the end or for the first two seconds only.
/// - In the first case, assert the peer receives the whole body with no keep-alive `Ping`
///   answered before its end, answers one, and a peer ping still succeeds without a control
///   event.
/// - In the second case, assert the control event contains `KeepaliveTimeout`.
#[ntex::test]
async fn keepalive_slow_reader() {
    for stops in [false, true] {
        let cfg = SharedCfg::new("SRV")
            .add(ServiceConfig::new().set_ping_timeout(Seconds(1)))
            .build();
        let peer = start(cfg, None).await;
        peer.ping().await;
        peer.peer.remote_buffer_cap(0);
        peer.send(request(1, "/big", true)).await;

        for _ in 0..if stops { 20 } else { 40 } {
            sleep(Millis(100)).await;
            peer.peer.remote_buffer_cap(1_000);
        }
        if stops {
            assert!(peer.event().await.contains("KeepaliveTimeout"));
            continue;
        }
        peer.peer.remote_buffer_cap(1024 * 1024);

        let mut size = 0;
        loop {
            match peer.recv().await {
                Some(Frame::Headers(_)) => {}
                Some(Frame::Data(frm)) => size += frm.payload().len(),
                Some(Frame::Ping(ping)) => {
                    peer.send(frame::Ping::pong(ping.into_payload())).await;
                    break;
                }
                frm => panic!("unexpected frame: {frm:?}"),
            }
        }
        assert_eq!(size, 40_000);
        peer.ping().await;
        assert!(timeout(Millis(100), peer.events.recv()).await.is_err());
    }
}

/// STATEMENT: Acknowledged keep-alive pings keep the connection open past the ping timeout.
///
/// HOW:
/// - Configure a one-second ping timeout.
/// - Three times, receive the server's keep-alive `Ping`, assert it is not an ack, and answer
///   it with an ack carrying the same payload.
/// - Assert a peer ping still succeeds and no control event was reported.
#[ntex::test]
async fn keepalive_ping_acked() {
    let cfg = SharedCfg::new("SRV")
        .add(ServiceConfig::new().set_ping_timeout(Seconds(1)))
        .build();
    let peer = start(cfg, None).await;

    for _ in 0..3 {
        match peer.recv().await {
            Some(Frame::Ping(ping)) => {
                assert!(!ping.is_ack());
                peer.send(frame::Ping::pong(ping.into_payload())).await;
            }
            frm => panic!("expected PING: {frm:?}"),
        }
    }
    peer.ping().await;
    assert!(timeout(Millis(100), peer.events.recv()).await.is_err());
}

/// Frames sent to a client by a raw server, the client replies are decoded.
fn client_output(srv: &IoTest) -> Vec<Frame> {
    let out = srv.read_any();
    assert_eq!(&out[..24], PREFACE);
    let mut buf = BytesMut::copy_from_slice(&out[24..]);
    let codec = Codec::default();
    let mut frames = Vec::new();
    while let Some(frm) = codec.decode(&mut buf).unwrap() {
        frames.push(frm);
    }
    frames
}

fn simple_client() -> (ntex_h2::client::SimpleClient, IoTest) {
    let (client, srv) = connect_client(SharedCfg::default());
    srv.write(raw_frame(4, 0, 0, &[]));
    (client, srv)
}

/// Starts a client like [`simple_client`], without sending the server settings.
fn connect_client(cfg: SharedCfg) -> (ntex_h2::client::SimpleClient, IoTest) {
    let (cli, srv) = IoTest::create();
    cli.remote_buffer_cap(1024 * 1024);
    srv.remote_buffer_cap(1024 * 1024);
    let client = ntex_h2::client::SimpleClient::new(Io::new(cli, cfg), false, "localhost".into());
    (client, srv)
}

/// STATEMENT: A client accepts a frame up to its `SETTINGS_MAX_FRAME_SIZE` received together
/// with the settings acknowledgment (RFC 9113 §6.5.3).
///
/// HOW:
/// - Configure a 32,768-byte frame limit and send a request.
/// - Write the server settings, the acknowledgment, response headers and a 32,768-byte `Data`
///   frame at once.
/// - Assert the stream receives the headers, then the whole payload as its end.
#[ntex::test]
async fn client_max_frame_size_with_settings_ack() {
    let cfg = SharedCfg::new("CLT")
        .add(ServiceConfig::new().set_max_frame_size(32_768))
        .build();
    let (client, srv) = connect_client(cfg);
    let (_snd, rcv) = client
        .send(Method::GET, "/".into(), HeaderMap::new(), true)
        .await
        .unwrap();

    let mut buf = raw_frame(4, 0, 0, &[]);
    buf.extend(raw_frame(4, ACK, 0, &[]));
    // `:status: 200`
    buf.extend(raw_frame(1, END_HEADERS, 1, &[0x88]));
    buf.extend(raw_frame(0, END_STREAM, 1, &[b'x'; 32_768]));
    srv.write(buf);

    let recv = || timeout(Millis(1_000), rcv.recv());
    let msg = recv().await.expect("no message").unwrap();
    assert!(matches!(msg.kind(), MessageKind::Headers { .. }), "{msg:?}");
    let msg = recv().await.expect("no message").unwrap();
    match msg.kind() {
        MessageKind::Eof(StreamEof::Data(data, _)) => assert_eq!(data.len(), 32_768),
        kind => panic!("expected end of stream data: {kind:?}"),
    }
}

/// STATEMENT: A client rejects invalid headers for a server-initiated stream with a connection
/// error.
///
/// HOW:
/// - Start an in-memory client and send self-dependent headers for server stream 2.
/// - Wait for the client to close, decode its output, and assert `GoAway` has
///   `Reason::PROTOCOL_ERROR`.
#[ntex::test]
async fn client_invalid_headers_for_server_stream() {
    let (client, srv) = simple_client();
    sleep(Millis(50)).await;

    srv.write(self_dependent_headers(2));
    timeout(Millis(1_000), async {
        while !client.is_closed() {
            sleep(Millis(10)).await;
        }
    })
    .await
    .expect("client is not closed");

    let goaway = client_output(&srv).into_iter().find_map(|frm| match frm {
        Frame::GoAway(frm) => Some(frm),
        _ => None,
    });
    assert_eq!(goaway.unwrap().reason(), Reason::PROTOCOL_ERROR);
}

/// STATEMENT: A client rejects invalid headers for a stream it has not opened with a connection
/// error, without resetting the idle stream.
///
/// HOW:
/// - Start an in-memory client, open stream 1, and send self-dependent headers for stream 3.
/// - Wait for the client to close, decode its output, assert it has no `Reset` and `GoAway` has
///   `Reason::PROTOCOL_ERROR`.
#[ntex::test]
async fn client_invalid_headers_for_idle_stream() {
    let (client, srv) = simple_client();
    let (_snd, _rcv) = client
        .send(Method::GET, "/".into(), HeaderMap::new(), true)
        .await
        .unwrap();

    srv.write(self_dependent_headers(3));
    timeout(Millis(1_000), async {
        while !client.is_closed() {
            sleep(Millis(10)).await;
        }
    })
    .await
    .expect("client is not closed");

    let frames = client_output(&srv);
    assert!(
        !frames.iter().any(|frm| matches!(frm, Frame::Reset(_))),
        "{frames:?}"
    );
    let goaway = frames.into_iter().find_map(|frm| match frm {
        Frame::GoAway(frm) => Some(frm),
        _ => None,
    });
    assert_eq!(goaway.unwrap().reason(), Reason::PROTOCOL_ERROR);
}

/// STATEMENT: A client resets a closed stream that receives invalid headers with `END_STREAM`
/// and resets it again for later data.
///
/// HOW:
/// - Start an in-memory client and complete stream 1 with an ending response.
/// - Send self-dependent headers with `END_STREAM` for stream 1, then data for stream 1.
/// - Assert the client stays open, decode its output, and assert resets for stream 1 with
///   `Reason::PROTOCOL_ERROR` and then `Reason::STREAM_CLOSED`.
#[ntex::test]
async fn client_invalid_headers_for_closed_stream() {
    let (client, srv) = simple_client();
    let (snd, rcv) = client
        .send(Method::GET, "/".into(), HeaderMap::new(), true)
        .await
        .unwrap();
    srv.write(raw_frame(1, END_HEADERS | END_STREAM, 1, &[0x88]));
    assert!(rcv.recv().await.is_some());
    drop((snd, rcv));
    sleep(Millis(50)).await;

    srv.write(self_dependent_headers(1));
    srv.write(raw_frame(0, 0, 1, b"data"));
    sleep(Millis(50)).await;
    assert!(!client.is_closed());

    let resets: Vec<_> = client_output(&srv)
        .into_iter()
        .filter_map(|frm| match frm {
            Frame::Reset(rst) => Some((rst.stream_id(), rst.reason())),
            _ => None,
        })
        .collect();
    assert_eq!(
        resets,
        [
            (StreamId::CLIENT, Reason::PROTOCOL_ERROR),
            (StreamId::CLIENT, Reason::STREAM_CLOSED)
        ]
    );
}

/// STATEMENT: A response with an invalid field name fails only its request (RFC 9113 §8.1.1).
///
/// HOW:
/// - Start an in-memory client and send requests on streams 1 and 3.
/// - Answer stream 1 with `200` and an uppercase field name, and stream 3 with `200`.
/// - Assert the first request fails with `FrameError::MalformedMessage` and the second gets its
///   response, the client stays open, and its output has a single `Reset`, for stream 1 with
///   `Reason::PROTOCOL_ERROR`.
#[ntex::test]
async fn client_malformed_response_fails_only_its_request() {
    let (client, srv) = simple_client();
    let mut streams = Vec::new();
    for _ in 0..2 {
        let stream = client.send(Method::GET, "/".into(), HeaderMap::new(), true).await;
        streams.push(stream.unwrap());
    }

    srv.write(raw_frame(
        1,
        END_HEADERS | END_STREAM,
        1,
        b"\x88\x40\x04X-Id\x01a",
    ));
    srv.write(raw_frame(1, END_HEADERS | END_STREAM, 3, &[0x88]));

    let msg = timeout(Millis(1_000), streams[0].1.recv())
        .await
        .unwrap()
        .unwrap();
    match msg.kind() {
        MessageKind::Eof(StreamEof::Error(err)) => assert_eq!(
            **err,
            StreamError::InvalidFrame(frame::FrameError::MalformedMessage)
        ),
        kind => panic!("expected stream error: {kind:?}"),
    }
    let msg = timeout(Millis(1_000), streams[1].1.recv())
        .await
        .unwrap()
        .unwrap();
    match msg.kind() {
        MessageKind::Headers { pseudo, .. } => assert_eq!(pseudo.status, Some(StatusCode::OK)),
        kind => panic!("expected response headers: {kind:?}"),
    }
    sleep(Millis(50)).await;
    assert!(!client.is_closed());

    let resets: Vec<_> = client_output(&srv)
        .into_iter()
        .filter_map(|frm| match frm {
            Frame::Reset(rst) => Some((rst.stream_id(), rst.reason())),
            _ => None,
        })
        .collect();
    assert_eq!(resets, [(StreamId::CLIENT, Reason::PROTOCOL_ERROR)]);
}

/// STATEMENT: A client does not open new streams after receiving `GoAway`.
///
/// HOW:
/// - Open a request and have the peer send `GoAway` with `Reason::NO_ERROR` and last stream ID
///   `StreamId::CLIENT`.
/// - Attempt another request and assert it fails with `OperationError::Connection` wrapping
///   `ConnectionError::GoAway(Reason::NO_ERROR)`.
#[ntex::test]
async fn client_send_after_goaway() {
    let (client, srv) = simple_client();
    let (_snd, _rcv) = client
        .send(Method::POST, "/".into(), HeaderMap::new(), false)
        .await
        .unwrap();

    let goaway = frame::GoAway::new(Reason::NO_ERROR).set_last_stream_id(StreamId::CLIENT);
    let mut buf = ntex_bytes::BytePages::default();
    ntex_codec::Encoder::encode(&Codec::default(), goaway.into(), &mut buf).unwrap();
    srv.write(buf.freeze());
    sleep(Millis(50)).await;

    let err = client
        .send(Method::GET, "/".into(), HeaderMap::new(), true)
        .await
        .unwrap_err();
    assert!(
        matches!(
            *err,
            ntex_h2::OperationError::Connection(ntex_h2::ConnectionError::GoAway(Reason::NO_ERROR))
        ),
        "{err}"
    );
}

#[derive(Debug)]
struct NotReady;

impl ntex::service::Service<(), Message> for NotReady {
    type Res = ();
    type Error = &'static str;

    async fn ready(&self, _: ntex::service::Ctx<'_, Self, ()>) -> Result<(), Self::Error> {
        Err("not ready")
    }

    async fn call(&self, _: Message, _: ntex::service::Ctx<'_, Self, ()>) -> Result<(), Self::Error> {
        Ok(())
    }
}

struct NotReadyControl;

impl ntex::service::Service<(), Control<&'static str>> for NotReadyControl {
    type Res = ControlAck;
    type Error = &'static str;

    async fn ready(&self, _: ntex::service::Ctx<'_, Self, ()>) -> Result<(), Self::Error> {
        Err("control not ready")
    }

    async fn call(
        &self,
        msg: Control<&'static str>,
        _: ntex::service::Ctx<'_, Self, ()>,
    ) -> Result<ControlAck, Self::Error> {
        Ok(msg.ack())
    }
}

impl ntex::service::ServiceFactory<(), Control<&'static str>> for NotReadyControl {
    type Res = ControlAck;
    type Error = &'static str;
    type Service = NotReadyControl;
    type InitError = std::io::Error;

    async fn create(&self, _: &()) -> Result<NotReadyControl, std::io::Error> {
        Ok(NotReadyControl)
    }
}

#[derive(Debug)]
struct NotReadyFactory;

impl ntex::service::ServiceFactory<(), Message> for NotReadyFactory {
    type Res = ();
    type Error = &'static str;
    type Service = NotReady;
    type InitError = std::io::Error;

    async fn create(&self, _: &()) -> Result<NotReady, std::io::Error> {
        Ok(NotReady)
    }
}

/// Frames received until the connection is closed.
async fn frames_until_close(io: &Io, codec: &Codec) -> Vec<Frame> {
    timeout(Millis(3_000), async {
        let mut frames = Vec::new();
        while let Ok(Some(frm)) = io.recv(codec).await {
            frames.push(frm);
        }
        frames
    })
    .await
    .expect("connection is not closed")
}

fn goaway_reasons(frames: &[Frame]) -> Vec<Reason> {
    frames
        .iter()
        .filter_map(|frm| match frm {
            Frame::GoAway(frm) => Some(frm.reason()),
            _ => None,
        })
        .collect()
}

/// STATEMENT: A publish-service readiness failure reaches the control service, whose failure
/// stops the server.
///
/// HOW:
/// - Start a server with `NotReadyFactory` and a control service that returns the received
///   publish error.
/// - Send the connection preface and settings, then assert the server finishes with
///   `ServerError::Service("not ready")`.
#[ntex::test]
async fn publish_service_not_ready() {
    let (cli, srv) = IoTest::create();
    cli.remote_buffer_cap(1024 * 1024);
    srv.remote_buffer_cap(1024 * 1024);

    let (tx, rx) = oneshot::channel();
    ntex::rt::spawn(async move {
        let res = server::Server::new(NotReadyFactory)
            .control(async move |msg: Control<&'static str>| {
                let Control::Disconnect(CtlReason::Error(err)) = msg else {
                    panic!("unexpected control message: {msg:?}")
                };
                Err::<ControlAck, _>(*err.get_ref())
            })
            .run(Io::new(srv, SharedCfg::default()))
            .await;
        let _ = tx.send(res);
    });

    let io = Io::new(cli, SharedCfg::default());
    let codec = Codec::default();
    let _ = io.with_write_src(|dst| dst.extend_from_slice(PREFACE));
    io.send(frame::Settings::default().into(), &codec).await.unwrap();

    let res = timeout(Millis(3_000), rx)
        .await
        .expect("server did not stop")
        .unwrap();
    assert!(
        matches!(res, Err(server::ServerError::Service("not ready"))),
        "{res:?}"
    );
}

/// STATEMENT: Acknowledging a publish-service readiness failure sends `GoAway` and stops the
/// server successfully.
///
/// HOW:
/// - Start a server with `NotReadyFactory` and acknowledge its control error using
///   `Reason::ENHANCE_YOUR_CALM`.
/// - Send the preface and settings, then assert the received `GoAway` uses that reason.
/// - Wait for the server result and assert it is successful.
#[ntex::test]
async fn publish_service_not_ready_ack() {
    let (cli, srv) = IoTest::create();
    cli.remote_buffer_cap(1024 * 1024);
    srv.remote_buffer_cap(1024 * 1024);

    let (tx, rx) = oneshot::channel();
    ntex::rt::spawn(async move {
        let res = server::Server::new(NotReadyFactory)
            .control(async move |msg: Control<&'static str>| {
                let Control::Disconnect(CtlReason::Error(err)) = msg else {
                    panic!("unexpected control message: {msg:?}")
                };
                Ok::<_, &'static str>(err.reason(Reason::ENHANCE_YOUR_CALM).ack())
            })
            .run(Io::new(srv, SharedCfg::default()))
            .await;
        let _ = tx.send(res);
    });

    let io = Io::new(cli, SharedCfg::default());
    let codec = Codec::default();
    let _ = io.with_write_src(|dst| dst.extend_from_slice(PREFACE));
    io.send(frame::Settings::default().into(), &codec).await.unwrap();

    let reason = timeout(Millis(3_000), async {
        loop {
            match io.recv(&codec).await {
                Ok(Some(Frame::GoAway(frm))) => return frm.reason(),
                Ok(Some(_)) => {}
                res => panic!("unexpected: {res:?}"),
            }
        }
    })
    .await
    .expect("no GOAWAY");
    assert_eq!(reason, Reason::ENHANCE_YOUR_CALM);

    let res = timeout(Millis(3_000), rx)
        .await
        .expect("server did not stop")
        .unwrap();
    assert!(res.is_ok(), "{res:?}");
}

/// STATEMENT: Errors after disconnect notification use the default response without notifying
/// control again.
///
/// HOW:
/// - Keep stream 1 open, send graceful `GoAway`, and assert a control event plus a
///   `Reason::NO_ERROR` reply with last stream ID 1.
/// - Repeat `GoAway` and confirm a ping still succeeds.
/// - Send a stream-zero reset and assert `Reason::PROTOCOL_ERROR` rather than the configured
///   override, no further control event, and server shutdown.
#[ntex::test]
async fn error_after_goaway() {
    let peer = start(SharedCfg::new("SRV").build(), Some(Reason::ENHANCE_YOUR_CALM)).await;
    peer.send(request(1, "/open", false)).await;
    peer.ping().await;

    // graceful GOAWAY, stream 1 keeps the connection open
    peer.send(frame::GoAway::new(Reason::NO_ERROR).set_last_stream_id(0.into()))
        .await;
    assert!(peer.event().await.starts_with("goaway: "));
    let frm = peer.goaway().await;
    assert_eq!(frm.reason(), Reason::NO_ERROR);
    assert_eq!(frm.last_stream_id(), StreamId::from(1));
    peer.ping().await;

    // repeated GOAWAY is not reported
    peer.send(frame::GoAway::new(Reason::NO_ERROR).set_last_stream_id(0.into()))
        .await;
    peer.ping().await;

    // RST_STREAM on stream 0, the control service is not called again
    peer.write(&raw_frame(3, 0, 0, &[0, 0, 0, 0]));
    let _ = peer.io.flush(true).await;
    assert_eq!(peer.goaway().await.reason(), Reason::PROTOCOL_ERROR);
    let ev = timeout(Millis(3_000), peer.events.recv()).await;
    assert!(matches!(ev, Ok(None)), "{ev:?}");
    peer.stopped().await;
}

/// Opens a request stream with `END_STREAM`, starts a graceful disconnect, and returns the
/// stream, the last one keeping the connection open.
async fn disconnecting_with_last_stream() -> (Peer, StreamRef) {
    let peer = start_default().await;
    peer.send(request(1, "/hold", true)).await;
    let stream = peer.held().await;

    peer.send(frame::GoAway::new(Reason::NO_ERROR).set_last_stream_id(0.into()))
        .await;
    assert!(peer.event().await.starts_with("goaway: "));
    let frm = peer.goaway().await;
    assert_eq!(frm.reason(), Reason::NO_ERROR);
    assert_eq!(frm.last_stream_id(), StreamId::from(1));
    (peer, stream)
}

/// Stream 1 frames sent until the connection is closed, as `(kind, end_stream)`.
async fn stream_frames_until_close(peer: &Peer) -> Vec<(&'static str, bool)> {
    frames_until_close(&peer.io, &peer.codec)
        .await
        .into_iter()
        .filter_map(|frm| match frm {
            Frame::Headers(h) if h.stream_id() == StreamId::from(1) => {
                Some(("headers", h.is_end_stream()))
            }
            Frame::Data(d) if d.stream_id() == StreamId::from(1) => Some(("data", d.is_end_stream())),
            _ => None,
        })
        .collect()
}

/// STATEMENT: Final response `Headers` of the last stream reach the peer before a graceful
/// disconnect closes the connection.
///
/// HOW:
/// - Open stream 1 with `END_STREAM` and hold it, send graceful `GoAway`, and assert the
///   server's `Reason::NO_ERROR` reply keeps stream 1.
/// - Send the response with `send_response(.., true)`, which closes the last stream.
/// - Read frames until the connection closes and assert stream 1 got `Headers` with
///   `END_STREAM`, then confirm the server stops.
#[ntex::test]
async fn final_headers_before_graceful_close() {
    let (peer, stream) = disconnecting_with_last_stream().await;

    stream
        .send_response(StatusCode::OK, HeaderMap::new(), true)
        .unwrap();
    assert_eq!(stream_frames_until_close(&peer).await, [("headers", true)]);
    peer.stopped().await;
}

/// STATEMENT: A final empty `Data` frame of the last stream reaches the peer before a graceful
/// disconnect closes the connection.
///
/// HOW:
/// - Open stream 1 with `END_STREAM` and hold it, send graceful `GoAway`, and assert the
///   server's `Reason::NO_ERROR` reply keeps stream 1.
/// - Send response `Headers` without `END_STREAM`, then end the stream with an empty
///   `send_payload(.., true)`.
/// - Read frames until the connection closes and assert stream 1 got `Headers` without
///   `END_STREAM` followed by `Data` with `END_STREAM`, then confirm the server stops.
#[ntex::test]
async fn final_empty_data_before_graceful_close() {
    let (peer, stream) = disconnecting_with_last_stream().await;

    stream
        .send_response(StatusCode::OK, HeaderMap::new(), false)
        .unwrap();
    stream.send_payload(Bytes::new(), true).await.unwrap();
    assert_eq!(
        stream_frames_until_close(&peer).await,
        [("headers", false), ("data", true)]
    );
    peer.stopped().await;
}

/// STATEMENT: When publish and control readiness both fail, the server sends one `GoAway`
/// with `INTERNAL_ERROR` and returns the control-service error.
///
/// HOW:
/// - Start a server using `NotReadyFactory` and `NotReadyControl`.
/// - Send the connection preface and settings, then read frames until the connection closes
///   and assert the only `GoAway` uses `Reason::INTERNAL_ERROR`.
/// - Assert the server returns `ServerError::Service("control not ready")`.
#[ntex::test]
async fn publish_and_control_not_ready() {
    let (cli, srv) = IoTest::create();
    cli.remote_buffer_cap(1024 * 1024);
    srv.remote_buffer_cap(1024 * 1024);

    let (tx, rx) = oneshot::channel();
    ntex::rt::spawn(async move {
        let res = server::Server::new(NotReadyFactory)
            .control(NotReadyControl)
            .run(Io::new(srv, SharedCfg::default()))
            .await;
        let _ = tx.send(res);
    });

    let io = Io::new(cli, SharedCfg::default());
    let codec = Codec::default();
    let _ = io.with_write_src(|dst| dst.extend_from_slice(PREFACE));
    io.send(frame::Settings::default().into(), &codec).await.unwrap();

    let frames = frames_until_close(&io, &codec).await;
    assert_eq!(goaway_reasons(&frames), [Reason::INTERNAL_ERROR], "{frames:?}");
    let res = timeout(Millis(3_000), rx)
        .await
        .expect("server did not stop")
        .unwrap();
    assert!(
        matches!(res, Err(server::ServerError::Service("control not ready"))),
        "{res:?}"
    );
}

/// STATEMENT: A control-service readiness failure stops the server even when the publish
/// service is ready, without serving requests.
///
/// HOW:
/// - Start a server with a publish service that answers every request and `NotReadyControl`.
/// - Send the connection preface, settings, and a request, then read frames until the
///   connection closes.
/// - Assert the request gets no response, the only `GoAway` uses `Reason::INTERNAL_ERROR`, and
///   the server returns `ServerError::Service("control not ready")`.
#[ntex::test]
async fn control_not_ready() {
    let (cli, srv) = IoTest::create();
    cli.remote_buffer_cap(1024 * 1024);
    srv.remote_buffer_cap(1024 * 1024);

    let (tx, rx) = oneshot::channel();
    ntex::rt::spawn(async move {
        let res = server::Server::new(async |msg: Message| {
            if let MessageKind::Headers { .. } = msg.kind {
                msg.stream()
                    .send_response(StatusCode::OK, HeaderMap::new(), true)
                    .unwrap();
            }
            Ok::<_, &'static str>(())
        })
        .control(NotReadyControl)
        .run(Io::new(srv, SharedCfg::default()))
        .await;
        let _ = tx.send(res);
    });

    let io = Io::new(cli, SharedCfg::default());
    let codec = Codec::default();
    let _ = io.with_write_src(|dst| dst.extend_from_slice(PREFACE));
    let _ = io.send(frame::Settings::default().into(), &codec).await;
    let _ = io.send(request(1, "/", true), &codec).await;

    let frames = frames_until_close(&io, &codec).await;
    assert!(
        !frames.iter().any(|frm| matches!(frm, Frame::Headers(_))),
        "{frames:?}"
    );
    assert_eq!(goaway_reasons(&frames), [Reason::INTERNAL_ERROR], "{frames:?}");
    let res = timeout(Millis(3_000), rx)
        .await
        .expect("server did not stop")
        .unwrap();
    assert!(
        matches!(res, Err(server::ServerError::Service("control not ready"))),
        "{res:?}"
    );
}

/// Is ready 2.5 seconds after the first check.
struct SlowStart(Cell<bool>);

impl ntex::service::Service<(), Message> for SlowStart {
    type Res = ();
    type Error = &'static str;

    async fn ready(&self, _: ntex::service::Ctx<'_, Self, ()>) -> Result<(), Self::Error> {
        if !self.0.get() {
            sleep(Millis(2_500)).await;
            self.0.set(true);
        }
        Ok(())
    }

    async fn call(&self, _: Message, _: ntex::service::Ctx<'_, Self, ()>) -> Result<(), Self::Error> {
        Ok(())
    }
}

/// STATEMENT: A `Settings` acknowledgment and a keep-alive `Ping` ack that wait in the transport
/// while the publish service is not ready do not time out.
///
/// HOW:
/// - Set one-second ping and settings timeouts, and start a server with `SlowStart`.
/// - Send the preface, the client settings and the settings acknowledgment, and answer the
///   first keep-alive `Ping`.
/// - Assert a peer ping sent before the service is ready is acknowledged without a `GoAway`.
#[ntex::test]
async fn timeouts_while_service_not_ready() {
    let (cli, srv) = IoTest::create();
    cli.remote_buffer_cap(1024 * 1024);
    srv.remote_buffer_cap(1024 * 1024);

    let cfg = SharedCfg::new("SRV")
        .add(
            ServiceConfig::new()
                .set_ping_timeout(Seconds(1))
                .set_settings_timeout(Seconds(1)),
        )
        .build();
    ntex::rt::spawn(async move {
        let publish = fn_factory(async |_: &()| Ok::<_, std::io::Error>(SlowStart(Cell::new(false))));
        let _ = server::Server::new(publish).run(Io::new(srv, cfg)).await;
    });

    let io = Io::new(cli, SharedCfg::default());
    let codec = Codec::default();
    let _ = io.with_write_src(|dst| dst.extend_from_slice(PREFACE));
    io.send(frame::Settings::default().into(), &codec).await.unwrap();
    io.send(frame::Settings::ack().into(), &codec).await.unwrap();

    let ping = async |ack| {
        timeout(Millis(3_000), async {
            loop {
                match io.recv(&codec).await.unwrap().unwrap() {
                    Frame::Ping(ping) if ping.is_ack() == ack => break ping.into_payload(),
                    Frame::Settings(_) | Frame::WindowUpdate(_) => {}
                    frm => panic!("expected PING: {frm:?}"),
                }
            }
        })
        .await
        .expect("no PING")
    };
    let payload = ping(false).await;
    io.send(frame::Ping::pong(payload).into(), &codec).await.unwrap();
    io.send(frame::Ping::new(*b"pingpong").into(), &codec)
        .await
        .unwrap();
    assert_eq!(ping(true).await, *b"pingpong");
}

/// Responds to a request with the specified number of bytes.
struct LargeResponse(usize);

impl ntex::service::Service<(), Message> for LargeResponse {
    type Res = ();
    type Error = Error<OperationError>;

    async fn call(&self, msg: Message, _: ntex::service::Ctx<'_, Self, ()>) -> Result<(), Self::Error> {
        if let MessageKind::Headers { .. } = &msg.kind {
            let stream = msg.stream();
            stream.send_response(StatusCode::OK, HeaderMap::new(), false)?;
            stream.send_payload(Bytes::from(vec![0; self.0]), true).await?;
        }
        Ok(())
    }
}

/// STATEMENT: The connection keeps reading frames while the publish service is at its in-flight
/// limit, so a handler that holds the last slot receives the `WINDOW_UPDATE` it waits for.
///
/// HOW:
/// - Start a server with a publish service limited to one call, and request a response that is
///   larger than the send window.
/// - Read until the window is used up. Send a `Ping` and assert it is acknowledged while the
///   handler still waits.
/// - Send a `WindowUpdate` for the connection and the stream, and assert the rest of the
///   response arrives with the end of the stream.
#[ntex::test]
async fn publish_limit_keeps_reading() {
    const WINDOW: usize = 65_535;
    const EXTRA: u32 = 10_000;
    const SIZE: usize = WINDOW + EXTRA as usize;

    let (cli, srv) = IoTest::create();
    cli.remote_buffer_cap(1024 * 1024);
    srv.remote_buffer_cap(1024 * 1024);
    ntex::rt::spawn(async move {
        let publish = fn_factory(async |_: &()| {
            Ok::<_, std::io::Error>(InFlightService::new(1, LargeResponse(SIZE)))
        });
        let _ = server::Server::new(publish)
            .run(Io::new(srv, SharedCfg::new("SRV")))
            .await;
    });

    let io = Io::new(cli, SharedCfg::default());
    let codec = Codec::default();
    let _ = io.with_write_src(|dst| dst.extend_from_slice(PREFACE));
    for frm in [
        frame::Settings::default().into(),
        frame::Settings::ack().into(),
        request(1, "/", true),
    ] {
        io.send(frm, &codec).await.unwrap();
    }

    let recv = async || {
        timeout(Millis(3_000), async {
            loop {
                match io.recv(&codec).await.unwrap().unwrap() {
                    Frame::Settings(_) | Frame::WindowUpdate(_) | Frame::Headers(_) => {}
                    frm => break frm,
                }
            }
        })
        .await
        .expect("no frame")
    };
    // reads `size` bytes, returns `true` if the last frame ends the stream
    let payload = async |mut size: usize| {
        loop {
            match recv().await {
                Frame::Data(data) => {
                    size -= data.payload().len();
                    if size == 0 {
                        break data.is_end_stream();
                    }
                }
                frm => panic!("expected DATA: {frm:?}"),
            }
        }
    };
    assert!(!payload(WINDOW).await);

    io.send(frame::Ping::new(*b"pingpong").into(), &codec)
        .await
        .unwrap();
    match recv().await {
        Frame::Ping(ping) => assert!(ping.is_ack()),
        frm => panic!("expected PING ack: {frm:?}"),
    }

    for id in [StreamId::CON, 1.into()] {
        io.send(frame::WindowUpdate::new(id, EXTRA).into(), &codec)
            .await
            .unwrap();
    }
    assert!(payload(EXTRA as usize).await);
}

/// Counts calls and holds them until it is open.
#[derive(Clone, Default)]
struct Gate(Rc<GateState>);

#[derive(Default)]
struct GateState {
    calls: Cell<usize>,
    open: Cell<bool>,
    opened: Condition,
}

impl ntex::service::Service<(), Message> for Gate {
    type Res = ();
    type Error = &'static str;

    async fn call(&self, _: Message, _: ntex::service::Ctx<'_, Self, ()>) -> Result<(), Self::Error> {
        self.0.calls.set(self.0.calls.get() + 1);
        if !self.0.open.get() {
            self.0.opened.wait().await;
        }
        Ok(())
    }
}

/// STATEMENT: The connection stops reading frames while the number of waiting publish calls is
/// at the limit, which grows with the stream limit. The peer's answers that are not read then do
/// not time out, and all frames are delivered once the calls complete.
///
/// HOW:
/// - Set one-second ping and settings timeouts, and start a server whose publish calls wait for
///   a `Gate`, with the default stream limit and with a limit of 5,000 streams.
/// - Open a stream and send more one-byte `Data` frames than the call limit, then the settings
///   acknowledgment and a `Ping`.
/// - Wait for 2.5 seconds and assert the number of calls is 8,192 and 10,000.
/// - Open the gate, answer the keep-alive `Ping`, and assert the client's `Ping` is acknowledged
///   without a `GoAway` and every frame was published.
#[ntex::test]
async fn waiting_publish_calls_pause_reading() {
    const EXTRA: usize = 100;

    for (streams, limit) in [(256, 8_192), (5_000, 10_000)] {
        let (cli, srv) = IoTest::create();
        cli.remote_buffer_cap(1024 * 1024);
        srv.remote_buffer_cap(1024 * 1024);

        let cfg = SharedCfg::new("SRV")
            .add(
                ServiceConfig::new()
                    .set_max_concurrent_streams(streams)
                    .set_ping_timeout(Seconds(1))
                    .set_settings_timeout(Seconds(1)),
            )
            .build();
        let gate = Gate::default();
        let publish = gate.clone();
        ntex::rt::spawn(async move {
            let publish = fn_factory(async move |_: &()| Ok::<_, std::io::Error>(publish.clone()));
            let _ = server::Server::new(publish).run(Io::new(srv, cfg)).await;
        });

        let io = Io::new(cli, SharedCfg::default());
        let codec = Codec::default();
        let data = raw_frame(0, 0, 1, b"x").repeat(limit + EXTRA);
        let _ = io.with_write_src(|dst| dst.extend_from_slice(PREFACE));
        io.send(frame::Settings::default().into(), &codec).await.unwrap();
        io.send(request(1, "/", false), &codec).await.unwrap();
        let _ = io.with_write_src(|dst| dst.extend_from_slice(&data));
        io.send(frame::Settings::ack().into(), &codec).await.unwrap();
        io.send(frame::Ping::new(*b"pingpong").into(), &codec)
            .await
            .unwrap();

        sleep(Millis(2_500)).await;
        assert_eq!(gate.0.calls.get(), limit);

        gate.0.open.set(true);
        gate.0.opened.notify(());
        timeout(Millis(3_000), async {
            loop {
                match io.recv(&codec).await.unwrap().unwrap() {
                    Frame::Ping(ping) if ping.is_ack() => break,
                    Frame::Ping(ping) => {
                        let pong = frame::Ping::pong(ping.into_payload());
                        io.send(pong.into(), &codec).await.unwrap();
                    }
                    Frame::Settings(_) | Frame::WindowUpdate(_) => {}
                    frm => panic!("expected PING: {frm:?}"),
                }
            }
        })
        .await
        .expect("no PING ack");
        assert_eq!(gate.0.calls.get(), 1 + limit + EXTRA);
    }
}

/// STATEMENT: A client that disconnects while frames are not read is noticed, also if its last
/// keep-alive `Ping` is not acknowledged.
///
/// HOW:
/// - Set a one-second ping timeout and start a server on a TCP connection whose publish calls
///   wait for a `Gate`.
/// - Open a stream and send more one-byte `Data` frames than the call limit.
/// - Wait until the server sent a `Ping`, close the client, and assert the server connection
///   ends within 10 seconds while the gate is closed.
#[ntex::test]
async fn disconnect_is_noticed_while_reading_is_paused() {
    const LIMIT: usize = 8_192;

    let lst = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let cli = std::net::TcpStream::connect(lst.local_addr().unwrap()).unwrap();
    let srv = lst.accept().unwrap().0;

    let cfg = SharedCfg::new("SRV")
        .add(ServiceConfig::new().set_ping_timeout(Seconds(1)))
        .build();
    let gate = Gate::default();
    let publish = gate.clone();
    let (tx, rx) = oneshot::channel();
    ntex::rt::spawn(async move {
        let publish = fn_factory(async move |_: &()| Ok::<_, std::io::Error>(publish.clone()));
        let io = ntex::rt::from_tcp_stream(srv, cfg).unwrap();
        let _ = server::Server::new(publish).run(io).await;
        let _ = tx.send(());
    });

    let io = ntex::rt::from_tcp_stream(cli, SharedCfg::default()).unwrap();
    let codec = Codec::default();
    let data = raw_frame(0, 0, 1, b"x").repeat(LIMIT + 100);
    let _ = io.with_write_src(|dst| dst.extend_from_slice(PREFACE));
    io.send(frame::Settings::default().into(), &codec).await.unwrap();
    io.send(request(1, "/", false), &codec).await.unwrap();
    let _ = io.with_write_src(|dst| dst.extend_from_slice(&data));
    io.flush(true).await.unwrap();

    while !matches!(io.recv(&codec).await.unwrap().unwrap(), Frame::Ping(_)) {}
    assert_eq!(gate.0.calls.get(), LIMIT);
    drop(io);

    timeout(Millis(10_000), rx)
        .await
        .expect("the disconnect is not noticed")
        .unwrap();
}
