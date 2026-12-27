//! Stream state and validation over an in-memory transport.
use std::{cell::Cell, cell::RefCell, future::poll_fn, panic, pin::Pin, rc::Rc};

use ntex::http::header::{self, HeaderValue};
use ntex::http::{HeaderMap, Method, StatusCode};
use ntex::io::{Io, IoConfig, IoRef, testing::IoTest};
use ntex::service::cfg::SharedCfg;
use ntex::time::{Millis, sleep, timeout};
use ntex::util::{BytePages, Bytes, BytesMut};
use ntex_codec::{Decoder, Encoder};
use ntex_h2::client::{RecvStream, SendStream, SimpleClient};
use ntex_h2::frame::{self, Frame, Reason, StreamId};
use ntex_h2::{Capacity, Codec, Message, MessageKind, OperationError, StreamEof, StreamError, server};

const PREFACE: &[u8; 24] = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n";

/// A peer that writes raw frames to a client and decodes its output.
struct RawServer {
    io: IoTest,
    codec: Codec,
    buf: RefCell<BytesMut>,
}

impl RawServer {
    fn send(&self, frm: impl Into<Frame>) {
        let mut buf = BytePages::default();
        self.codec.encode(frm.into(), &mut buf).unwrap();
        self.io.write(buf.freeze());
    }

    fn headers(&self, id: u32, pseudo: frame::PseudoHeaders, hdrs: HeaderMap, eos: bool) {
        self.send(frame::Headers::new(id.into(), pseudo, hdrs, eos));
    }

    fn response(&self, id: u32, hdrs: HeaderMap, eos: bool) {
        self.headers(id, frame::PseudoHeaders::response(StatusCode::OK), hdrs, eos);
    }

    fn data(&self, id: u32, data: &'static str, eos: bool) {
        let mut frm = frame::Data::new(id.into(), Bytes::from_static(data.as_bytes()));
        if eos {
            frm.set_end_stream();
        }
        self.send(frm);
    }

    /// Frames sent by the client so far.
    async fn frames(&self) -> Vec<Frame> {
        sleep(Millis(50)).await;
        let mut buf = self.buf.borrow_mut();
        buf.extend_from_slice(&self.io.read_any());
        let mut frames = Vec::new();
        while let Some(frm) = self.codec.decode(&mut buf).unwrap() {
            frames.push(frm);
        }
        frames
    }

    /// Increments of the `WindowUpdate` frames sent for a stream, or the connection if `id`
    /// is 0, since frames were last read.
    async fn window_updates(&self, id: u32) -> Vec<i32> {
        self.frames()
            .await
            .into_iter()
            .filter_map(|frm| match frm {
                Frame::WindowUpdate(upd) if upd.stream_id() == id => Some(upd.size_increment()),
                _ => None,
            })
            .collect()
    }

    async fn reset(&self, id: u32) -> Reason {
        self.frames()
            .await
            .into_iter()
            .find_map(|frm| match frm {
                Frame::Reset(rst) if rst.stream_id() == id => Some(rst.reason()),
                _ => None,
            })
            .unwrap_or_else(|| panic!("stream {id} is not reset"))
    }
}

async fn client() -> (SimpleClient, RawServer) {
    client_with_cfg(SharedCfg::new("CLI").build()).await
}

/// Starts a client with `cfg` and a peer that has acknowledged its settings.
async fn client_with_cfg(cfg: SharedCfg) -> (SimpleClient, RawServer) {
    let (client, srv, _) = client_with_io(cfg).await;
    (client, srv)
}

async fn client_with_io(cfg: SharedCfg) -> (SimpleClient, RawServer, IoRef) {
    let (cli, srv) = IoTest::create();
    cli.remote_buffer_cap(1024 * 1024);
    srv.remote_buffer_cap(1024 * 1024);
    let io = Io::new(cli, cfg);
    let ioref = io.get_ref();
    let client = SimpleClient::new(io, false, "localhost".into());
    let srv = RawServer {
        io: srv,
        codec: Codec::default(),
        buf: RefCell::new(BytesMut::new()),
    };
    srv.send(frame::Settings::default());
    srv.send(frame::Settings::ack());
    sleep(Millis(20)).await;

    let preface = srv.io.read_any();
    assert_eq!(&preface[..24], PREFACE);
    srv.buf.borrow_mut().extend_from_slice(&preface[24..]);
    (client, srv, ioref)
}

async fn request(client: &SimpleClient, method: Method, eof: bool) -> (SendStream, RecvStream) {
    client
        .send(method, "/".into(), HeaderMap::new(), eof)
        .await
        .unwrap()
}

/// Opens stream `id` with a `GET` request and receives the response headers.
async fn open_response(client: &SimpleClient, srv: &RawServer, id: u32) -> (SendStream, RecvStream) {
    let stream = request(client, Method::GET, true).await;
    srv.response(id, HeaderMap::new(), false);
    assert!(matches!(next(&stream.1).await, MessageKind::Headers { .. }));
    stream
}

/// Receives `size` bytes on a stream and returns their capacity, dropping it consumes the data.
async fn receive(srv: &RawServer, stream: &(SendStream, RecvStream), id: u32, size: usize) -> Capacity {
    for chunk in vec![0u8; size].chunks(16_000) {
        srv.send(frame::Data::new(id.into(), Bytes::copy_from_slice(chunk)));
    }
    let mut capacity = stream.1.stream().empty_capacity();
    while capacity.size() < size {
        match next(&stream.1).await {
            MessageKind::Data(_, cap) => capacity += cap,
            kind => panic!("unexpected message: {kind:?}"),
        }
    }
    capacity
}

async fn next(rcv: &RecvStream) -> MessageKind {
    timeout(Millis(1_000), rcv.recv())
        .await
        .expect("no message")
        .expect("stream is closed")
        .kind
}

/// Waits for the stream error, skipping regular messages.
async fn stream_error(rcv: &RecvStream) -> StreamError {
    loop {
        match next(rcv).await {
            MessageKind::Eof(StreamEof::Error(err)) => return *err,
            MessageKind::Headers { .. } | MessageKind::Data(..) => {}
            kind => panic!("unexpected message: {kind:?}"),
        }
    }
}

fn content_length(val: &'static str) -> HeaderMap {
    let mut hdrs = HeaderMap::new();
    hdrs.insert(header::CONTENT_LENGTH, HeaderValue::from_static(val));
    hdrs
}

/// STATEMENT: Responses reject request pseudo-headers without closing the connection.
///
/// HOW:
/// - For each of method, scheme, authority, path, and protocol, inject that pseudo-header into
///   a response on a fresh client.
/// - Assert `StreamError::UnexpectedPseudo` names the header, stream 1 receives
///   `Reason::PROTOCOL_ERROR`, and the client stays open.
#[ntex::test]
async fn response_with_request_pseudo_headers() {
    type SetPseudo = fn(&mut frame::PseudoHeaders);
    let cases: [(&str, SetPseudo); 5] = [
        ("method", |p| p.method = Some(Method::GET)),
        ("scheme", |p| p.scheme = Some("http".into())),
        ("authority", |p| p.authority = Some("localhost".into())),
        ("path", |p| p.path = Some("/".into())),
        ("protocol", |p| {
            p.protocol = Some(frame::Protocol::from_static("websocket"))
        }),
    ];

    for (name, set) in cases {
        let (client, srv) = client().await;
        let (_snd, rcv) = request(&client, Method::GET, true).await;

        let mut pseudo = frame::PseudoHeaders::response(StatusCode::OK);
        set(&mut pseudo);
        srv.headers(1, pseudo, HeaderMap::new(), true);

        assert_eq!(stream_error(&rcv).await, StreamError::UnexpectedPseudo(name));
        assert_eq!(srv.reset(1).await, Reason::PROTOCOL_ERROR);
        assert!(!client.is_closed());
    }
}

