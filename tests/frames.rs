use ntex_bytes::{BytePages, ByteString, Bytes, BytesMut};
use ntex_codec::{Decoder, Encoder};
use ntex_h2::frame::{self, Frame, FrameContinuationError, FrameError, Kind, Protocol, Reason, StreamId};
use ntex_h2::{Codec, EncoderError, hpack::DecoderError};
use ntex_http::HeaderMap;

const END_HEADERS: u8 = 0x4;

fn raw_frame(kind: u8, flags: u8, stream_id: u32, payload: &[u8]) -> BytesMut {
    let len = payload.len();
    let mut buf = BytesMut::new();
    buf.extend_from_slice(&[(len >> 16) as u8, (len >> 8) as u8, len as u8, kind, flags]);
    buf.extend_from_slice(&stream_id.to_be_bytes());
    buf.extend_from_slice(payload);
    buf
}

fn setting(id: u16, val: u32) -> Vec<u8> {
    let mut buf = id.to_be_bytes().to_vec();
    buf.extend_from_slice(&val.to_be_bytes());
    buf
}

fn decode(mut buf: BytesMut) -> Result<Option<Frame>, FrameError> {
    Codec::default().decode(&mut buf)
}

fn encode(codec: &Codec, frm: Frame) -> BytesMut {
    let mut buf = BytePages::default();
    codec.encode(frm, &mut buf).unwrap();
    BytesMut::copy_from_slice(buf.freeze())
}

/// STATEMENT: Malformed frame encodings produce their expected connection-level decoding
/// errors.
///
/// HOW:
/// - Build cases covering invalid settings, stream identifiers, payload lengths (including a
///   `GoAway` shorter than 8 octets), padding, continuation ordering, and HPACK encodings.
/// - Decode each case with a fresh codec and assert its exact `FrameError`, rejecting any
///   successful decode.
#[test]
fn malformed_frames_are_connection_errors() {
    let cases = [
        // SETTINGS
        (raw_frame(4, 0, 1, &[]), FrameError::InvalidStreamId),
        (
            raw_frame(4, 1, 0, &setting(1, 0)),
            FrameError::InvalidPayloadAckSettings,
        ),
        (raw_frame(4, 0, 0, &[0; 5]), FrameError::InvalidPayloadLength),
        (
            raw_frame(4, 0, 0, &setting(2, 2)),
            FrameError::InvalidSettingValue,
        ),
        (
            raw_frame(4, 0, 0, &setting(4, 1 << 31)),
            FrameError::InvalidInitialWindowSize,
        ),
        (
            raw_frame(4, 0, 0, &setting(5, 16_383)),
            FrameError::InvalidSettingValue,
        ),
        (
            raw_frame(4, 0, 0, &setting(5, 1 << 24)),
            FrameError::InvalidSettingValue,
        ),
        (
            raw_frame(4, 0, 0, &setting(8, 2)),
            FrameError::InvalidSettingValue,
        ),
        // PING
        (raw_frame(6, 0, 1, &[0; 8]), FrameError::InvalidStreamId),
        (raw_frame(6, 0, 0, &[0; 7]), FrameError::BadFrameSize),
        // WINDOW_UPDATE
        (raw_frame(8, 0, 0, &[0; 3]), FrameError::BadFrameSize),
        // RST_STREAM
        (raw_frame(3, 0, 1, &[0; 3]), FrameError::InvalidPayloadLength),
        (raw_frame(3, 0, 1, &[0; 5]), FrameError::InvalidPayloadLength),
        // GOAWAY
        (raw_frame(7, 0, 1, &[0; 8]), FrameError::InvalidStreamId),
        (raw_frame(7, 0, 0, &[0; 7]), FrameError::BadFrameSize),
        // PRIORITY
        (raw_frame(2, 0, 0, &[0, 0, 0, 3, 16]), FrameError::InvalidStreamId),
        // DATA, padded
        (raw_frame(0, 0x8, 1, &[]), FrameError::BadFrameSize),
        (raw_frame(0, 0x8, 1, &[3, 0, 0]), FrameError::TooMuchPadding),
        // CONTINUATION without HEADERS
        (
            raw_frame(9, END_HEADERS, 1, &[0x82]),
            FrameError::Continuation(FrameContinuationError::Unexpected),
        ),
        // HEADERS, invalid HPACK is a connection error
        (
            raw_frame(1, END_HEADERS, 1, &[0xbe]),
            FrameError::Hpack(DecoderError::InvalidTableIndex),
        ),
        // HEADERS, framing
        (raw_frame(1, END_HEADERS, 0, &[0x82]), FrameError::InvalidStreamId),
        (raw_frame(1, END_HEADERS | 0x8, 1, &[]), FrameError::BadFrameSize),
        (
            raw_frame(1, END_HEADERS | 0x20, 1, &[0; 4]),
            FrameError::BadFrameSize,
        ),
        // the pad length field does not count as a priority field
        (
            raw_frame(1, END_HEADERS | 0x28, 1, &[0; 5]),
            FrameError::BadFrameSize,
        ),
        (
            raw_frame(1, END_HEADERS | 0x8, 1, &[5, 0x82]),
            FrameError::TooMuchPadding,
        ),
        // HPACK, dynamic table size update above the maximum
        (
            raw_frame(1, END_HEADERS, 1, &[0x3f, 0xe2, 0x1f]),
            FrameError::Hpack(DecoderError::InvalidMaxDynamicSize),
        ),
        // HPACK, size update after a header field
        (
            raw_frame(1, END_HEADERS, 1, &[0x82, 0x20]),
            FrameError::Hpack(DecoderError::InvalidMaxDynamicSize),
        ),
        // HPACK, integer overflow
        (
            raw_frame(1, END_HEADERS, 1, &[0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x0f]),
            FrameError::Hpack(DecoderError::IntegerOverflow),
        ),
        // HPACK, invalid huffman string
        (
            raw_frame(1, END_HEADERS, 1, &[0x00, 0x81, 0xff, 0x01, b'a']),
            FrameError::Hpack(DecoderError::InvalidHuffmanCode),
        ),
    ];

    for (idx, (buf, err)) in cases.into_iter().enumerate() {
        match decode(buf) {
            Err(e) => assert_eq!(e, err, "case {idx}"),
            res => panic!("case {idx}: expected {err:?}, got {res:?}"),
        }
    }
}