/// STATEMENT: Response bodies are validated against `content-length` while valid lengths
/// preserve the connection.
///
/// HOW:
/// - Send nonnumeric and overlong lengths and assert `StreamError::InvalidContentLength`, plus
///   a protocol reset for the nonnumeric case.
/// - Send excess data, early end-of-stream, and early trailers; assert
///   `StreamError::WrongPayloadLength` for each.
/// - Send exactly three bytes over two data frames and assert headers, body data, final data,
///   and an open client connection.
/// - Send an empty length and repeated lengths `3` and `4`; assert
///   `StreamError::InvalidContentLength` for each. Send repeated lengths `3` and `03` with
///   three bytes and assert the response is received.
#[ntex::test]
async fn response_content_length() {
    // not a number
    let (client, srv) = client().await;
    let (_snd, rcv) = request(&client, Method::GET, true).await;
    srv.response(1, content_length("abc"), false);
    assert_eq!(stream_error(&rcv).await, StreamError::InvalidContentLength);
    assert_eq!(srv.reset(1).await, Reason::PROTOCOL_ERROR);

    // too many digits
    let (_snd, rcv) = request(&client, Method::GET, true).await;
    srv.response(3, content_length("12345678901234567890"), false);
    assert_eq!(stream_error(&rcv).await, StreamError::InvalidContentLength);

    // more data than declared
    let (_snd, rcv) = request(&client, Method::GET, true).await;
    srv.response(5, content_length("3"), false);
    srv.data(5, "abcd", false);
    assert_eq!(stream_error(&rcv).await, StreamError::WrongPayloadLength);

    // less data than declared
    let (_snd, rcv) = request(&client, Method::GET, true).await;
    srv.response(7, content_length("3"), false);
    srv.data(7, "ab", true);
    assert_eq!(stream_error(&rcv).await, StreamError::WrongPayloadLength);

    // trailers before the declared length is received
    let (_snd, rcv) = request(&client, Method::GET, true).await;
    srv.response(9, content_length("3"), false);
    srv.data(9, "ab", false);
    srv.response(9, HeaderMap::new(), true);
    assert_eq!(stream_error(&rcv).await, StreamError::WrongPayloadLength);

    // exact length
    let (_snd, rcv) = request(&client, Method::GET, true).await;
    srv.response(11, content_length("3"), false);
    srv.data(11, "ab", false);
    srv.data(11, "c", true);
    assert!(matches!(
        next(&rcv).await,
        MessageKind::Headers { eof: false, .. }
    ));
    assert!(matches!(next(&rcv).await, MessageKind::Data(ref d, _) if d == "ab"));
    assert!(matches!(next(&rcv).await, MessageKind::Eof(StreamEof::Data(ref d, _)) if d == "c"));

    // empty value
    let (_snd, rcv) = request(&client, Method::GET, true).await;
    srv.response(13, content_length(""), false);
    assert_eq!(stream_error(&rcv).await, StreamError::InvalidContentLength);

    // repeated fields with different values
    let mut hdrs = content_length("3");
    hdrs.append(header::CONTENT_LENGTH, HeaderValue::from_static("4"));
    let (_snd, rcv) = request(&client, Method::GET, true).await;
    srv.response(15, hdrs, false);
    assert_eq!(stream_error(&rcv).await, StreamError::InvalidContentLength);

    // repeated fields with the same decimal value
    let mut hdrs = content_length("3");
    hdrs.append(header::CONTENT_LENGTH, HeaderValue::from_static("03"));
    let (_snd, rcv) = request(&client, Method::GET, true).await;
    srv.response(17, hdrs, false);
    srv.data(17, "abc", true);
    assert!(matches!(
        next(&rcv).await,
        MessageKind::Headers { eof: false, .. }
    ));
    assert!(matches!(next(&rcv).await, MessageKind::Eof(StreamEof::Data(ref d, _)) if d == "abc"));
    assert!(!client.is_closed());
}

/// STATEMENT: A response to `HEAD` must not contain body data.
///
/// HOW:
/// - Send a `HEAD` request, response headers declaring five bytes, and a five-byte final data
///   frame.
/// - Assert `StreamError::NonEmptyPayload` and a stream reset with `Reason::PROTOCOL_ERROR`.
#[ntex::test]
async fn head_response_with_body() {
    let (client, srv) = client().await;
    let (_snd, rcv) = request(&client, Method::HEAD, true).await;
    srv.response(1, content_length("5"), false);
    srv.data(1, "hello", true);
    assert_eq!(stream_error(&rcv).await, StreamError::NonEmptyPayload);
    assert_eq!(srv.reset(1).await, Reason::PROTOCOL_ERROR);
}

/// STATEMENT: `204` and `304` responses have no content: `content-length` does not count
/// data frames and body data is rejected, per RFC 9110 §6.4.1 and RFC 9113 §8.1.1.
///
/// HOW:
/// - Send a `304` declaring 15 bytes without `END_STREAM`, then an empty final data frame;
///   assert the headers and the empty final data are received.
/// - End a `204` declaring 15 bytes in its headers; assert the final headers are received.
/// - Send a `204` and a `304`, each followed by a five-byte data frame; assert
///   `StreamError::NonEmptyPayload` and a `Reason::PROTOCOL_ERROR` reset for each.
/// - Assert the client stays open.
#[ntex::test]
async fn no_content_response_status() {
    let (client, srv) = client().await;
    let status = |id, code, hdrs, eos| {
        srv.headers(id, frame::PseudoHeaders::response(code), hdrs, eos);
    };

    let (_snd, rcv) = request(&client, Method::GET, true).await;
    status(1, StatusCode::NOT_MODIFIED, content_length("15"), false);
    srv.data(1, "", true);
    assert!(matches!(
        next(&rcv).await,
        MessageKind::Headers { eof: false, .. }
    ));
    assert!(matches!(next(&rcv).await, MessageKind::Eof(StreamEof::Data(ref d, _)) if d.is_empty()));

    let (_snd, rcv) = request(&client, Method::GET, true).await;
    status(3, StatusCode::NO_CONTENT, content_length("15"), true);
    assert!(matches!(next(&rcv).await, MessageKind::Headers { eof: true, .. }));

    for (id, code) in [(5, StatusCode::NO_CONTENT), (7, StatusCode::NOT_MODIFIED)] {
        let (_snd, rcv) = request(&client, Method::GET, true).await;
        status(id, code, HeaderMap::new(), false);
        srv.data(id, "hello", true);
        assert_eq!(stream_error(&rcv).await, StreamError::NonEmptyPayload);
        assert_eq!(srv.reset(id).await, Reason::PROTOCOL_ERROR);
    }
    assert!(!client.is_closed());
}

/// STATEMENT: Frames received in invalid stream states reset the stream without closing the
/// connection.
///
/// HOW:
/// - Send data before response headers and assert `StreamError::Idle` with a
///   `Reason::PROTOCOL_ERROR` reset.
/// - Finish response headers while keeping each request open, then send additional headers or
///   data and assert `Reason::STREAM_CLOSED` resets.
/// - Assert the client connection remains open.
#[ntex::test]
async fn frames_in_wrong_state() {
    let (client, srv) = client().await;

    // DATA before the response
    let (_snd, rcv) = request(&client, Method::GET, true).await;
    srv.data(1, "data", false);
    assert!(matches!(stream_error(&rcv).await, StreamError::Idle(_)));
    assert_eq!(srv.reset(1).await, Reason::PROTOCOL_ERROR);

    // HEADERS and DATA after the response is complete, the request is open
    for (id, frm) in [(3, "headers"), (5, "data")] {
        let (_snd, rcv) = request(&client, Method::POST, false).await;
        srv.response(id, HeaderMap::new(), true);
        assert!(matches!(next(&rcv).await, MessageKind::Headers { eof: true, .. }));
        if frm == "headers" {
            srv.response(id, HeaderMap::new(), true);
        } else {
            srv.data(id, "data", true);
        }
        assert_eq!(srv.reset(id).await, Reason::STREAM_CLOSED, "{frm}");
    }
    assert!(!client.is_closed());
}

/// STATEMENT: Response trailers must end the stream and must not contain pseudo-headers.
///
/// HOW:
/// - Send trailers containing the status pseudo-header and assert
///   `StreamError::UnexpectedPseudo("status")` with a protocol reset.
/// - Send trailers without end-of-stream and assert `StreamError::TrailersWithoutEos`.
/// - Send valid final trailers and assert headers, body data, and `StreamEof::Trailers`
///   containing `grpc-status: 0`, with the client still open.
#[ntex::test]
async fn response_trailers() {
    let (client, srv) = client().await;

    let (_snd, rcv) = request(&client, Method::GET, true).await;
    srv.response(1, HeaderMap::new(), false);
    srv.data(1, "body", false);
    srv.response(1, HeaderMap::new(), true);
    assert_eq!(stream_error(&rcv).await, StreamError::UnexpectedPseudo("status"));
    assert_eq!(srv.reset(1).await, Reason::PROTOCOL_ERROR);

    let (_snd, rcv) = request(&client, Method::GET, true).await;
    srv.response(3, HeaderMap::new(), false);
    srv.headers(3, frame::PseudoHeaders::default(), content_length("0"), false);
    assert_eq!(stream_error(&rcv).await, StreamError::TrailersWithoutEos);

    let (_snd, rcv) = request(&client, Method::GET, true).await;
    srv.response(5, HeaderMap::new(), false);
    srv.data(5, "body", false);
    let mut trailers = HeaderMap::new();
    trailers.insert(
        header::HeaderName::from_static("grpc-status"),
        HeaderValue::from_static("0"),
    );
    srv.headers(5, frame::PseudoHeaders::default(), trailers, true);
    assert!(matches!(next(&rcv).await, MessageKind::Headers { .. }));
    assert!(matches!(next(&rcv).await, MessageKind::Data(..)));
    match next(&rcv).await {
        MessageKind::Eof(StreamEof::Trailers(hdrs)) => assert_eq!(hdrs.get("grpc-status").unwrap(), "0"),
        kind => panic!("unexpected message: {kind:?}"),
    }
    assert!(!client.is_closed());
}