/// STATEMENT: Header continuations enforce frame ordering and stream identity while accepting
/// partial input.
///
/// HOW:
/// - Interrupt an unfinished header block with `Ping` and assert
///   `FrameContinuationError::Expected`.
/// - Continue a block on another stream and assert `FrameContinuationError::UnknownStreamId`.
/// - Decode an unfinished block to `None`, supply its final continuation, and assert stream 1
///   has completed headers.
#[test]
fn continuation_sequence_errors() {
    // a non CONTINUATION frame interrupts the header block
    let codec = Codec::default();
    let mut buf = raw_frame(1, 0, 1, &[0x82]);
    buf.extend_from_slice(&raw_frame(6, 0, 0, &[0; 8]));
    assert_eq!(
        codec.decode(&mut buf).unwrap_err(),
        FrameError::Continuation(FrameContinuationError::Expected)
    );

    // CONTINUATION for a different stream
    let codec = Codec::default();
    let mut buf = raw_frame(1, 0, 1, &[0x82]);
    buf.extend_from_slice(&raw_frame(9, END_HEADERS, 3, &[0x84]));
    assert_eq!(
        codec.decode(&mut buf).unwrap_err(),
        FrameError::Continuation(FrameContinuationError::UnknownStreamId)
    );

    // a partial block waits for more data
    let codec = Codec::default();
    let mut buf = raw_frame(1, 0, 1, &[0x82, 0x86]);
    assert!(codec.decode(&mut buf).unwrap().is_none());
    let mut buf = raw_frame(9, END_HEADERS, 1, &[0x84]);
    let Some(Frame::Headers(hdrs)) = codec.decode(&mut buf).unwrap() else {
        panic!("expected headers")
    };
    assert_eq!(hdrs.stream_id(), 1);
    assert!(hdrs.is_end_headers());
}