/// STATEMENT: Response trailers reject each request pseudo-header and name it in the error
/// (RFC 9113 §8.1).
///
/// HOW:
/// - For each of method, scheme, authority, path, and protocol, send a response with a body
///   on a new stream, then trailers that contain only that pseudo-header.
/// - Assert `StreamError::UnexpectedPseudo` names the header, the stream receives
///   `Reason::PROTOCOL_ERROR`, and the client stays open.
#[ntex::test]
async fn response_trailers_with_request_pseudo_headers() {
    type SetPseudo = fn(&mut frame::PseudoHeaders);
    let cases: [(&str, SetPseudo); 5] = [
        ("method", |p| p.method = Some(Method::GET)),
        ("scheme", |p| p.scheme = Some("http".into())),
        ("authority", |p| p.authority = Some("localhost".into())),
        ("path", |p| p.path = Some("/".into())),
        ("protocol", |p| {
            p.protocol = Some(frame::Protocol::from_static("websocket"))
        }),
    ];

    let (client, srv) = client().await;
    for (id, (name, set)) in (1..).step_by(2).zip(cases) {
        let (_snd, rcv) = request(&client, Method::GET, true).await;
        srv.response(id, HeaderMap::new(), false);
        srv.data(id, "body", false);
        let mut pseudo = frame::PseudoHeaders::default();
        set(&mut pseudo);
        srv.headers(id, pseudo, HeaderMap::new(), true);

        assert_eq!(stream_error(&rcv).await, StreamError::UnexpectedPseudo(name));
        assert_eq!(srv.reset(id).await, Reason::PROTOCOL_ERROR);
        assert!(!client.is_closed());
    }
}

/// STATEMENT: Invalid stream-level `WindowUpdate` frames reset only the affected stream.
///
/// HOW:
/// - Send a zero increment and assert `StreamError::WindowZeroUpdateValue` with
///   `Reason::PROTOCOL_ERROR`.
/// - Overflow another stream window and assert `StreamError::WindowOverflowed` with
///   `Reason::FLOW_CONTROL_ERROR`.
/// - Assert the client connection stays open.
#[ntex::test]
async fn stream_window_update_errors() {
    let (client, srv) = client().await;

    let (_snd, rcv) = request(&client, Method::POST, false).await;
    srv.send(frame::WindowUpdate::new(1.into(), 0));
    assert_eq!(stream_error(&rcv).await, StreamError::WindowZeroUpdateValue);
    assert_eq!(srv.reset(1).await, Reason::PROTOCOL_ERROR);

    let (_snd, rcv) = request(&client, Method::POST, false).await;
    srv.send(frame::WindowUpdate::new(3.into(), 0x7fff_ffff));
    assert_eq!(stream_error(&rcv).await, StreamError::WindowOverflowed);
    assert_eq!(srv.reset(3).await, Reason::FLOW_CONTROL_ERROR);
    assert!(!client.is_closed());
}

/// STATEMENT: Paged payloads are split at frame and page boundaries without changing their
/// contents.
///
/// HOW:
/// - Send three 10,000-byte pages through `send_pages` with end-of-stream enabled.
/// - Decode data frames and assert stream ID 1, payload lengths at most 16,384 bytes, and no
///   data after end-of-stream.
/// - Assert an end-of-stream frame was seen and concatenated payloads equal the original pages.
#[ntex::test]
async fn send_pages_are_split() {
    let (client, srv) = client().await;
    let (snd, _rcv) = request(&client, Method::POST, false).await;

    let mut expected = Vec::new();
    let mut pages = BytePages::default();
    for ch in *b"abc" {
        let page = vec![ch; 10_000];
        expected.extend_from_slice(&page);
        pages.append(Bytes::from(page));
    }
    snd.send_pages(pages, true).await.unwrap();

    let mut received = Vec::new();
    let mut eos = false;
    for frm in srv.frames().await {
        if let Frame::Data(data) = frm {
            assert_eq!(data.stream_id(), 1);
            assert!(data.payload().len() <= 16_384);
            assert!(!eos);
            eos = data.is_end_stream();
            received.extend_from_slice(data.payload());
        }
    }
    assert!(eos);
    assert_eq!(received, expected);
}

/// STATEMENT: Client stream accessors, `Stream` polling, and reset notifications expose the
/// stream state.
///
/// HOW:
/// - Open a request and check matching send/receive IDs and tags, local non-failed state, and
///   initial send capacity.
/// - Send response headers and final body data, then poll the receive stream for headers, EOF
///   data, and termination.
/// - Reset the stream from the peer, await `on_reset`, and assert reset and failure state.
#[ntex::test]
async fn client_stream_api() {
    let (client, srv) = client().await;
    let (snd, mut rcv) = request(&client, Method::POST, false).await;

    assert_eq!(snd.id(), StreamId::CLIENT);
    assert_eq!(rcv.id(), StreamId::CLIENT);
    assert_eq!(snd.tag(), "CLI");
    assert_eq!(rcv.tag(), "CLI");
    assert_eq!(snd.stream().id(), rcv.stream().id());
    assert!(!snd.stream().is_remote());
    assert!(!snd.stream().is_failed());
    assert_eq!(snd.available_send_capacity(), 65_535);

    srv.response(1, HeaderMap::new(), false);
    srv.data(1, "body", true);
    let msg = poll_fn(|cx| ntex::util::Stream::poll_next(Pin::new(&mut rcv), cx))
        .await
        .unwrap();
    assert!(matches!(msg.kind, MessageKind::Headers { eof: false, .. }));
    let msg = poll_fn(|cx| ntex::util::Stream::poll_next(Pin::new(&mut rcv), cx))
        .await
        .unwrap();
    assert!(matches!(msg.kind, MessageKind::Eof(StreamEof::Data(..))));
    assert!(
        poll_fn(|cx| ntex::util::Stream::poll_next(Pin::new(&mut rcv), cx))
            .await
            .is_none()
    );

    // reset by the peer
    srv.send(frame::Reset::new(1.into(), Reason::CANCEL));
    timeout(Millis(1_000), snd.on_reset())
        .await
        .expect("reset is not observed");
    assert!(snd.is_reset());
    assert!(snd.stream().is_failed());
}

/// STATEMENT: Capacity values from different streams cannot be combined.
///
/// HOW:
/// - Open two request streams and obtain an empty capacity value from each.
/// - Use `catch_unwind` to assert both addition and add-assignment panic when combining those
///   values.
#[ntex::test]
async fn capacity_from_different_streams() {
    let (client, _srv) = client().await;
    let (snd1, _rcv1) = request(&client, Method::POST, false).await;
    let (snd2, _rcv2) = request(&client, Method::POST, false).await;

    let cap1 = snd1.stream().empty_capacity();
    let cap2 = snd2.stream().empty_capacity();
    let res = panic::catch_unwind(panic::AssertUnwindSafe(|| cap1 + cap2));
    assert!(res.is_err());

    let mut cap1 = snd1.stream().empty_capacity();
    let cap2 = snd2.stream().empty_capacity();
    let res = panic::catch_unwind(panic::AssertUnwindSafe(move || cap1 += cap2));
    assert!(res.is_err());
}

/// STATEMENT: Dropping a stream marked with `disconnect_on_drop` closes the connection when all
/// streams finish.
///
/// HOW:
/// - Mark either the send or receive half with `disconnect_on_drop` in separate runs, then drop
///   both halves.
/// - Wait for the client to close and assert the peer receives a reset with `Reason::CANCEL`.
#[ntex::test]
async fn disconnect_on_drop() {
    for recv_side in [false, true] {
        let (client, srv) = client().await;
        let (snd, rcv) = request(&client, Method::POST, false).await;
        if recv_side {
            rcv.disconnect_on_drop();
            drop(snd);
            drop(rcv);
        } else {
            snd.disconnect_on_drop();
            drop(rcv);
            drop(snd);
        }

        timeout(Millis(1_000), async {
            while !client.is_closed() {
                sleep(Millis(10)).await;
            }
        })
        .await
        .expect("connection is not closed");
        let frames = srv.frames().await;
        assert!(
            frames
                .iter()
                .any(|frm| matches!(frm, Frame::Reset(rst) if rst.reason() == Reason::CANCEL)),
            "{frames:?}"
        );
    }
}