/// STATEMENT: Priority frames decode without being encoded, and malformed priorities become
/// stream errors.
///
/// HOW:
/// - Decode a valid `Priority` frame and check its debug label, then assert encoding it
///   produces no bytes.
/// - Decode self-dependent and incorrectly sized priorities and assert their invalid-frame
///   kind, stream identifier, and exact error.
/// - Assert encoding either invalid frame also produces no bytes.
#[test]
fn priority_frames() {
    let frm = decode(raw_frame(2, 0, 3, &[0x80, 0, 0, 1, 16])).unwrap().unwrap();
    let Frame::Priority(prio) = frm else {
        panic!("expected priority frame: {frm:?}")
    };
    assert!(format!("{prio:?}").contains("Priority"));

    // PRIORITY frames are not encoded, the same for invalid frames
    let codec = Codec::default();
    assert!(encode(&codec, Frame::Priority(prio)).is_empty());

    // self dependency and bad length are stream errors
    for (payload, err) in [
        (&[0, 0, 0, 3, 16][..], FrameError::InvalidDependencyId),
        (&[0, 0, 0, 1][..], FrameError::InvalidPayloadLength),
    ] {
        match decode(raw_frame(2, 0, 3, payload)) {
            Ok(Some(Frame::Invalid(frm))) => {
                assert_eq!(frm.kind(), Kind::Priority);
                assert_eq!(frm.stream_id(), 3);
                assert_eq!(frm.error(), err);
                assert!(encode(&codec, frm.into()).is_empty());
            }
            res => panic!("expected invalid frame: {res:?}"),
        }
    }
}

/// STATEMENT: After the first frame, the decoder consumes unknown frame types without preventing
/// subsequent known-frame decoding.
///
/// HOW:
/// - Decode a `Settings` frame first, as a peer's connection preface does.
/// - Prefix a `Ping` frame with an unknown frame and assert its payload is decoded and the
///   buffer is exhausted.
/// - Decode a buffer containing only an unknown frame and assert it is consumed with no decoded
///   frame.
#[test]
fn unknown_frames_are_skipped() {
    let codec = Codec::default();
    let mut buf = raw_frame(4, 0, 0, b"");
    assert!(matches!(
        codec.decode(&mut buf).unwrap(),
        Some(Frame::Settings(_))
    ));

    let mut buf = raw_frame(0xfa, 0xff, 5, b"ignored");
    buf.extend_from_slice(&raw_frame(6, 0, 0, b"12345678"));
    let Some(Frame::Ping(ping)) = codec.decode(&mut buf).unwrap() else {
        panic!("expected ping")
    };
    assert_eq!(ping.payload(), b"12345678");
    assert!(buf.is_empty());

    // only unknown frames
    let mut buf = raw_frame(0x20, 0, 0, b"x");
    assert!(codec.decode(&mut buf).unwrap().is_none());
    assert!(buf.is_empty());
}

/// STATEMENT: A first frame of unknown type is an invalid connection preface (RFC 9113 §3.4).
///
/// HOW:
/// - Decode an unknown frame followed by `Settings` with a new `Codec` and assert
///   `FrameError::InvalidPreface` instead of a skipped frame.
#[test]
fn unknown_first_frame_is_rejected() {
    let mut buf = raw_frame(0xee, 0, 0, b"x");
    buf.extend_from_slice(&raw_frame(4, 0, 0, b""));
    assert_eq!(
        Codec::default().decode(&mut buf).unwrap_err(),
        FrameError::InvalidPreface
    );
}

/// STATEMENT: Settings values and acknowledgments survive encoding while unknown settings are
/// ignored.
///
/// HOW:
/// - Configure supported settings, check their debug field names, and assert the encoded and
///   decoded values match with no acknowledgment flag.
/// - Decode an unknown setting alongside explicit connect-protocol and header-table settings,
///   asserting the recognized values and debug field.
/// - Round-trip `Settings::ack` and assert both its acknowledgment accessor and debug marker.
#[test]
fn settings_roundtrip() {
    let mut settings = frame::Settings::default();
    settings.set_enable_push(false);
    settings.set_max_concurrent_streams(Some(10));
    settings.set_initial_window_size(Some(65_535));
    settings.set_max_frame_size(32_768);
    settings.set_max_header_list_size(Some(8192));
    settings.set_enable_connect_protocol(Some(1));

    let dbg = format!("{settings:?}");
    for field in [
        "enable_push",
        "max_concurrent_streams",
        "initial_window_size",
        "max_frame_size",
        "max_header_list_size",
        "enable_connect_protocol",
    ] {
        assert!(dbg.contains(field), "{field} is missing in {dbg}");
    }

    let buf = encode(&Codec::default(), settings.into());
    let Some(Frame::Settings(decoded)) = decode(buf).unwrap() else {
        panic!("expected settings")
    };
    assert!(!decoded.is_ack());
    assert_eq!(decoded.header_table_size(), None);
    assert_eq!(decoded.is_push_enabled(), Some(false));
    assert_eq!(decoded.max_concurrent_streams(), Some(10));
    assert_eq!(decoded.initial_window_size(), Some(65_535));
    assert_eq!(decoded.max_frame_size(), Some(32_768));
    assert_eq!(decoded.max_header_list_size(), Some(8192));
    assert_eq!(decoded.is_extended_connect_protocol_enabled(), Some(true));

    // unknown settings are ignored
    let mut payload = setting(0x99, 7);
    payload.extend_from_slice(&setting(8, 0));
    payload.extend_from_slice(&setting(1, 1024));
    let Some(Frame::Settings(decoded)) = decode(raw_frame(4, 0, 0, &payload)).unwrap() else {
        panic!("expected settings")
    };
    assert_eq!(decoded.is_extended_connect_protocol_enabled(), Some(false));
    assert_eq!(decoded.header_table_size(), Some(1024));
    assert!(format!("{decoded:?}").contains("header_table_size"));

    // ack
    let buf = encode(&Codec::default(), frame::Settings::ack().into());
    let Some(Frame::Settings(decoded)) = decode(buf).unwrap() else {
        panic!("expected settings")
    };
    assert!(decoded.is_ack());
    assert!(format!("{decoded:?}").contains("ACK"));
}

/// STATEMENT: A decoded `SETTINGS_HEADER_TABLE_SIZE` is re-encoded with identifier 1 and the
/// same value.
///
/// HOW:
/// - Decode a raw `Settings` frame containing only setting 1 with value 2048 and assert
///   `header_table_size` is `Some(2048)`.
/// - Encode the decoded frame and assert the output equals the raw input frame.
#[test]
fn settings_header_table_size_reencoded() {
    let raw = raw_frame(4, 0, 0, &setting(1, 2048));
    let Some(Frame::Settings(decoded)) = decode(raw.clone()).unwrap() else {
        panic!("expected settings")
    };
    assert_eq!(decoded.header_table_size(), Some(2048));
    assert_eq!(encode(&Codec::default(), decoded.into()), raw);
}

/// STATEMENT: A decoded `Settings` frame that repeats a value unchanged equals the settings
/// built with its last values, while a changed repeat keeps the last value.
///
/// HOW:
/// - Decode `SETTINGS_ENABLE_PUSH` and `SETTINGS_INITIAL_WINDOW_SIZE` each repeated with the
///   same value, and assert equality with settings built from those values.
/// - Decode an initial window of 20 followed by 10, and assert it reports 10.
#[test]
fn settings_repeated_values() {
    let mut payload = setting(2, 1);
    payload.extend_from_slice(&setting(4, 10));
    payload.extend_from_slice(&setting(2, 1));
    payload.extend_from_slice(&setting(4, 10));
    let Some(Frame::Settings(decoded)) = decode(raw_frame(4, 0, 0, &payload)).unwrap() else {
        panic!("expected settings")
    };
    let mut settings = frame::Settings::default();
    settings.set_enable_push(true);
    settings.set_initial_window_size(Some(10));
    assert_eq!(decoded, settings);

    let mut payload = setting(4, 20);
    payload.extend_from_slice(&setting(4, 10));
    let Some(Frame::Settings(decoded)) = decode(raw_frame(4, 0, 0, &payload)).unwrap() else {
        panic!("expected settings")
    };
    assert_eq!(decoded.initial_window_size(), Some(10));
}