/// STATEMENT: Server response methods reject calls after the send side has advanced beyond
/// response headers.
///
/// HOW:
/// - Send response headers and assert a second response fails with `OperationError::Payload`.
/// - Send final body data and assert subsequent response and informational calls fail with
///   `OperationError::Closed(None)`.
/// - Assert the client receives the original headers and final body `done`.
#[ntex::test]
async fn server_response_state_errors() {
    let (cli, srv) = IoTest::create();
    cli.remote_buffer_cap(1024 * 1024);
    srv.remote_buffer_cap(1024 * 1024);

    ntex::rt::spawn(async move {
        let _ = server::Server::new(async |msg: Message| {
            if !matches!(msg.kind, MessageKind::Headers { .. }) {
                return Ok(());
            }
            let stream = msg.stream();
            stream
                .send_response(StatusCode::OK, HeaderMap::new(), false)
                .unwrap();
            let err = stream
                .send_response(StatusCode::OK, HeaderMap::new(), false)
                .unwrap_err();
            assert!(matches!(*err, OperationError::Payload));

            stream.send_payload("done", true).await.unwrap();
            let err = stream
                .send_response(StatusCode::OK, HeaderMap::new(), true)
                .unwrap_err();
            assert!(matches!(*err, OperationError::Closed(None)), "{err:?}");
            let err = stream
                .send_informational(StatusCode::CONTINUE, HeaderMap::new())
                .unwrap_err();
            assert!(matches!(*err, OperationError::Closed(None)), "{err:?}");
            Ok::<_, ()>(())
        })
        .run(Io::new(srv, SharedCfg::default()))
        .await;
    });

    let client = SimpleClient::new(Io::new(cli, SharedCfg::default()), false, "localhost".into());
    let (_snd, rcv) = request(&client, Method::GET, true).await;
    assert!(matches!(
        next(&rcv).await,
        MessageKind::Headers { eof: false, .. }
    ));
    assert!(matches!(
        next(&rcv).await,
        MessageKind::Eof(StreamEof::Data(ref d, _)) if d == "done"
    ));
}

/// STATEMENT: Server response methods panic on an informational status, which cannot be a
/// final response (RFC 9113 §8.1), and send nothing for it.
///
/// HOW:
/// - In the server handler, call `send_response` with `100` and `send_response_shared` with
///   `103` under `catch_unwind` and record the panic messages, then send a `200` response.
/// - Assert both calls panicked with a message naming the status, and the client's first
///   message is the `200` response that ends the stream.
#[ntex::test]
async fn server_response_informational_status_panics() {
    fn panic_message<T: std::fmt::Debug>(f: impl FnOnce() -> T) -> String {
        match panic::catch_unwind(panic::AssertUnwindSafe(f)) {
            Ok(res) => format!("no panic: {res:?}"),
            Err(err) => *err.downcast::<String>().unwrap(),
        }
    }

    let (cli, srv) = IoTest::create();
    cli.remote_buffer_cap(1024 * 1024);
    srv.remote_buffer_cap(1024 * 1024);

    let panics = Rc::new(RefCell::new(Vec::new()));
    let panics2 = panics.clone();
    ntex::rt::spawn(async move {
        let _ = server::Server::new(move |msg: Message| {
            let panics = panics2.clone();
            async move {
                if matches!(msg.kind, MessageKind::Headers { .. }) {
                    let stream = msg.stream();
                    let hdrs = Rc::new(HeaderMap::new());
                    let mut panics = panics.borrow_mut();
                    panics.push(panic_message(|| {
                        stream.send_response(StatusCode::CONTINUE, HeaderMap::new(), true)
                    }));
                    panics.push(panic_message(|| {
                        stream.send_response_shared(StatusCode::EARLY_HINTS, &hdrs, false)
                    }));
                    let _ = stream.send_response(StatusCode::OK, HeaderMap::new(), true);
                }
                Ok::<_, ()>(())
            }
        })
        .run(Io::new(srv, SharedCfg::default()))
        .await;
    });

    let client = SimpleClient::new(Io::new(cli, SharedCfg::default()), false, "localhost".into());
    let (_snd, rcv) = request(&client, Method::GET, true).await;
    let kind = next(&rcv).await;
    assert_eq!(
        *panics.borrow(),
        [
            "Status 100 Continue is not a final status",
            "Status 103 Early Hints is not a final status"
        ]
    );
    match kind {
        MessageKind::Headers {
            pseudo, eof: true, ..
        } => assert_eq!(pseudo.status, Some(StatusCode::OK)),
        kind => panic!("unexpected message: {kind:?}"),
    }
}

/// STATEMENT: Response headers can be sent from a borrowed map without modifying it.
///
/// HOW:
/// - Build an `x-test: borrowed` header map and send a final `StatusCode::ACCEPTED` response
///   using a reference to it.
/// - Assert the original map retains its value and the client receives that status, header, and
///   end-of-stream.
#[ntex::test]
async fn server_response_borrowed_headers() {
    let (cli, srv) = IoTest::create();
    cli.remote_buffer_cap(1024 * 1024);
    srv.remote_buffer_cap(1024 * 1024);

    ntex::rt::spawn(async move {
        let _ = server::Server::new(async |msg: Message| {
            if !matches!(msg.kind, MessageKind::Headers { .. }) {
                return Ok(());
            }
            let mut hdrs = HeaderMap::new();
            hdrs.insert(
                header::HeaderName::from_static("x-test"),
                HeaderValue::from_static("borrowed"),
            );
            msg.stream()
                .send_response(StatusCode::ACCEPTED, &hdrs, true)
                .unwrap();
            assert_eq!(hdrs.get("x-test").unwrap(), "borrowed");
            Ok::<_, ()>(())
        })
        .run(Io::new(srv, SharedCfg::default()))
        .await;
    });

    let client = SimpleClient::new(Io::new(cli, SharedCfg::default()), false, "localhost".into());
    let (_snd, rcv) = request(&client, Method::GET, true).await;
    match next(&rcv).await {
        MessageKind::Headers {
            pseudo,
            headers,
            eof: true,
        } => {
            assert_eq!(pseudo.status, Some(StatusCode::ACCEPTED));
            assert_eq!(headers.get("x-test").unwrap(), "borrowed");
        }
        kind => panic!("unexpected message: {kind:?}"),
    }
}

/// STATEMENT: Responses and trailers sent from shared maps arrive intact on every stream of a
/// connection, including when their encoded blocks are reused.
///
/// HOW:
/// - Serve three sequential requests with `send_response_shared` of one `content-type` map and
///   `send_trailers_shared` of one `grpc-status` map.
/// - Assert each response has status 200 and `application/grpc`, and each stream ends with
///   `grpc-status: 0` trailers.
#[ntex::test]
async fn server_response_shared_headers() {
    let (cli, srv) = IoTest::create();
    cli.remote_buffer_cap(1024 * 1024);
    srv.remote_buffer_cap(1024 * 1024);

    ntex::rt::spawn(async move {
        let mut resp = HeaderMap::new();
        resp.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/grpc"));
        let mut trailers = HeaderMap::new();
        trailers.insert(
            header::HeaderName::from_static("grpc-status"),
            HeaderValue::from_static("0"),
        );
        let (resp, trailers) = (Rc::new(resp), Rc::new(trailers));

        let _ = server::Server::new(move |msg: Message| {
            let (resp, trailers) = (resp.clone(), trailers.clone());
            async move {
                if matches!(msg.kind, MessageKind::Headers { .. }) {
                    let stream = msg.stream();
                    stream.send_response_shared(StatusCode::OK, &resp, false).unwrap();
                    stream.send_trailers_shared(&trailers).unwrap();
                }
                Ok::<_, ()>(())
            }
        })
        .run(Io::new(srv, SharedCfg::default()))
        .await;
    });

    let client = SimpleClient::new(Io::new(cli, SharedCfg::default()), false, "localhost".into());
    for n in 0..3 {
        let (_snd, rcv) = request(&client, Method::GET, true).await;
        match next(&rcv).await {
            MessageKind::Headers {
                pseudo,
                headers,
                eof: false,
            } => {
                assert_eq!(pseudo.status, Some(StatusCode::OK), "{n}");
                assert_eq!(headers.get(header::CONTENT_TYPE).unwrap(), "application/grpc");
            }
            kind => panic!("unexpected message {n}: {kind:?}"),
        }
        match next(&rcv).await {
            MessageKind::Eof(StreamEof::Trailers(hdrs)) => {
                assert_eq!(hdrs.get("grpc-status").unwrap(), "0", "{n}");
            }
            kind => panic!("unexpected message {n}: {kind:?}"),
        }
    }
}