/// STATEMENT: Control frames preserve payloads and reasons while ignoring the reserved window-
/// update bit.
///
/// HOW:
/// - Round-trip a non-acknowledgment `Ping` and assert its eight payload bytes.
/// - Decode `WindowUpdate` with its reserved bit set, assert stream 3 and increment 256, then
///   verify re-encoding clears that bit.
/// - Change a `Reset` reason before encoding and assert stream 5 and `Reason::REFUSED_STREAM`
///   after decoding.
#[test]
fn control_frames_roundtrip() {
    let codec = Codec::default();

    let buf = encode(&codec, frame::Ping::new(*b"abcdefgh").into());
    let Some(Frame::Ping(ping)) = decode(buf).unwrap() else {
        panic!("expected ping")
    };
    assert!(!ping.is_ack());
    assert_eq!(ping.into_payload(), *b"abcdefgh");

    // the reserved bit is ignored
    let Some(Frame::WindowUpdate(upd)) = decode(raw_frame(8, 0, 3, &[0x80, 0, 1, 0])).unwrap() else {
        panic!("expected window update")
    };
    assert_eq!(upd.stream_id(), 3);
    assert_eq!(upd.size_increment(), 256);
    let buf = encode(&codec, upd.into());
    assert_eq!(&buf[9..], &[0, 0, 1, 0]);

    let rst = frame::Reset::new(5.into(), Reason::CANCEL).set_reason(Reason::REFUSED_STREAM);
    let buf = encode(&codec, rst.into());
    let Some(Frame::Reset(rst)) = decode(buf).unwrap() else {
        panic!("expected reset")
    };
    assert_eq!(rst.stream_id(), 5);
    assert_eq!(rst.reason(), Reason::REFUSED_STREAM);
}

/// STATEMENT: Encoding rejects oversized data without writing bytes and accepts it after
/// increasing the limit.
///
/// HOW:
/// - Encode `Data` at the current send frame-size limit and assert output is produced.
/// - Exceed the limit by one byte and assert `EncoderError::MaxSizeExceeded`, its display text,
///   and an empty output buffer.
/// - Increase the limit by one and assert the same payload size can be encoded.
#[test]
fn oversized_data_is_not_encoded() {
    let codec = Codec::default();
    let max = codec.send_frame_size() as usize;

    let data = frame::Data::new(1.into(), Bytes::from(vec![0; max]));
    assert!(!encode(&codec, data.into()).is_empty());

    let data = frame::Data::new(1.into(), Bytes::from(vec![0; max + 1]));
    let mut buf = BytePages::default();
    let err = codec.encode(data.into(), &mut buf).unwrap_err();
    assert_eq!(err, EncoderError::MaxSizeExceeded);
    assert_eq!(err.to_string(), "Max size exceeded");
    assert!(buf.freeze().is_empty());

    codec.set_send_frame_size(max + 1);
    let data = frame::Data::new(1.into(), Bytes::from(vec![0; max + 1]));
    assert!(!encode(&codec, data.into()).is_empty());
}

/// STATEMENT: Frame debug output identifies each tested frame variant, including invalid
/// frames.
///
/// HOW:
/// - Construct data, headers, settings, ping, go-away, window-update, and reset frames, plus an
///   invalid self-dependent priority.
/// - Format each as debug text and assert it contains the expected variant label.
#[test]
fn frame_debug() {
    let hdrs = frame::Headers::new(
        1.into(),
        frame::PseudoHeaders::response(ntex_http::StatusCode::OK),
        HeaderMap::new(),
        false,
    );
    let frames: [(Frame, &str); 8] = [
        (frame::Data::new(1.into(), Bytes::new()).into(), "Data"),
        (hdrs.into(), "Headers"),
        (frame::Settings::default().into(), "Settings"),
        (frame::Ping::new([0; 8]).into(), "Ping"),
        (frame::GoAway::new(Reason::NO_ERROR).into(), "GoAway"),
        (frame::WindowUpdate::new(1.into(), 1).into(), "WindowUpdate"),
        (frame::Reset::new(1.into(), Reason::CANCEL).into(), "Reset"),
        (
            decode(raw_frame(2, 0, 1, &[0, 0, 0, 1, 0])).unwrap().unwrap(),
            "InvalidFrame",
        ),
    ];
    for (frm, name) in frames {
        let dbg = format!("{frm:?}");
        assert!(dbg.contains(name), "{dbg} does not contain {name}");
    }
}

/// STATEMENT: Known reason codes have stable conversions and distinct descriptions, with an
/// unknown fallback.
///
/// HOW:
/// - Check all fourteen known `Reason` values against their numeric codes and debug names,
///   round-trip conversions, and display descriptions.
/// - Assert known descriptions are distinct and never use the unknown fallback.
/// - Convert code `0x1f` and assert debug output is `Reason(1f)` and display output is "unknown
///   reason".
#[test]
fn reason_codes() {
    let known = [
        (Reason::NO_ERROR, "NO_ERROR"),
        (Reason::PROTOCOL_ERROR, "PROTOCOL_ERROR"),
        (Reason::INTERNAL_ERROR, "INTERNAL_ERROR"),
        (Reason::FLOW_CONTROL_ERROR, "FLOW_CONTROL_ERROR"),
        (Reason::SETTINGS_TIMEOUT, "SETTINGS_TIMEOUT"),
        (Reason::STREAM_CLOSED, "STREAM_CLOSED"),
        (Reason::FRAME_SIZE_ERROR, "FRAME_SIZE_ERROR"),
        (Reason::REFUSED_STREAM, "REFUSED_STREAM"),
        (Reason::CANCEL, "CANCEL"),
        (Reason::COMPRESSION_ERROR, "COMPRESSION_ERROR"),
        (Reason::CONNECT_ERROR, "CONNECT_ERROR"),
        (Reason::ENHANCE_YOUR_CALM, "ENHANCE_YOUR_CALM"),
        (Reason::INADEQUATE_SECURITY, "INADEQUATE_SECURITY"),
        (Reason::HTTP_1_1_REQUIRED, "HTTP_1_1_REQUIRED"),
    ];
    let mut descriptions = std::collections::HashSet::new();
    for (code, (reason, name)) in known.into_iter().enumerate() {
        assert_eq!(u32::from(reason), code as u32);
        assert_eq!(Reason::from(code as u32), reason);
        assert_eq!(format!("{reason:?}"), name);
        assert_eq!(reason.to_string(), reason.description());
        assert_ne!(reason.description(), "unknown reason");
        assert!(descriptions.insert(reason.description().to_string()));
    }

    let unknown = Reason::from(0x1f);
    assert_eq!(format!("{unknown:?}"), "Reason(1f)");
    assert_eq!(unknown.to_string(), "unknown reason");
}