/// STATEMENT: Acknowledging local settings applies the configured initial window to existing
/// streams.
///
/// HOW:
/// - Open a stream before the settings acknowledgment with a configured window of 1,000,000 or
///   1,000 bytes.
/// - Acknowledge settings and send 80,000 or 2,000 bytes respectively; assert no stream
///   `WindowUpdate` is emitted because the peer applies the new initial window itself.
/// - Assert only the smaller window produces `Reason::FLOW_CONTROL_ERROR`; otherwise receive
///   all data and consume its capacity.
/// - Assert the client remains open in both cases.
#[ntex::test]
async fn settings_ack_updates_stream_windows() {
    for (window, sent, reset) in [
        (1_000_000, 80_000, None),
        (1_000, 2_000, Some(Reason::FLOW_CONTROL_ERROR)),
    ] {
        let (cli, srv) = IoTest::create();
        cli.remote_buffer_cap(1024 * 1024);
        srv.remote_buffer_cap(1024 * 1024);
        let cfg = SharedCfg::new("CLI")
            .add(ntex_h2::ServiceConfig::new().set_initial_window_size(window))
            .build();
        let client = SimpleClient::new(Io::new(cli, cfg), false, "localhost".into());
        let srv = RawServer {
            io: srv,
            codec: Codec::default(),
            buf: RefCell::new(BytesMut::new()),
        };
        srv.send(frame::Settings::default());
        sleep(Millis(20)).await;
        let preface = srv.io.read_any();
        srv.buf.borrow_mut().extend_from_slice(&preface[24..]);

        let (_snd, rcv) = request(&client, Method::POST, false).await;
        let _ = srv.frames().await;

        srv.send(frame::Settings::ack());
        srv.response(1, HeaderMap::new(), false);
        for chunk in vec![0u8; sent].chunks(16_000) {
            srv.send(frame::Data::new(1.into(), Bytes::copy_from_slice(chunk)));
        }
        let frames = srv.frames().await;
        assert!(
            !frames
                .iter()
                .any(|frm| matches!(frm, Frame::WindowUpdate(upd) if upd.stream_id() == 1)),
            "{window}: {frames:?}"
        );
        let rst = frames.iter().find_map(|frm| match frm {
            Frame::Reset(rst) if rst.stream_id() == 1 => Some(rst.reason()),
            _ => None,
        });
        assert_eq!(rst, reset, "{window}");
        if reset.is_none() {
            let mut received = 0;
            while received < sent {
                match next(&rcv).await {
                    MessageKind::Data(data, cap) => {
                        received += data.len();
                        cap.consume(data.len() as u32);
                    }
                    MessageKind::Headers { .. } => {}
                    kind => panic!("unexpected message: {kind:?}"),
                }
            }
        }
        assert!(!client.is_closed());
    }
}

/// STATEMENT: Consuming data before the settings acknowledgment refills a stream window only up
/// to the default initial window, so the acknowledgment grants the configured increase once.
///
/// HOW:
/// - Configure an initial window of 1,000,000, open a stream before acknowledgment, and
///   receive and consume 30,000 bytes.
/// - Assert the only stream `WindowUpdate` is 30,000, which refills the default window.
/// - Acknowledge settings, send 1,000,000 bytes, and receive them while holding their capacity
///   unconsumed.
/// - Send one more byte and assert stream 1 is reset with `Reason::FLOW_CONTROL_ERROR` and the
///   client stays open.
#[ntex::test]
async fn settings_ack_grants_stream_window_once() {
    const WINDOW: i32 = 1_000_000;

    let (cli, srv) = IoTest::create();
    cli.remote_buffer_cap(1024 * 1024);
    srv.remote_buffer_cap(1024 * 1024);
    let cfg = SharedCfg::new("CLI")
        .add(ntex_h2::ServiceConfig::new().set_initial_window_size(WINDOW))
        .build();
    let client = SimpleClient::new(Io::new(cli, cfg), false, "localhost".into());
    let srv = RawServer {
        io: srv,
        codec: Codec::default(),
        buf: RefCell::new(BytesMut::new()),
    };
    srv.send(frame::Settings::default());
    sleep(Millis(20)).await;
    let preface = srv.io.read_any();
    srv.buf.borrow_mut().extend_from_slice(&preface[24..]);

    let (_snd, rcv) = request(&client, Method::POST, false).await;
    srv.response(1, HeaderMap::new(), false);
    for chunk in vec![0u8; 30_000].chunks(16_000) {
        srv.send(frame::Data::new(1.into(), Bytes::copy_from_slice(chunk)));
    }
    let mut received = 0;
    while received < 30_000 {
        match next(&rcv).await {
            MessageKind::Data(data, cap) => {
                received += data.len();
                cap.consume(data.len() as u32);
            }
            MessageKind::Headers { .. } => {}
            kind => panic!("unexpected message: {kind:?}"),
        }
    }
    let updates: Vec<_> = srv
        .frames()
        .await
        .into_iter()
        .filter_map(|frm| match frm {
            Frame::WindowUpdate(upd) if upd.stream_id() == 1 => Some(upd.size_increment()),
            _ => None,
        })
        .collect();
    assert_eq!(updates, [30_000]);

    srv.send(frame::Settings::ack());
    for chunk in vec![0u8; WINDOW as usize].chunks(16_000) {
        srv.send(frame::Data::new(1.into(), Bytes::copy_from_slice(chunk)));
    }
    // dropping a capacity consumes it
    let mut held = Vec::new();
    let mut received = 0;
    while received < WINDOW as usize {
        match next(&rcv).await {
            MessageKind::Data(data, cap) => {
                received += data.len();
                held.push(cap);
            }
            kind => panic!("unexpected message: {kind:?}"),
        }
    }

    srv.data(1, "x", false);
    assert_eq!(srv.reset(1).await, Reason::FLOW_CONTROL_ERROR);
    assert!(!client.is_closed());
}

/// STATEMENT: A stream opened before the settings acknowledgment does not overflow when the
/// acknowledgment applies a configured initial window of `i32::MAX`.
///
/// HOW:
/// - Configure an initial window of `i32::MAX`, open a stream before acknowledgment, receive
///   and consume 4 bytes, and assert no stream `WindowUpdate` is emitted.
/// - Acknowledge settings and send more data; assert the stream receives it.
/// - Assert stream 1 is neither reset nor sent a `WindowUpdate`, and the client stays open.
#[ntex::test]
async fn settings_ack_with_max_window_keeps_early_stream() {
    let (cli, srv) = IoTest::create();
    cli.remote_buffer_cap(1024 * 1024);
    srv.remote_buffer_cap(1024 * 1024);
    let cfg = SharedCfg::new("CLI")
        .add(ntex_h2::ServiceConfig::new().set_initial_window_size(i32::MAX))
        .build();
    let client = SimpleClient::new(Io::new(cli, cfg), false, "localhost".into());
    let srv = RawServer {
        io: srv,
        codec: Codec::default(),
        buf: RefCell::new(BytesMut::new()),
    };
    srv.send(frame::Settings::default());
    sleep(Millis(20)).await;
    let preface = srv.io.read_any();
    srv.buf.borrow_mut().extend_from_slice(&preface[24..]);

    let (_snd, rcv) = request(&client, Method::POST, false).await;
    srv.response(1, HeaderMap::new(), false);
    srv.data(1, "data", false);
    assert!(matches!(next(&rcv).await, MessageKind::Headers { .. }));
    let MessageKind::Data(data, cap) = next(&rcv).await else {
        panic!("expected data")
    };
    cap.consume(data.len() as u32);
    let frames = srv.frames().await;
    assert!(
        !frames
            .iter()
            .any(|frm| matches!(frm, Frame::WindowUpdate(upd) if upd.stream_id() == 1)),
        "{frames:?}"
    );

    srv.send(frame::Settings::ack());
    srv.data(1, "more", false);
    let MessageKind::Data(data, _) = next(&rcv).await else {
        panic!("expected data")
    };
    assert_eq!(&data[..], b"more");
    let frames = srv.frames().await;
    assert!(
        !frames.iter().any(|frm| matches!(
            frm,
            Frame::WindowUpdate(upd) if upd.stream_id() == 1
        ) || matches!(frm, Frame::Reset(rst) if rst.stream_id() == 1)),
        "{frames:?}"
    );
    assert!(!client.is_closed());
}