/// STATEMENT: `Data`, `GoAway`, and `Settings` frames encode and decode cleanly across payload
/// size thresholds and `BytePages` page boundaries.
///
/// HOW:
/// - Round-trip `Data` frames (unpadded and padded) with empty, 4096-byte, and 4097-byte
///   payloads and verify payloads and flags.
/// - Round-trip `GoAway` frames with empty, 4096-byte, and 4097-byte debug data and verify
///   `last_stream_id`, `reason`, and `data`.
/// - Pre-fill a `BytePages` buffer near its 8 KiB page boundary so encoding a multi-field
///   `Settings` frame spills across pages, then decode the trailing frame and verify every field.
#[test]
fn data_goaway_and_settings_page_boundary_roundtrip() {
    let codec = Codec::default();

    for len in [0usize, 4096, 4097] {
        let payload = Bytes::from(vec![0x5a; len]);

        let mut unpadded = frame::Data::new(3.into(), payload.clone());
        unpadded.set_end_stream();
        let Some(Frame::Data(decoded)) = decode(encode(&codec, unpadded.into())).unwrap() else {
            panic!("expected unpadded DATA for len={len}")
        };
        assert_eq!(decoded.stream_id(), 3);
        assert!(decoded.is_end_stream());
        assert_eq!(decoded.payload(), &payload);

        let mut padded = frame::Data::new(5.into(), payload.clone());
        padded.set_padded();
        let Some(Frame::Data(decoded)) = decode(encode(&codec, padded.into())).unwrap() else {
            panic!("expected padded DATA for len={len}")
        };
        assert_eq!(decoded.stream_id(), 5);
        assert!(!decoded.is_end_stream());
        assert_eq!(decoded.payload(), &payload);

        let goaway = frame::GoAway::new(Reason::ENHANCE_YOUR_CALM)
            .set_last_stream_id(7.into())
            .set_data(payload.clone());
        let Some(Frame::GoAway(decoded)) = decode(encode(&codec, goaway.into())).unwrap() else {
            panic!("expected GOAWAY for len={len}")
        };
        assert_eq!(decoded.last_stream_id(), 7);
        assert_eq!(decoded.reason(), Reason::ENHANCE_YOUR_CALM);
        assert_eq!(decoded.data(), &payload);
    }

    // Spill SETTINGS across a BytePages page boundary
    let mut settings = frame::Settings::default();
    settings.set_enable_push(false);
    settings.set_max_concurrent_streams(Some(64));
    settings.set_initial_window_size(Some(131_072));
    settings.set_max_frame_size(32_768);
    settings.set_max_header_list_size(Some(16_384));
    settings.set_enable_connect_protocol(Some(1));

    let prefix_len = 8192 - 12;
    let mut pages = BytePages::default();
    pages.extend_from_slice(&vec![0u8; prefix_len]);
    codec.encode(settings.into(), &mut pages).unwrap();

    let all = pages.freeze();
    let tail = BytesMut::copy_from_slice(&all[prefix_len..]);
    let Some(Frame::Settings(decoded)) = decode(tail).unwrap() else {
        panic!("expected SETTINGS after page boundary")
    };
    assert_eq!(decoded.is_push_enabled(), Some(false));
    assert_eq!(decoded.max_concurrent_streams(), Some(64));
    assert_eq!(decoded.initial_window_size(), Some(131_072));
    assert_eq!(decoded.max_frame_size(), Some(32_768));
    assert_eq!(decoded.max_header_list_size(), Some(16_384));
    assert_eq!(decoded.is_extended_connect_protocol_enabled(), Some(true));
}

/// STATEMENT: Frame decoding errors map to the expected protocol reasons and have nonempty
/// display text.
///
/// HOW:
/// - Enumerate frame-size, flow-control, header-limit, HPACK, and protocol errors with their
///   expected `Reason` values.
/// - Assert `FrameError::reason` matches each mapping and its display text is nonempty.
#[test]
fn frame_error_reasons() {
    let cases = [
        (FrameError::BadFrameSize, Reason::FRAME_SIZE_ERROR),
        (FrameError::MaxFrameSize, Reason::FRAME_SIZE_ERROR),
        (FrameError::InvalidPayloadLength, Reason::FRAME_SIZE_ERROR),
        (FrameError::InvalidPayloadAckSettings, Reason::FRAME_SIZE_ERROR),
        (FrameError::InvalidInitialWindowSize, Reason::FLOW_CONTROL_ERROR),
        (FrameError::TooManyHeaders(1.into()), Reason::REFUSED_STREAM),
        (
            FrameError::Hpack(DecoderError::InvalidUtf8),
            Reason::PROTOCOL_ERROR,
        ),
        (
            FrameError::Hpack(DecoderError::InvalidStatusCode),
            Reason::PROTOCOL_ERROR,
        ),
        (
            FrameError::Hpack(DecoderError::InvalidPseudoheader),
            Reason::PROTOCOL_ERROR,
        ),
        (
            FrameError::Hpack(DecoderError::InvalidTableIndex),
            Reason::COMPRESSION_ERROR,
        ),
        (
            FrameError::Hpack(DecoderError::IntegerOverflow),
            Reason::COMPRESSION_ERROR,
        ),
        (FrameError::TooMuchPadding, Reason::PROTOCOL_ERROR),
        (FrameError::InvalidSettingValue, Reason::PROTOCOL_ERROR),
        (FrameError::InvalidStreamId, Reason::PROTOCOL_ERROR),
        (FrameError::MalformedMessage, Reason::PROTOCOL_ERROR),
        (FrameError::InvalidDependencyId, Reason::PROTOCOL_ERROR),
        (FrameError::UnexpectedPushPromise, Reason::PROTOCOL_ERROR),
        (
            FrameError::Continuation(FrameContinuationError::MaxContinuations),
            Reason::PROTOCOL_ERROR,
        ),
    ];
    for (err, reason) in cases {
        assert_eq!(err.reason(), reason, "{err:?}");
        assert!(!err.to_string().is_empty());
    }
}

/// STATEMENT: Protocol identifiers preserve their value through string, byte, and owned-string
/// conversions.
///
/// HOW:
/// - Create a `Protocol` for `websocket` and assert its string, byte, and debug representations
///   and string conversion equality.
/// - Convert a clone into `ByteString`, assert its value, and convert it back to the original
///   protocol.
#[test]
fn protocol_conversions() {
    let proto = Protocol::from_static("websocket");
    assert_eq!(proto.as_str(), "websocket");
    assert_eq!(proto.as_ref(), b"websocket");
    assert_eq!(format!("{proto:?}"), "\"websocket\"");
    assert_eq!(Protocol::from("websocket"), proto);

    let s: ByteString = proto.clone().into();
    assert_eq!(s, "websocket");
    assert_eq!(Protocol::from(s), proto);
}

/// STATEMENT: Stream identifiers preserve initiator parity, boundary handling, and reserved-bit
/// parsing.
///
/// HOW:
/// - Check client stream 1, server stream 2, and connection stream zero against their initiator
///   predicates, and assert the next client identifier is 3.
/// - Assert advancing `StreamId::MAX` fails while the preceding same-parity identifier advances
///   to the maximum.
/// - Parse stream 5 with and without the reserved bit and assert both the identifier and
///   reported bit state.
#[test]
fn stream_ids() {
    let id = StreamId::from(1);
    assert!(id.is_client_initiated());
    assert!(!id.is_server_initiated());
    assert_eq!(id.next_id().unwrap(), 3);

    let id = StreamId::from(2);
    assert!(id.is_server_initiated());
    assert!(!id.is_client_initiated());

    let zero = StreamId::zero();
    assert!(zero.is_zero());
    assert_eq!(zero, StreamId::CON);
    assert!(!zero.is_client_initiated());
    assert!(!zero.is_server_initiated());

    assert!(StreamId::MAX.next_id().is_err());
    assert_eq!(
        StreamId::from((u32::MAX >> 1) - 2).next_id().unwrap(),
        StreamId::MAX
    );

    // the reserved bit is reported and cleared
    assert_eq!(StreamId::parse(&[0x80, 0, 0, 5]), (StreamId::from(5), true));
    assert_eq!(StreamId::parse(&[0, 0, 0, 5]), (StreamId::from(5), false));
}

/// STATEMENT: Frame-type bytes map to their defined kinds, with unsupported types classified as
/// unknown.
///
/// HOW:
/// - Enumerate the expected `Kind` for type bytes zero through nine and assert `Kind::new`
///   matches each.
/// - Assert type byte `0xff` also maps to `Kind::Unknown`.
#[test]
fn frame_kinds() {
    let kinds = [
        Kind::Data,
        Kind::Headers,
        Kind::Priority,
        Kind::Reset,
        Kind::Settings,
        Kind::Unknown,
        Kind::Ping,
        Kind::GoAway,
        Kind::WindowUpdate,
        Kind::Continuation,
    ];
    for (byte, kind) in kinds.into_iter().enumerate() {
        assert_eq!(Kind::new(byte as u8), kind);
    }
    assert_eq!(Kind::new(0xff), Kind::Unknown);
}