/// STATEMENT: Stream windows below 3 bytes do not produce a stream `WindowUpdate` with a zero
/// increment when the settings acknowledgment shrinks the window of an early stream.
///
/// HOW:
/// - For initial windows of 0, 1, and 2, open a stream before acknowledgment, receive 1 byte,
///   and hold its capacity unconsumed.
/// - Acknowledge settings and assert stream 1 is neither sent a `WindowUpdate` nor reset.
/// - Consume the byte and assert the only stream `WindowUpdate` has an increment of 1 and the
///   client stays open.
#[ntex::test]
async fn settings_ack_with_tiny_window_skips_zero_update() {
    for window in [0, 1, 2] {
        let (cli, srv) = IoTest::create();
        cli.remote_buffer_cap(1024 * 1024);
        srv.remote_buffer_cap(1024 * 1024);
        let cfg = SharedCfg::new("CLI")
            .add(ntex_h2::ServiceConfig::new().set_initial_window_size(window))
            .build();
        let client = SimpleClient::new(Io::new(cli, cfg), false, "localhost".into());
        let srv = RawServer {
            io: srv,
            codec: Codec::default(),
            buf: RefCell::new(BytesMut::new()),
        };
        srv.send(frame::Settings::default());
        sleep(Millis(20)).await;
        let preface = srv.io.read_any();
        srv.buf.borrow_mut().extend_from_slice(&preface[24..]);

        let (_snd, rcv) = request(&client, Method::POST, false).await;
        srv.response(1, HeaderMap::new(), false);
        srv.data(1, "x", false);
        assert!(matches!(next(&rcv).await, MessageKind::Headers { .. }));
        let MessageKind::Data(_, cap) = next(&rcv).await else {
            panic!("expected data")
        };
        let _ = srv.frames().await;

        srv.send(frame::Settings::ack());
        let frames = srv.frames().await;
        assert!(
            !frames.iter().any(|frm| matches!(
                frm,
                Frame::WindowUpdate(upd) if upd.stream_id() == 1
            ) || matches!(frm, Frame::Reset(rst) if rst.stream_id() == 1)),
            "{window}: {frames:?}"
        );

        cap.consume(1);
        let updates: Vec<_> = srv
            .frames()
            .await
            .into_iter()
            .filter_map(|frm| match frm {
                Frame::WindowUpdate(upd) if upd.stream_id() == 1 => Some(upd.size_increment()),
                _ => None,
            })
            .collect();
        assert_eq!(updates, [1], "{window}");
        assert!(!client.is_closed());
    }
}

/// STATEMENT: When the settings acknowledgment shrinks the window of an early stream whose
/// received data was already consumed, the client sends a stream `WindowUpdate` that refills
/// the configured window.
///
/// HOW:
/// - Configure an initial window of 1,000, open a stream before acknowledgment, and receive and
///   consume 500 bytes.
/// - Assert no stream `WindowUpdate` is sent yet, because the default window is still above the
///   configured window.
/// - Acknowledge settings and assert the only stream `WindowUpdate` has an increment of 500.
/// - Send 1,000 more bytes, which the peer can send only with the refilled window, and assert
///   they all arrive, stream 1 is not reset, and the client stays open.
#[ntex::test]
async fn settings_ack_with_smaller_window_refills_consumed_data() {
    let (cli, srv) = IoTest::create();
    cli.remote_buffer_cap(1024 * 1024);
    srv.remote_buffer_cap(1024 * 1024);
    let cfg = SharedCfg::new("CLI")
        .add(ntex_h2::ServiceConfig::new().set_initial_window_size(1_000))
        .build();
    let client = SimpleClient::new(Io::new(cli, cfg), false, "localhost".into());
    let srv = RawServer {
        io: srv,
        codec: Codec::default(),
        buf: RefCell::new(BytesMut::new()),
    };
    srv.send(frame::Settings::default());
    sleep(Millis(20)).await;
    let preface = srv.io.read_any();
    srv.buf.borrow_mut().extend_from_slice(&preface[24..]);

    let (_snd, rcv) = request(&client, Method::POST, false).await;
    srv.response(1, HeaderMap::new(), false);
    srv.send(frame::Data::new(1.into(), Bytes::from(vec![0u8; 500])));
    assert!(matches!(next(&rcv).await, MessageKind::Headers { .. }));
    let MessageKind::Data(data, cap) = next(&rcv).await else {
        panic!("expected data")
    };
    assert_eq!(data.len(), 500);
    cap.consume(500);
    let stream_updates = |frames: Vec<Frame>| -> Vec<_> {
        frames
            .into_iter()
            .filter_map(|frm| match frm {
                Frame::WindowUpdate(upd) if upd.stream_id() == 1 => Some(upd.size_increment()),
                _ => None,
            })
            .collect()
    };
    assert!(stream_updates(srv.frames().await).is_empty());

    srv.send(frame::Settings::ack());
    assert_eq!(stream_updates(srv.frames().await), [500]);

    srv.send(frame::Data::new(1.into(), Bytes::from(vec![0u8; 1_000])));
    let MessageKind::Data(data, _) = next(&rcv).await else {
        panic!("expected data")
    };
    assert_eq!(data.len(), 1_000);
    let frames = srv.frames().await;
    assert!(
        !frames
            .iter()
            .any(|frm| matches!(frm, Frame::Reset(rst) if rst.stream_id() == 1)),
        "{frames:?}"
    );
    assert!(!client.is_closed());
}

/// STATEMENT: A connection window configured below 65,535 is raised to 65,535, so consumed data
/// keeps replenishing the connection window instead of stalling the connection.
///
/// HOW:
/// - Configure connection windows of 0, 3 and 1,000, then receive and consume 32,000 bytes on
///   stream 1.
/// - Assert a connection `WindowUpdate` of 32,000 restores the full 65,535-byte window.
/// - Receive another 65,535 bytes, which the peer can send only with the full window, and
///   assert they all arrive and the client stays open.
#[ntex::test]
async fn small_connection_window_is_raised_to_default() {
    async fn receive(srv: &RawServer, rcv: &RecvStream, size: usize) {
        for chunk in vec![0u8; size].chunks(16_000) {
            srv.send(frame::Data::new(1.into(), Bytes::copy_from_slice(chunk)));
        }
        let mut received = 0;
        while received < size {
            match next(rcv).await {
                // dropping the capacity consumes the data
                MessageKind::Data(data, _cap) => received += data.len(),
                kind => panic!("unexpected message: {kind:?}"),
            }
        }
    }

    for window in [0, 3, 1_000] {
        let cfg = SharedCfg::new("CLI")
            .add(ntex_h2::ServiceConfig::new().set_initial_connection_window_size(window))
            .build();
        let (client, srv) = client_with_cfg(cfg).await;
        let (_snd, rcv) = request(&client, Method::GET, true).await;
        srv.response(1, HeaderMap::new(), false);
        assert!(matches!(next(&rcv).await, MessageKind::Headers { .. }));
        let _ = srv.frames().await;

        receive(&srv, &rcv, 32_000).await;
        let updates: Vec<_> = srv
            .frames()
            .await
            .into_iter()
            .filter_map(|frm| match frm {
                Frame::WindowUpdate(upd) if upd.stream_id().is_zero() => Some(upd.size_increment()),
                _ => None,
            })
            .collect();
        assert_eq!(updates, [32_000], "window: {window}");

        receive(&srv, &rcv, 65_535).await;
        let _ = srv.frames().await;
        assert!(!client.is_closed(), "window: {window}");
    }
}

/// STATEMENT: While the settings acknowledgment leaves a stream receive window negative, an
/// empty `Data` frame with END_STREAM ends the stream, and a frame with data is still rejected.
///
/// HOW:
/// - Configure an initial window of 10,000, open a stream before acknowledgment, receive 20,000
///   bytes, and hold their capacity unconsumed.
/// - Acknowledge settings, which leaves the stream window at -10,000.
/// - Send an empty `Data` frame with END_STREAM and assert it arrives as the empty end of the
///   payload, without a stream reset.
/// - On a new connection, send 1 byte instead and assert stream 1 is reset with
///   `Reason::FLOW_CONTROL_ERROR`; the client stays open in both cases.
#[ntex::test]
async fn negative_window_accepts_empty_end_of_stream() {
    const SENT: usize = 20_000;

    for (payload, eos) in [("", true), ("x", false)] {
        let (cli, srv) = IoTest::create();
        cli.remote_buffer_cap(1024 * 1024);
        srv.remote_buffer_cap(1024 * 1024);
        let cfg = SharedCfg::new("CLI")
            .add(ntex_h2::ServiceConfig::new().set_initial_window_size(10_000))
            .build();
        let client = SimpleClient::new(Io::new(cli, cfg), false, "localhost".into());
        let srv = RawServer {
            io: srv,
            codec: Codec::default(),
            buf: RefCell::new(BytesMut::new()),
        };
        srv.send(frame::Settings::default());
        sleep(Millis(20)).await;
        let preface = srv.io.read_any();
        srv.buf.borrow_mut().extend_from_slice(&preface[24..]);

        let (_snd, rcv) = request(&client, Method::POST, false).await;
        srv.response(1, HeaderMap::new(), false);
        for chunk in vec![0u8; SENT].chunks(16_000) {
            srv.send(frame::Data::new(1.into(), Bytes::copy_from_slice(chunk)));
        }
        let mut held = Vec::new();
        let mut received = 0;
        while received < SENT {
            match next(&rcv).await {
                MessageKind::Data(data, cap) => {
                    received += data.len();
                    held.push(cap);
                }
                MessageKind::Headers { .. } => {}
                kind => panic!("unexpected message: {kind:?}"),
            }
        }
        srv.send(frame::Settings::ack());
        let _ = srv.frames().await;

        srv.data(1, payload, eos);
        if eos {
            match next(&rcv).await {
                MessageKind::Eof(StreamEof::Data(data, _)) => assert!(data.is_empty()),
                kind => panic!("unexpected message: {kind:?}"),
            }
            let frames = srv.frames().await;
            assert!(
                !frames
                    .iter()
                    .any(|frm| matches!(frm, Frame::Reset(rst) if rst.stream_id() == 1)),
                "{frames:?}"
            );
        } else {
            assert_eq!(srv.reset(1).await, Reason::FLOW_CONTROL_ERROR);
        }
        assert!(!client.is_closed());
    }
}

/// STATEMENT: The padding of a `Data` frame with END_STREAM is released without a stream
/// `WindowUpdate`, since the peer has ended the stream.
///
/// HOW:
/// - Configure a 30-byte stream window, whose update threshold is 10 bytes, and send a request
///   without a body.
/// - Send a response and a `Data` frame with END_STREAM carrying 1 byte and 20 bytes of
///   padding, 22 flow-controlled bytes.
/// - Assert the byte arrives as the end of the payload and stream 1 is sent no `WindowUpdate`;
///   the client stays open.
#[ntex::test]
async fn padded_end_of_stream_skips_stream_window_update() {
    let cfg = SharedCfg::new("CLI")
        .add(ntex_h2::ServiceConfig::new().set_initial_window_size(30))
        .build();
    let (client, srv) = client_with_cfg(cfg).await;
    let (_snd, rcv) = request(&client, Method::GET, true).await;
    srv.response(1, HeaderMap::new(), false);

    // DATA with END_STREAM and PADDED, pad length 20, data "x"
    let mut frm = vec![0, 0, 22, 0, 0x9, 0, 0, 0, 1, 20, b'x'];
    frm.resize(9 + 22, 0);
    srv.io.write(frm);

    assert!(matches!(next(&rcv).await, MessageKind::Headers { .. }));
    match next(&rcv).await {
        MessageKind::Eof(StreamEof::Data(data, _)) => assert_eq!(&data[..], b"x"),
        kind => panic!("unexpected message: {kind:?}"),
    }
    let frames = srv.frames().await;
    assert!(
        !frames
            .iter()
            .any(|frm| matches!(frm, Frame::WindowUpdate(upd) if upd.stream_id() == 1)),
        "{frames:?}"
    );
    assert!(!client.is_closed());
}

/// STATEMENT: A `Data` frame rejected for the stream's `content-length` releases connection
/// capacity, and the reset stream is sent no `WindowUpdate`.
///
/// HOW:
/// - Configure a 65,535-byte connection window, whose update threshold is 16,383 bytes, and
///   send a request without a body.
/// - Send a response with `content-length: 16385` and a 16,384-byte `Data` frame, consume it,
///   and drain the client's frames.
/// - Send another 16,384-byte `Data` frame and assert `StreamError::WrongPayloadLength`.
/// - Assert the only `WindowUpdate` is a connection update of 16,384 bytes and stream 1 is
///   reset with `Reason::PROTOCOL_ERROR`; the client stays open.
#[ntex::test]
async fn rejected_data_skips_stream_window_update() {
    const SIZE: usize = 16_384;

    let cfg = SharedCfg::new("CLI")
        .add(ntex_h2::ServiceConfig::new().set_initial_connection_window_size(65_535))
        .build();
    let (client, srv) = client_with_cfg(cfg).await;
    let (_snd, rcv) = request(&client, Method::GET, true).await;
    srv.response(1, content_length("16385"), false);
    srv.send(frame::Data::new(1.into(), Bytes::from(vec![0u8; SIZE])));
    assert!(matches!(next(&rcv).await, MessageKind::Headers { .. }));
    let MessageKind::Data(data, cap) = next(&rcv).await else {
        panic!("expected data")
    };
    cap.consume(data.len() as u32);
    let _ = srv.frames().await;

    // the stream window has 32,768 bytes to reclaim with this frame, above
    // its update threshold
    srv.send(frame::Data::new(1.into(), Bytes::from(vec![0u8; SIZE])));
    assert_eq!(stream_error(&rcv).await, StreamError::WrongPayloadLength);
    let frames = srv.frames().await;
    let updates: Vec<_> = frames
        .iter()
        .filter_map(|frm| match frm {
            Frame::WindowUpdate(upd) => Some((upd.stream_id(), upd.size_increment())),
            _ => None,
        })
        .collect();
    assert_eq!(updates, [(StreamId::CON, 16_384)], "{frames:?}");
    assert!(
        frames.iter().any(|frm| matches!(
            frm,
            Frame::Reset(rst) if rst.stream_id() == 1 && rst.reason() == Reason::PROTOCOL_ERROR
        )),
        "{frames:?}"
    );
    assert!(!client.is_closed());
}

/// STATEMENT: Two endpoints that send more than their buffers hold at the same time both finish
/// (RFC 9113 §5.2.2).
///
/// HOW:
/// - Connect a client and a server with 4 KiB read and write backpressure marks over a transport
///   that holds 4 KiB in each direction.
/// - Send a 256 KiB request body and a 256 KiB response body at once.
/// - Assert both bodies arrive completely within five seconds.
#[ntex::test]
async fn both_endpoints_send_during_write_backpressure() {
    const SIZE: usize = 256 * 1024;

    fn size(kind: &MessageKind) -> usize {
        match kind {
            MessageKind::Data(data, _) | MessageKind::Eof(StreamEof::Data(data, _)) => data.len(),
            _ => 0,
        }
    }

    let (cli, srv) = IoTest::create();
    // like a socket, accept more output once the peer has read its input
    let ends = [cli.clone(), srv.clone()];
    ntex::rt::spawn(async move {
        loop {
            for io in &ends {
                if io.local_buffer(|buf| buf.is_empty()) {
                    io.remote_buffer_cap(4096);
                }
            }
            sleep(Millis(1)).await;
        }
    });
    let cfg = || {
        SharedCfg::new("TEST").add(
            IoConfig::new()
                .set_read_backpressure(4096)
                .set_write_backpressure(4096),
        )
    };

    let uploaded = Rc::new(Cell::new(0));
    let uploaded2 = uploaded.clone();
    let io = Io::new(srv, cfg());
    ntex::rt::spawn(async move {
        let _ = server::Server::new(async move |msg: Message| {
            uploaded2.set(uploaded2.get() + size(&msg.kind));
            if matches!(msg.kind, MessageKind::Headers { .. }) {
                let stream = msg.stream();
                stream
                    .send_response(StatusCode::OK, HeaderMap::new(), false)
                    .unwrap();
                stream.send_payload(vec![b's'; SIZE], true).await.unwrap();
            }
            Ok::<_, ()>(())
        })
        .run(io)
        .await;
    });

    let client = SimpleClient::new(Io::new(cli, cfg()), false, "localhost".into());
    let (snd, rcv) = request(&client, Method::POST, false).await;
    let upload = ntex::rt::spawn(async move { snd.send_payload(vec![b'c'; SIZE], true).await });

    let downloaded = Cell::new(0);
    let done = timeout(Millis(5_000), async {
        while downloaded.get() < SIZE {
            let msg = rcv.recv().await.expect("stream is closed");
            downloaded.set(downloaded.get() + size(&msg.kind));
        }
        upload.await.unwrap().unwrap();
        while uploaded.get() < SIZE {
            sleep(Millis(10)).await;
        }
    });
    assert!(
        done.await.is_ok(),
        "stalled, downloaded {}, uploaded {}",
        downloaded.get(),
        uploaded.get()
    );
    assert_eq!((downloaded.get(), uploaded.get()), (SIZE, SIZE));
}

/// STATEMENT: Replies to a peer that sends frames but does not read are bounded, and the
/// remaining frames are answered once it reads.
///
/// HOW:
/// - Connect a client with a 4 KiB write backpressure mark to a peer that does not read.
/// - Send 20000 `PING` frames, 340 KB, and assert the outstanding output stops just above the
///   mark plus 64 KiB.
/// - Let the peer read and assert every `PING` is acknowledged.
#[ntex::test]
async fn replies_are_bounded_during_write_backpressure() {
    const PINGS: usize = 20_000;

    let cfg = SharedCfg::new("CLI").add(IoConfig::new().set_write_backpressure(4096));
    let (_client, srv, io) = client_with_io(cfg.build()).await;

    srv.io.remote_buffer_cap(0);
    let mut buf = BytePages::default();
    for _ in 0..PINGS {
        let ping = frame::Ping::new([1; 8]);
        srv.codec.encode(ping.into(), &mut buf).unwrap();
    }
    srv.io.write(buf.freeze());
    sleep(Millis(200)).await;
    let limit = 4096 + 64 * 1024;
    let outstanding = io.write_outstanding();
    assert!((limit..limit + 1024).contains(&outstanding), "{outstanding}");

    srv.io.remote_buffer_cap(1024 * 1024);
    let mut acks = 0;
    for _ in 0..40 {
        let frames = srv.frames().await;
        acks += frames
            .iter()
            .filter(|frm| matches!(frm, Frame::Ping(ping) if ping.is_ack()))
            .count();
        if acks == PINGS {
            break;
        }
    }
    assert_eq!(acks, PINGS);
}

/// STATEMENT: While unread data fills most of the connection window, data consumed on another
/// stream keeps replenishing it, although it stays below the update threshold.
///
/// HOW:
/// - Configure a 100,000-byte connection window, whose update threshold is 25,000 bytes, and
///   leave 65,000 bytes of stream 1 unread.
/// - Consume 15,000 bytes on stream 3 and assert no connection `WindowUpdate` is sent, because
///   20,000 bytes of the window are left.
/// - Consume 4,000 more and assert an update of 19,000, which more than doubles the 16,000
///   bytes left.
/// - Consume 10,000 bytes, then fill the 25,000 bytes left with unread data of stream 5, and
///   assert the 10,000 bytes are returned although nothing is consumed anymore.
#[ntex::test]
async fn unread_streams_do_not_stall_connection_window() {
    let cfg = SharedCfg::new("CLI")
        .add(ntex_h2::ServiceConfig::new().set_initial_connection_window_size(100_000))
        .build();
    let (client, srv) = client_with_cfg(cfg).await;
    let mut streams = Vec::new();
    for id in [1, 3, 5] {
        streams.push(open_response(&client, &srv, id).await);
    }
    let _ = srv.frames().await;

    let _unread1 = receive(&srv, &streams[0], 1, 65_000).await;
    drop(receive(&srv, &streams[1], 3, 15_000).await);
    assert!(srv.window_updates(0).await.is_empty());
    drop(receive(&srv, &streams[1], 3, 4_000).await);
    assert_eq!(srv.window_updates(0).await, [19_000]);

    drop(receive(&srv, &streams[1], 3, 10_000).await);
    let _unread2 = receive(&srv, &streams[2], 5, 25_000).await;
    assert_eq!(srv.window_updates(0).await, [10_000]);
}

/// STATEMENT: A default stream window doubles up to 1,048,560 while the application consumes
/// all received data.
///
/// HOW:
/// - Receive a third of the current window, which makes an update due, and consume all of it.
/// - Assert the stream `WindowUpdate` restores twice the window, for each size from 65,535 to
///   524,280, and that the window of 1,048,560 is only restored.
#[ntex::test]
async fn stream_window_grows_while_data_is_consumed() {
    const MAX: i32 = 1_048_560;

    let (client, srv) = client().await;
    let stream = open_response(&client, &srv, 1).await;
    let _ = srv.frames().await;

    for window in [65_535, 131_070, 262_140, 524_280, MAX, MAX] {
        drop(receive(&srv, &stream, 1, window as usize / 3).await);
        let grown = MAX.min(window * 2);
        assert_eq!(
            srv.window_updates(1).await,
            [grown - window * 2 / 3],
            "window: {window}"
        );
    }
}

/// STATEMENT: A stream window does not grow before an update is due, if received data is left
/// unread or if the application configured the window size.
///
/// HOW:
/// - Consume 21,844 received bytes, one below the update threshold of the default window, and
///   assert no stream `WindowUpdate` is sent.
/// - Receive 21,945 bytes on another stream, consume all but the last 100 and assert the
///   update returns only the 21,845 consumed bytes.
/// - Configure a window of 65,535, consume 21,845 received bytes and assert the same update.
#[ntex::test]
async fn stream_window_keeps_size() {
    let (client, srv) = client().await;
    let stream = open_response(&client, &srv, 1).await;
    let _ = srv.frames().await;
    drop(receive(&srv, &stream, 1, 21_844).await);
    assert!(srv.window_updates(1).await.is_empty());

    let stream = open_response(&client, &srv, 3).await;
    let _ = srv.frames().await;
    let consumed = receive(&srv, &stream, 3, 21_845).await;
    let _unread = receive(&srv, &stream, 3, 100).await;
    drop(consumed);
    assert_eq!(srv.window_updates(3).await, [21_845]);

    let cfg = SharedCfg::new("CLI")
        .add(ntex_h2::ServiceConfig::new().set_initial_window_size(65_535))
        .build();
    let (client, srv) = client_with_cfg(cfg).await;
    let stream = open_response(&client, &srv, 1).await;
    let _ = srv.frames().await;
    drop(receive(&srv, &stream, 1, 21_845).await);
    assert_eq!(srv.window_updates(1).await, [21_845]);
}

/// STATEMENT: Stream windows of a connection grow together by at most half of the connection
/// window, and a stream returns its growth once it is closed and all its data is consumed.
///
/// HOW:
/// - Configure a connection window of 262,140, so two streams can double their windows. Consume
///   21,845 bytes on streams 1, 3 and 5, and assert only the first two windows grow.
/// - End stream 1 with unread data and assert the window of stream 5 still does not grow. Consume
///   the data and assert it does.
/// - End stream 3, which has no unread data, and assert the window of stream 7 grows.
#[ntex::test]
async fn stream_window_growth_is_limited_per_connection() {
    const RESTORED: [i32; 1] = [21_845];
    const GROWN: [i32; 1] = [65_535 + 21_845];

    async fn consume(srv: &RawServer, stream: &(SendStream, RecvStream), id: u32) -> Vec<i32> {
        drop(receive(srv, stream, id, 21_845).await);
        srv.window_updates(id).await
    }

    let cfg = SharedCfg::new("CLI")
        .add(ntex_h2::ServiceConfig::new().set_initial_connection_window_size(262_140))
        .build();
    let (client, srv) = client_with_cfg(cfg).await;
    let mut streams = Vec::new();
    for id in [1, 3, 5, 7] {
        streams.push(open_response(&client, &srv, id).await);
    }
    let _ = srv.frames().await;

    assert_eq!(consume(&srv, &streams[0], 1).await, GROWN);
    assert_eq!(consume(&srv, &streams[1], 3).await, GROWN);
    assert_eq!(consume(&srv, &streams[2], 5).await, RESTORED);

    let unread = receive(&srv, &streams[0], 1, 100).await;
    srv.data(1, "", true);
    assert!(matches!(next(&streams[0].1).await, MessageKind::Eof(_)));
    assert_eq!(consume(&srv, &streams[2], 5).await, RESTORED);
    drop(unread);
    assert_eq!(consume(&srv, &streams[2], 5).await, GROWN);

    srv.data(3, "", true);
    assert!(matches!(next(&streams[1].1).await, MessageKind::Eof(_)));
    assert_eq!(consume(&srv, &streams[3], 7).await, GROWN);
}
