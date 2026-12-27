use std::{cell::RefCell, cmp, fmt, rc::Rc};

use ntex_bytes::{BytePages, ByteString, Bytes, BytesMut, SpareWriter};
use ntex_http::{HeaderMap, HeaderName, Method, StatusCode, header};

use crate::hpack;

use super::priority::StreamDependency;
use super::{Frame, FrameError, HEADER_LEN, Head, Kind, Protocol, StreamId, util};

/// A `HEADERS` frame with its decoded header block (RFC 9113 §6.2).
///
/// Carries request headers, response headers or trailers. A received header block that
/// spans `CONTINUATION` frames is combined into one `Headers` frame.
#[derive(Clone, PartialEq, Eq)]
pub struct Headers {
    stream_id: StreamId,
    header_block: HeaderBlock,
    flags: HeadersFlag,
}

/// Flags carried by a HEADERS frame.
#[derive(Copy, Clone, Eq, PartialEq)]
pub struct HeadersFlag(u8);

/// Decoded HTTP/2 pseudo-header fields.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PseudoHeaders {
    /// Request `:method`.
    pub method: Option<Method>,
    /// Request `:scheme`.
    pub scheme: Option<ByteString>,
    /// Request `:authority`.
    pub authority: Option<ByteString>,
    /// Request `:path`.
    pub path: Option<ByteString>,
    /// Extended CONNECT `:protocol` (RFC 8441).
    pub protocol: Option<Protocol>,
    /// Response `:status`.
    pub status: Option<StatusCode>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct HeaderBlock {
    /// Regular header fields
    fields: HeaderMap,

    /// Pseudo-header fields, kept apart because they must precede regular fields
    /// (RFC 9113 §8.3)
    pseudo: PseudoHeaders,
}

const END_STREAM: u8 = 0x1;
const END_HEADERS: u8 = 0x4;
const PADDED: u8 = 0x8;
const PRIORITY: u8 = 0x20;
const ALL: u8 = END_STREAM | END_HEADERS | PADDED | PRIORITY;

/// Max number of spare header maps kept per thread.
///
/// Matches the default maximum concurrent streams: a client may send the headers of all
/// concurrent requests before the first one completes.
const HDRS_MAP_POOL_SIZE: usize = 256;

/// A header map with a larger capacity is not reused.
const HDRS_MAP_MAX_CAPACITY: usize = 64;

/// Capacity of a new header map; a header map with a smaller capacity is not reused.
///
/// Typical request headers fit without growing the map.
const HDRS_MAP_CAPACITY: usize = 8;

thread_local! {
    static HDRS_MAP_POOL: RefCell<Vec<HeaderMap>> = const { RefCell::new(Vec::new()) };
}

/// Takes an empty header map from the per-thread pool, or allocates a new one.
///
/// Return the map with [`release_header_map`]. Encoding an owned [`Headers`] frame
/// releases its map. [`StreamRef::send_response`](crate::StreamRef::send_response) and
/// [`StreamRef::send_trailers`](crate::StreamRef::send_trailers) only borrow the map;
/// release it after sending.
pub fn get_header_map() -> HeaderMap {
    HDRS_MAP_POOL
        .try_with(|pool| pool.borrow_mut().pop())
        .ok()
        .flatten()
        .unwrap_or_else(|| HeaderMap::with_capacity(HDRS_MAP_CAPACITY))
}

/// Returns an unused header map to the per-thread pool.
///
/// The map is cleared, and decoding a later header block reuses its allocation. Maps with
/// a capacity below 8 or above 64 are dropped, as are maps beyond the pool limit of 256.
/// Encoding an owned [`Headers`] frame releases its map.
pub fn release_header_map(mut map: HeaderMap) {
    let cap = map.capacity();
    if !(HDRS_MAP_CAPACITY..=HDRS_MAP_MAX_CAPACITY).contains(&cap) {
        return;
    }
    map.clear();
    let _ = HDRS_MAP_POOL.try_with(|pool| {
        let mut pool = pool.borrow_mut();
        if pool.len() < HDRS_MAP_POOL_SIZE {
            pool.push(map);
        }
    });
}

/// Deprecated alias of [`release_header_map`].
#[deprecated(since = "4.4.4", note = "use `release_header_map`")]
#[doc(hidden)]
pub fn recycle_header_map(map: HeaderMap) {
    release_header_map(map);
}

// ===== impl Headers =====

impl Headers {
    /// Creates a `HEADERS` frame with `END_HEADERS` set; `eof` sets `END_STREAM`.
    pub fn new(stream_id: StreamId, pseudo: PseudoHeaders, fields: HeaderMap, eof: bool) -> Self {
        let mut flags = HeadersFlag::default();
        if eof {
            flags.set_end_stream();
        }
        Headers {
            flags,
            stream_id,
            header_block: HeaderBlock { fields, pseudo },
        }
    }

    /// Creates a trailers frame: no pseudo-headers, with `END_HEADERS` and `END_STREAM`
    /// set.
    pub fn trailers(stream_id: StreamId, fields: HeaderMap) -> Self {
        let mut flags = HeadersFlag::default();
        flags.set_end_stream();

        Headers {
            stream_id,
            flags,
            header_block: HeaderBlock {
                fields,
                pseudo: PseudoHeaders::default(),
            },
        }
    }

    /// Parses a `HEADERS` frame payload without HPACK decoding.
    ///
    /// Strips the pad length, priority fields and padding from `src`, leaving the header
    /// block fragment for [`load_hpack`](Self::load_hpack).
    ///
    /// Fails with [`FrameError::InvalidStreamId`] on stream 0,
    /// [`FrameError::BadFrameSize`] if the payload is too short for its pad length or
    /// priority fields, [`FrameError::TooMuchPadding`] if the padding does not fit, and
    /// [`FrameError::InvalidDependencyId`] if the stream depends on itself.
    pub fn load(head: Head, src: &mut Bytes) -> Result<Self, FrameError> {
        match Self::load_head(head, src)? {
            (_, true) => Err(FrameError::InvalidDependencyId),
            (frame, false) => Ok(frame),
        }
    }

    /// Same as [`load`](Self::load), but returns whether the stream depends on itself
    /// instead of failing.
    ///
    /// A self-dependency is a stream error; the header block still must be decoded to keep
    /// the HPACK state in sync.
    pub(crate) fn load_head(head: Head, src: &mut Bytes) -> Result<(Self, bool), FrameError> {
        let flags = HeadersFlag::load(head.flag());
        let mut self_dependency = false;

        if head.stream_id().is_zero() {
            return Err(FrameError::InvalidStreamId);
        }

        let pad = if flags.is_padded() {
            if src.is_empty() {
                return Err(FrameError::BadFrameSize);
            }
            let pad = src[0] as usize;
            src.advance_to(1);
            pad
        } else {
            0
        };

        if flags.is_priority() {
            if src.len() < 5 {
                return Err(FrameError::BadFrameSize);
            }
            let stream_dep = StreamDependency::load(&src[..5])?;

            self_dependency = stream_dep.dependency_id() == head.stream_id();
            src.advance_to(5);
        }

        if pad > 0 {
            if pad > src.len() {
                return Err(FrameError::TooMuchPadding);
            }
            src.truncate(src.len() - pad);
        }

        let frame = Headers {
            flags,
            stream_id: head.stream_id(),
            header_block: HeaderBlock {
                fields: get_header_map(),
                pseudo: PseudoHeaders::default(),
            },
        };
        Ok((frame, self_dependency))
    }

    /// Returns the stream ID and flags of a frame whose header block continues in
    /// `CONTINUATION` frames, and releases the frame's header map.
    pub(crate) fn into_head(self) -> (StreamId, HeadersFlag) {
        release_header_map(self.header_block.fields);
        (self.stream_id, self.flags)
    }

    /// Creates a frame for a header block received in `CONTINUATION` frames.
    pub(crate) fn from_head(stream_id: StreamId, mut flags: HeadersFlag) -> Self {
        flags.set_end_headers();
        Headers {
            flags,
            stream_id,
            header_block: HeaderBlock {
                fields: get_header_map(),
                pseudo: PseudoHeaders::default(),
            },
        }
    }

    /// Decodes the HPACK header block.
    ///
    /// A rejected block is still decoded to the end to keep the HPACK state in sync.
    ///
    /// Fails with:
    /// - [`FrameError::Hpack`] if HPACK decoding fails;
    /// - [`FrameError::MalformedMessage`] if a field has an invalid name or value, a
    ///   pseudo-header is unknown, repeated or follows a regular field, or a field is
    ///   connection-specific, has edge whitespace or is a `te` other than `trailers`
    ///   (RFC 9113 §8.2, §8.3);
    /// - [`FrameError::TooManyHeaders`] if the block has more than `max_headers` regular
    ///   fields, or its header list size (name + value + 32 per field, RFC 9113 §6.5.2)
    ///   exceeds `max_list_size`.
    pub fn load_hpack(
        &mut self,
        src: &mut Bytes,
        decoder: &mut hpack::Decoder,
        max_headers: usize,
        max_list_size: usize,
    ) -> Result<(), FrameError> {
        self.header_block
            .load(self.stream_id, src, decoder, max_headers, max_list_size)
    }

    /// Returns the associated stream identifier.
    pub fn stream_id(&self) -> StreamId {
        self.stream_id
    }

    /// Returns `true` if the `END_HEADERS` flag is set: no `CONTINUATION` frame follows.
    pub fn is_end_headers(&self) -> bool {
        self.flags.is_end_headers()
    }

    /// Sets the `END_HEADERS` flag.
    pub fn set_end_headers(&mut self) {
        self.flags.set_end_headers();
    }

    /// Returns `true` if the `END_STREAM` flag is set: the headers close the sender's side
    /// of the stream.
    pub fn is_end_stream(&self) -> bool {
        self.flags.is_end_stream()
    }

    /// Sets the `END_STREAM` flag.
    pub fn set_end_stream(&mut self) {
        self.flags.set_end_stream();
    }

    /// Consumes the frame and returns its pseudo-headers and regular header fields.
    pub fn into_parts(self) -> (PseudoHeaders, HeaderMap) {
        (self.header_block.pseudo, self.header_block.fields)
    }

    /// Returns the regular header fields.
    pub fn fields(&self) -> &HeaderMap {
        &self.header_block.fields
    }

    /// Returns the pseudo-header fields.
    pub fn pseudo(&self) -> &PseudoHeaders {
        &self.header_block.pseudo
    }

    /// Consumes the frame and returns its regular header fields.
    pub fn into_fields(self) -> HeaderMap {
        self.header_block.fields
    }

    /// Encodes the frame, with the header block split into `CONTINUATION` frames if it
    /// exceeds `max_size`, the peer's maximum frame size.
    ///
    /// The `END_HEADERS` flag must be set. The header map is released after encoding.
    pub fn encode(self, encoder: &mut hpack::Encoder, dst: &mut BytePages, max_size: usize) {
        // The encoder clears `END_HEADERS` itself on all frames but the last
        debug_assert!(self.flags.is_end_headers());

        let head = self.head();

        self.header_block.encode(encoder, head, dst, max_size);
    }

    fn head(&self) -> Head {
        Head::new(Kind::Headers, self.flags.into(), self.stream_id)
    }
}

impl From<Headers> for Frame {
    fn from(src: Headers) -> Self {
        Frame::Headers(src)
    }
}

impl fmt::Debug for Headers {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Headers")
            .field("stream_id", &self.stream_id)
            .field("flags", &self.flags)
            .field("pseudo", &self.header_block.pseudo)
            // header `fields` are purposefully not included
            .finish()
    }
}

// ===== impl Pseudo =====

impl PseudoHeaders {
    /// Returns the header list size of the pseudo-headers and `fields`
    /// (name + value + 32 per field, RFC 9113 §6.5.2).
    pub(crate) fn header_list_size(&self, fields: &HeaderMap) -> usize {
        let pseudo = self.method.as_ref().map_or(0, |v| 32 + 7 + v.as_str().len())
            + self.scheme.as_ref().map_or(0, |v| 32 + 7 + v.len())
            + self.authority.as_ref().map_or(0, |v| 32 + 10 + v.len())
            + self.path.as_ref().map_or(0, |v| 32 + 5 + v.len())
            + self.protocol.as_ref().map_or(0, |v| 32 + 9 + v.as_str().len())
            + self.status.map_or(0, |_| 32 + 7 + 3);
        fields.iter().fold(pseudo, |acc, (name, value)| {
            acc + 32 + name.as_str().len() + value.len()
        })
    }

    /// Creates response pseudo-headers with only `:status` set.
    pub fn response(status: StatusCode) -> Self {
        PseudoHeaders {
            method: None,
            scheme: None,
            authority: None,
            path: None,
            protocol: None,
            status: Some(status),
        }
    }
}

// ===== impl HeadersFlag =====

impl HeadersFlag {
    pub fn empty() -> HeadersFlag {
        HeadersFlag(0)
    }

    pub fn load(bits: u8) -> HeadersFlag {
        HeadersFlag(bits & ALL)
    }

    pub fn is_end_stream(self) -> bool {
        self.0 & END_STREAM == END_STREAM
    }

    pub fn set_end_stream(&mut self) {
        self.0 |= END_STREAM;
    }

    pub fn is_end_headers(self) -> bool {
        self.0 & END_HEADERS == END_HEADERS
    }

    pub fn set_end_headers(&mut self) {
        self.0 |= END_HEADERS;
    }

    pub fn is_padded(self) -> bool {
        self.0 & PADDED == PADDED
    }

    pub fn is_priority(self) -> bool {
        self.0 & PRIORITY == PRIORITY
    }
}

impl Default for HeadersFlag {
    /// Returns a `HeadersFlag` value with `END_HEADERS` set.
    fn default() -> Self {
        HeadersFlag(END_HEADERS)
    }
}

impl From<HeadersFlag> for u8 {
    fn from(src: HeadersFlag) -> u8 {
        src.0
    }
}

impl fmt::Debug for HeadersFlag {
    fn fmt(&self, fmt: &mut fmt::Formatter<'_>) -> fmt::Result {
        util::debug_flags(fmt, self.0)
            .flag_if(self.is_end_headers(), "END_HEADERS")
            .flag_if(self.is_end_stream(), "END_STREAM")
            .flag_if(self.is_padded(), "PADDED")
            .flag_if(self.is_priority(), "PRIORITY")
            .finish()
    }
}

// ===== HeaderBlock =====

/// Initial capacity of the header encoding buffer.
const HDRS_BUF_SIZE: usize = 1024;

/// A larger header encoding buffer is released after use.
const HDRS_BUF_MAX_RETAINED: usize = 64 * 1024;

thread_local! {
    static HDRS_BUF: RefCell<BytesMut> = RefCell::new(BytesMut::with_capacity(HDRS_BUF_SIZE));
}

/// Returns whether the field is connection-specific (RFC 9113 §8.2.2).
fn is_connection_header(name: &HeaderName) -> bool {
    name == header::CONNECTION
        || name == header::TRANSFER_ENCODING
        || name == header::UPGRADE
        // Decoded names are lower case; an exact match avoids a case-insensitive compare
        || matches!(name.as_str(), "keep-alive" | "proxy-connection")
}

impl HeaderBlock {
    fn load(
        &mut self,
        id: StreamId,
        src: &mut Bytes,
        decoder: &mut hpack::Decoder,
        max_headers: usize,
        max_list_size: usize,
    ) -> Result<(), FrameError> {
        let mut reg = !self.fields.is_empty();
        let mut malformed = false;
        let mut too_many_headers = false;
        let mut num_fields = 0;
        let mut list_size = 0usize;

        macro_rules! set_pseudo {
            ($field:ident, $val:expr) => {{
                if reg {
                    log::trace!("load_hpack; header malformed -- pseudo not at head of block");
                    malformed = true;
                } else if self.pseudo.$field.is_some() {
                    log::trace!("load_hpack; header malformed -- repeated pseudo");
                    malformed = true;
                } else {
                    self.pseudo.$field = Some($val.into());
                }
            }};
        }

        // A malformed header block is a stream error, but the HPACK state is
        // connection-level, so decoding must complete to keep it in sync.
        let res = decoder.decode_message(src, |header| {
            use crate::hpack::Header;

            // Once a limit is exceeded, the remaining fields are decoded only to keep the
            // HPACK state in sync; they are not stored
            list_size = list_size.saturating_add(header.len());
            if list_size > max_list_size {
                too_many_headers = true;
            }
            if too_many_headers {
                return;
            }

            match header {
                Header::Field { name, value } => {
                    // RFC 9113 §8.2.1 and §8.2.2
                    if is_connection_header(&name) {
                        log::trace!("load_hpack; connection level header");
                        malformed = true;
                    } else if name == header::TE && !value.as_bytes().eq_ignore_ascii_case(b"trailers") {
                        log::trace!("load_hpack; TE header not set to trailers; val={value:?}");
                        malformed = true;
                    } else if hpack::header::has_edge_whitespace(value.as_bytes()) {
                        log::trace!("load_hpack; header value with leading or trailing whitespace");
                        malformed = true;
                    } else {
                        reg = true;
                        num_fields += 1;
                        if num_fields > max_headers {
                            too_many_headers = true;
                        } else {
                            self.fields.append(name, value);
                        }
                    }
                }
                Header::Authority(v) => {
                    set_pseudo!(authority, v);
                }
                Header::Method(v) => {
                    set_pseudo!(method, v);
                }
                Header::Scheme(v) => {
                    set_pseudo!(scheme, v);
                }
                Header::Path(v) => {
                    set_pseudo!(path, v);
                }
                Header::Protocol(v) => {
                    set_pseudo!(protocol, v);
                }
                Header::Status(v) => {
                    set_pseudo!(status, v);
                }
            }
        });
        // A field has an invalid name or value, or is an unknown pseudo-header
        // (RFC 9113 §8.2.1 and §8.3)
        malformed |= decoder.take_malformed();

        if let Err(e) = res {
            log::trace!("hpack decoding error; err={e:?}");
            Err(e.into())
        } else if malformed {
            log::trace!("malformed message");
            Err(FrameError::MalformedMessage)
        } else if too_many_headers {
            log::trace!("too many headers");
            Err(FrameError::TooManyHeaders(id))
        } else {
            Ok(())
        }
    }

    fn encode(self, encoder: &mut hpack::Encoder, head: Head, dst: &mut BytePages, max_size: usize) {
        encode_block(
            &self.pseudo,
            Fields::Ref(&self.fields),
            encoder,
            head,
            dst,
            max_size,
        );
        release_header_map(self.fields);
    }
}

/// Borrowed header fields to encode.
#[derive(Copy, Clone, Debug)]
pub(crate) enum Fields<'a> {
    Ref(&'a HeaderMap),
    /// A shared map, its encoded block is cached by the encoder.
    Shared(&'a Rc<HeaderMap>),
}

impl<'a> Fields<'a> {
    pub(crate) fn map(self) -> &'a HeaderMap {
        match self {
            Fields::Ref(map) => map,
            Fields::Shared(map) => map,
        }
    }
}

/// Encodes a HEADERS frame with `END_HEADERS` set from borrowed header fields.
pub(crate) fn encode_headers_ref(
    stream_id: StreamId,
    pseudo: &PseudoHeaders,
    fields: Fields<'_>,
    eof: bool,
    encoder: &mut hpack::Encoder,
    dst: &mut BytePages,
    max_size: usize,
) {
    let mut flags = HeadersFlag::default();
    if eof {
        flags.set_end_stream();
    }
    let head = Head::new(Kind::Headers, flags.into(), stream_id);
    encode_block(pseudo, fields, encoder, head, dst, max_size);
}

/// Encodes the header block, split into `CONTINUATION` frames if it
/// exceeds `max_size`.
fn encode_block(
    pseudo: &PseudoHeaders,
    fields: Fields<'_>,
    encoder: &mut hpack::Encoder,
    head: Head,
    dst: &mut BytePages,
    max_size: usize,
) {
    if let Fields::Shared(map) = fields {
        // the cache key has only `:status`
        debug_assert!(
            pseudo.method.is_none()
                && pseudo.scheme.is_none()
                && pseudo.authority.is_none()
                && pseudo.path.is_none()
                && pseudo.protocol.is_none()
        );
        if let Some(block) = encoder.cached_shared(map, pseudo.status, max_size) {
            let frame_head = head.to_bytes(block.len());
            dst.put_slices(&[&frame_head, block]);
            return;
        }
    }

    HDRS_BUF.with(|buf| {
        let mut b = buf.borrow_mut();
        let hpack = &mut b;
        hpack.clear();

        // Reserve space for the frame header, so a block that fits one frame is copied to
        // `dst` at once
        match fields {
            Fields::Shared(map) => {
                {
                    let mut w = hpack.spare_writer(HEADER_LEN);
                    w.extend_from_slice(&[0; HEADER_LEN]);
                    encoder.encode_size_updates(&mut w);
                }
                encoder.encode_shared(map, pseudo.status, hpack, |encoder, dst| {
                    encode_fields(pseudo, map, encoder, dst);
                });
            }
            Fields::Ref(map) => {
                let mut w = hpack.spare_writer(HEADER_LEN);
                w.extend_from_slice(&[0; HEADER_LEN]);
                encoder.encode_size_updates(&mut w);
                encode_fields(pseudo, map, encoder, &mut w);
            }
        }

        let block_len = hpack.len() - HEADER_LEN;
        if block_len <= max_size {
            hpack[..HEADER_LEN].copy_from_slice(&head.to_bytes(block_len));
            dst.extend_from_slice(hpack);
        } else {
            let mut writer = dst.writer();
            let mut head = head;
            let mut start = HEADER_LEN;
            loop {
                let end = cmp::min(start + max_size, hpack.len());

                // more fragments follow: clear `END_HEADERS`
                if hpack.len() > end {
                    let frame_head = Head::new(head.kind(), head.flag() ^ END_HEADERS, head.stream_id())
                        .to_bytes(max_size);
                    writer.put_slices(&[&frame_head, &hpack[start..end]]);
                    head = Head::new(Kind::Continuation, END_HEADERS, head.stream_id());
                    start = end;
                } else {
                    let frame_head = head.to_bytes(end - start);
                    writer.put_slices(&[&frame_head, &hpack[start..end]]);
                    break;
                }
            }
        }

        // do not keep the buffer of a rare large header block
        if hpack.capacity() > HDRS_BUF_MAX_RETAINED {
            **hpack = BytesMut::with_capacity(HDRS_BUF_SIZE);
        }
    });
}

/// Encodes the pseudo-headers, then the regular fields, of a header block.
fn encode_fields(
    pseudo: &PseudoHeaders,
    fields: &HeaderMap,
    encoder: &mut hpack::Encoder,
    dst: &mut SpareWriter<'_>,
) {
    use crate::hpack::header::HeaderRef;

    if let Some(ref v) = pseudo.method {
        encoder.encode_ref(HeaderRef::Method(v), dst);
    }
    if let Some(ref v) = pseudo.scheme {
        encoder.encode_ref(HeaderRef::Scheme(v), dst);
    }
    if let Some(ref v) = pseudo.authority {
        encoder.encode_ref(HeaderRef::Authority(v), dst);
    }
    if let Some(ref v) = pseudo.path {
        encoder.encode_ref(HeaderRef::Path(v), dst);
    }
    if let Some(ref v) = pseudo.protocol {
        encoder.encode_ref(HeaderRef::Protocol(v.as_bytestring()), dst);
    }
    if let Some(ref v) = pseudo.status {
        encoder.encode_ref(HeaderRef::Status(v), dst);
    }
    for (name, value) in fields {
        encoder.encode_ref(HeaderRef::Field { name, value }, dst);
    }
}

#[cfg(test)]
mod test {
    use ntex_http::{HeaderName, HeaderValue};

    use super::*;
    use crate::hpack::{Encoder, huffman};

    /// STATEMENT: Repeated-name header encoding with a small frame limit emits a continuation
    /// frame.
    ///
    /// HOW:
    /// - Encode three values for `hello` using an eight-byte frame payload limit.
    /// - Check the total output length, initial frame header, literal name `hello`, and value-
    ///   length prefix.
    /// - Check the following frame header identifies an eight-byte `Kind::Continuation`
    ///   payload.
    #[test]
    fn test_nameless_header_at_resume() {
        let mut encoder = Encoder::default();
        let mut dst = BytePages::default();

        let mut hdrs = HeaderMap::default();
        hdrs.append(
            HeaderName::from_static("hello"),
            HeaderValue::from_static("world"),
        );
        hdrs.append(HeaderName::from_static("hello"), HeaderValue::from_static("zomg"));
        hdrs.append(HeaderName::from_static("hello"), HeaderValue::from_static("sup"));

        let mut headers = Headers::new(StreamId::CON, PseudoHeaders::default(), hdrs, false);
        headers.set_end_headers();
        headers.encode(&mut encoder, &mut dst, 8);

        let dst = dst.take().unwrap().freeze();
        assert_eq!(48, dst.len());
        assert_eq!([0, 0, 8, 1, 0, 0, 0, 0, 0], &dst[0..9]);
        assert_eq!(&[0x40, 0x80 | 4], &dst[9..11]);
        assert_eq!("hello", huff_decode(&dst[11..15]));
        assert_eq!(0x80 | 4, dst[15]);

        let mut world = BytesMut::from(&dst[16..17]);
        world.extend_from_slice(&dst[26..29]);
        // assert_eq!("world", huff_decode(&world));

        assert_eq!([0, 0, 8, 9, 0, 0, 0, 0, 0], &dst[17..26]);

        // // Next is not indexed
        //assert_eq!(&[15, 47, 0x80 | 3], &dst[12..15]);
        //assert_eq!("zomg", huff_decode(&dst[15..18]));
        //assert_eq!(&[15, 47, 0x80 | 3], &dst[18..21]);
        //assert_eq!("sup", huff_decode(&dst[21..]));
    }

    fn huff_decode(src: &[u8]) -> Bytes {
        let mut buf = BytesMut::new();
        huffman::decode(src, &mut buf).unwrap()
    }
}

#[cfg(test)]
mod tests {
    use ntex_http::{HeaderName, HeaderValue};

    use super::*;

    fn encode(value_len: usize) -> BytePages {
        let mut fields = HeaderMap::new();
        fields.insert(
            HeaderName::from_static("x-large"),
            HeaderValue::from_str(&"a".repeat(value_len)).unwrap(),
        );
        let hdrs = Headers::new(StreamId::from(1), PseudoHeaders::default(), fields, false);
        let mut dst = BytePages::default();
        hdrs.encode(&mut hpack::Encoder::default(), &mut dst, 16_384);
        dst
    }

    /// STATEMENT: Header encoding does not retain a thread-local scratch buffer above its
    /// capacity limit.
    ///
    /// HOW:
    /// - Encode a 100-byte value and check `HDRS_BUF` capacity stays within
    ///   `HDRS_BUF_MAX_RETAINED`.
    /// - Encode a 256 KiB value and verify the encoded output exceeds the retention limit.
    /// - Confirm the retained scratch-buffer capacity is still within the limit.
    #[test]
    fn large_header_buffer_is_released() {
        encode(100);
        let cap = HDRS_BUF.with(|b| b.borrow().capacity());
        assert!(cap <= HDRS_BUF_MAX_RETAINED);

        let dst = encode(256 * 1024);
        assert!(dst.len() > HDRS_BUF_MAX_RETAINED);
        let cap = HDRS_BUF.with(|b| b.borrow().capacity());
        assert!(cap <= HDRS_BUF_MAX_RETAINED, "retained {cap} bytes");
    }

    /// STATEMENT: Borrowed and owned header encoding produce identical frames without consuming
    /// the input map.
    ///
    /// HOW:
    /// - Encode short and large response headers, with both end-stream settings, through each
    ///   path twice.
    /// - Compare all output bytes, exercising repeated use of each stateful HPACK encoder.
    /// - Check large outputs include `Kind::Continuation`, `END_STREAM` matches, and two input
    ///   fields remain.
    #[test]
    fn encode_headers_ref_matches_owned() {
        for (value_len, eof) in [(5, false), (5, true), (40_000, false), (40_000, true)] {
            let mut fields = HeaderMap::new();
            fields.insert(
                HeaderName::from_static("x-large"),
                HeaderValue::from_str(&"a".repeat(value_len)).unwrap(),
            );
            fields.append(header::DATE, HeaderValue::from_static("now"));
            let pseudo = PseudoHeaders::response(StatusCode::OK);

            // hpack encoders keep state, encode twice to check dynamic table use
            let mut enc1 = hpack::Encoder::default();
            let mut owned = BytePages::default();
            for _ in 0..2 {
                Headers::new(StreamId::from(3), pseudo.clone(), fields.clone(), eof)
                    .encode(&mut enc1, &mut owned, 16_384);
            }

            let mut enc2 = hpack::Encoder::default();
            let mut borrowed = BytePages::default();
            for _ in 0..2 {
                encode_headers_ref(
                    StreamId::from(3),
                    &pseudo,
                    Fields::Ref(&fields),
                    eof,
                    &mut enc2,
                    &mut borrowed,
                    16_384,
                );
            }

            let collect = |mut pages: BytePages| {
                let mut v = Vec::new();
                while let Some(page) = pages.take() {
                    v.extend_from_slice(&page.freeze());
                }
                v
            };
            let owned = collect(owned);
            let borrowed = collect(borrowed);
            assert_eq!(owned, borrowed, "value_len={value_len} eof={eof}");
            assert!(
                value_len < 16_384
                    || borrowed[3] == Kind::Headers as u8
                        && borrowed[16_384 + 9 + 3] == Kind::Continuation as u8
            );
            // HEADERS frame flags
            assert_eq!(borrowed[4] & END_STREAM == END_STREAM, eof);
            assert_eq!(fields.len(), 2);
        }
    }

    /// STATEMENT: Shared header encoding produces the same frames as borrowed encoding, also
    /// when its block is copied from the cache or a table size update is pending.
    ///
    /// HOW:
    /// - Encode short and large response headers, with both end-stream settings, four times
    ///   through `Fields::Ref` and `Fields::Shared` with separate encoders.
    /// - Queue a table size update on both encoders before the third encoding.
    /// - Compare the bytes of every encoding, large outputs span `Kind::Continuation` frames.
    #[test]
    fn encode_headers_shared_matches_ref() {
        for (value_len, eof) in [(5, false), (5, true), (40_000, false), (40_000, true)] {
            let mut fields = HeaderMap::new();
            fields.insert(
                HeaderName::from_static("x-large"),
                HeaderValue::from_str(&"a".repeat(value_len)).unwrap(),
            );
            fields.append(header::DATE, HeaderValue::from_static("now"));
            let shared = Rc::new(fields.clone());
            let pseudo = PseudoHeaders::response(StatusCode::OK);

            let mut enc1 = hpack::Encoder::default();
            let mut enc2 = hpack::Encoder::default();
            for n in 0..4 {
                if n == 2 {
                    enc1.update_max_size(2048);
                    enc2.update_max_size(2048);
                }
                let mut by_ref = BytePages::default();
                let mut by_rc = BytePages::default();
                let id = StreamId::from(3);
                encode_headers_ref(
                    id,
                    &pseudo,
                    Fields::Ref(&fields),
                    eof,
                    &mut enc1,
                    &mut by_ref,
                    16_384,
                );
                encode_headers_ref(
                    id,
                    &pseudo,
                    Fields::Shared(&shared),
                    eof,
                    &mut enc2,
                    &mut by_rc,
                    16_384,
                );

                let (mut a, mut b) = (Vec::new(), Vec::new());
                while let Some(page) = by_ref.take() {
                    a.extend_from_slice(&page.freeze());
                }
                while let Some(page) = by_rc.take() {
                    b.extend_from_slice(&page.freeze());
                }
                assert_eq!(a, b, "value_len={value_len} eof={eof} n={n}");
                assert!(value_len < 16_384 || b[16_384 + 9 + 3] == Kind::Continuation as u8);
            }
        }
    }

    /// STATEMENT: A cached shared header block writes directly to `BytePages` without touching
    /// `HDRS_BUF` when it fits `max_size`, and falls back to `CONTINUATION` splitting when
    /// `max_size` is smaller than the cached block.
    ///
    /// HOW:
    /// - Warm the shared block cache for `:status 200` and `content-type: application/grpc` so
    ///   the cached block is two bytes long.
    /// - Clear `HDRS_BUF`, encode once with `max_size = 16_384`, and verify `HDRS_BUF` stays
    ///   empty while the emitted frame matches `Fields::Ref`.
    /// - Encode again with `max_size = 1` and verify the output matches `Fields::Ref` and emits
    ///   a `Kind::Headers` frame followed by `Kind::Continuation`.
    #[test]
    fn encode_headers_shared_cache_fast_path_and_split() {
        let mut fields = HeaderMap::new();
        fields.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/grpc"));
        let shared = Rc::new(fields.clone());
        let pseudo = PseudoHeaders::response(StatusCode::OK);
        let id = StreamId::from(5);

        let mut enc_ref = hpack::Encoder::default();
        let mut enc_shared = hpack::Encoder::default();

        // Warm dynamic table and block cache (1st inserts, 2nd caches)
        for _ in 0..2 {
            encode_headers_ref(
                id,
                &pseudo,
                Fields::Ref(&fields),
                false,
                &mut enc_ref,
                &mut BytePages::default(),
                16_384,
            );
            encode_headers_ref(
                id,
                &pseudo,
                Fields::Shared(&shared),
                false,
                &mut enc_shared,
                &mut BytePages::default(),
                16_384,
            );
        }

        // Fast path: cached block fits max_size, HDRS_BUF is not touched
        HDRS_BUF.with(|b| b.borrow_mut().clear());
        let mut by_shared = BytePages::default();
        encode_headers_ref(
            id,
            &pseudo,
            Fields::Shared(&shared),
            true,
            &mut enc_shared,
            &mut by_shared,
            16_384,
        );
        assert!(HDRS_BUF.with(|b| b.borrow().is_empty()));

        let mut by_ref = BytePages::default();
        encode_headers_ref(
            id,
            &pseudo,
            Fields::Ref(&fields),
            true,
            &mut enc_ref,
            &mut by_ref,
            16_384,
        );
        assert_eq!(by_shared.freeze(), by_ref.freeze());

        // Split path: max_size smaller than the 2-byte cached block
        let mut split_shared = BytePages::default();
        encode_headers_ref(
            id,
            &pseudo,
            Fields::Shared(&shared),
            false,
            &mut enc_shared,
            &mut split_shared,
            1,
        );
        let mut split_ref = BytePages::default();
        encode_headers_ref(
            id,
            &pseudo,
            Fields::Ref(&fields),
            false,
            &mut enc_ref,
            &mut split_ref,
            1,
        );
        let split_shared = split_shared.freeze();
        assert_eq!(split_shared, split_ref.freeze());
        assert_eq!(split_shared[3], Kind::Headers as u8);
        assert_eq!(split_shared[10 + 3], Kind::Continuation as u8);
    }

    fn pool_len() -> usize {
        HDRS_MAP_POOL.with(|pool| pool.borrow().len())
    }

    fn decode(fields: HeaderMap) -> Headers {
        let pseudo = PseudoHeaders {
            method: Some(Method::GET),
            scheme: Some("https".into()),
            path: Some("/".into()),
            ..Default::default()
        };
        let mut dst = BytePages::default();
        Headers::new(StreamId::from(1), pseudo, fields, true).encode(
            &mut hpack::Encoder::default(),
            &mut dst,
            16_384,
        );
        let mut buf = BytesMut::new();
        while let Some(page) = dst.take() {
            buf.extend_from_slice(&page.freeze());
        }
        let mut src = buf.freeze();
        let head = Head::parse(&src[..9]);
        src.advance_to(9);
        let mut hdrs = Headers::load(head, &mut src).unwrap();
        hdrs.load_hpack(&mut src, &mut hpack::Decoder::new(4096), 100, 16_384)
            .unwrap();
        hdrs
    }

    /// STATEMENT: Header decoding reuses a recycled map allocation after clearing stale fields.
    ///
    /// HOW:
    /// - Recycle a preallocated map containing `x-stale` and assert one pooled map.
    /// - Decode a header block containing `x-new` and assert the pool is emptied and capacity
    ///   is reused.
    /// - Check only `x-new: 2` remains and `x-stale` is absent.
    #[test]
    fn recycled_header_map_is_reused() {
        let mut stale = HeaderMap::with_capacity(32);
        stale.insert(HeaderName::from_static("x-stale"), HeaderValue::from_static("1"));
        let cap = stale.capacity();
        release_header_map(stale);
        assert_eq!(pool_len(), 1);

        let mut fields = HeaderMap::new();
        fields.insert(HeaderName::from_static("x-new"), HeaderValue::from_static("2"));
        let hdrs = decode(fields);
        assert_eq!(pool_len(), 0);
        let fields = hdrs.into_fields();
        assert_eq!(fields.capacity(), cap);
        // the recycled map is cleared
        assert_eq!(fields.len(), 1);
        assert!(fields.get("x-stale").is_none());
        assert_eq!(fields.get("x-new").unwrap(), "2");
    }

    /// STATEMENT: Header-map recycling rejects unsuitable allocations and bounds the pool size.
    ///
    /// HOW:
    /// - Recycle an unallocated map, an undersized map, and an oversized map and check the pool
    ///   remains empty.
    /// - Offer twice the pool limit in minimum-capacity maps and check only `HDRS_MAP_POOL_SIZE`
    ///   are retained.
    #[test]
    fn recycle_header_map_limits() {
        // maps without allocation or with a small or large capacity are dropped
        release_header_map(HeaderMap::new());
        release_header_map(HeaderMap::with_capacity(2));
        release_header_map(HeaderMap::with_capacity(HDRS_MAP_MAX_CAPACITY * 2));
        assert_eq!(pool_len(), 0);

        for _ in 0..HDRS_MAP_POOL_SIZE * 2 {
            release_header_map(HeaderMap::with_capacity(HDRS_MAP_CAPACITY));
        }
        assert_eq!(pool_len(), HDRS_MAP_POOL_SIZE);
    }

    /// STATEMENT: Encoding an owned header frame recycles its map, and decoding without a pooled
    /// map allocates room for typical request headers.
    ///
    /// HOW:
    /// - Decode a block with an empty pool and check the decoded map has at least
    ///   `HDRS_MAP_CAPACITY` capacity.
    /// - Encode an owned trailers frame built on that map and check the pool holds one map.
    /// - Decode another block and check it reuses the pooled allocation and empties the pool.
    #[test]
    fn encoded_header_map_is_recycled() {
        let hdrs = decode(HeaderMap::new());
        assert_eq!(pool_len(), 0);
        let mut fields = hdrs.into_fields();
        let cap = fields.capacity();
        assert!(cap >= HDRS_MAP_CAPACITY, "capacity {cap}");

        fields.insert(
            HeaderName::from_static("grpc-status"),
            HeaderValue::from_static("0"),
        );
        let mut trailers = Headers::trailers(StreamId::from(1), fields);
        trailers.set_end_headers();
        trailers.encode(&mut hpack::Encoder::default(), &mut BytePages::default(), 16_384);
        assert_eq!(pool_len(), 1);

        let fields = decode(HeaderMap::new()).into_fields();
        assert_eq!(pool_len(), 0);
        assert_eq!(fields.capacity(), cap);
    }

    /// STATEMENT: `HeadersFlag` debug output describes known flags and discards unknown bits.
    ///
    /// HOW:
    /// - Compare exact debug strings for empty, default, and all known flags.
    /// - Set `END_STREAM` on empty flags and verify its representation.
    /// - Confirm loading all bits formats identically to loading only known bits.
    #[test]
    fn headers_flag_debug() {
        assert_eq!(format!("{:?}", HeadersFlag::empty()), "(0x0)");
        assert_eq!(format!("{:?}", HeadersFlag::default()), "(0x4: END_HEADERS)");
        assert_eq!(
            format!("{:?}", HeadersFlag::load(ALL)),
            "(0x2d: END_HEADERS | END_STREAM | PADDED | PRIORITY)"
        );

        let mut flags = HeadersFlag::empty();
        flags.set_end_stream();
        assert_eq!(format!("{flags:?}"), "(0x1: END_STREAM)");
        assert_eq!(
            format!("{:?}", HeadersFlag::load(0xff)),
            format!("{:?}", HeadersFlag::load(ALL))
        );
    }

    /// STATEMENT: `Headers` debug output includes pseudo-headers and flags but omits regular
    /// header values.
    ///
    /// HOW:
    /// - Format an end-of-stream response containing `x-secret: value` and status 200.
    /// - Format a `CONNECT` request with the `websocket` protocol.
    /// - Compare exact stream IDs, flag names, and pseudo-header fields without regular header
    ///   contents.
    #[test]
    fn headers_debug() {
        let mut fields = HeaderMap::new();
        fields.insert(
            HeaderName::from_static("x-secret"),
            HeaderValue::from_static("value"),
        );
        let hdrs = Headers::new(
            StreamId::from(1),
            PseudoHeaders::response(StatusCode::OK),
            fields,
            true,
        );
        assert_eq!(
            format!("{hdrs:?}"),
            "Headers { stream_id: StreamId(1), flags: (0x5: END_HEADERS | END_STREAM), \
             pseudo: PseudoHeaders { method: None, scheme: None, authority: None, \
             path: None, protocol: None, status: Some(200) } }"
        );

        let pseudo = PseudoHeaders {
            method: Some(Method::CONNECT),
            protocol: Some(Protocol::from("websocket")),
            ..Default::default()
        };
        let hdrs = Headers::new(StreamId::from(3), pseudo, HeaderMap::new(), false);
        assert_eq!(
            format!("{hdrs:?}"),
            "Headers { stream_id: StreamId(3), flags: (0x4: END_HEADERS), \
             pseudo: PseudoHeaders { method: Some(CONNECT), scheme: None, authority: None, \
             path: None, protocol: Some(\"websocket\"), status: None } }"
        );
    }

    /// STATEMENT: `Headers::load` strips the pad length, priority fields and padding, leaving
    /// only the header block fragment, and rejects a stream that depends on itself.
    ///
    /// HOW:
    /// - Encode a `GET` request block, then build `PADDED` and `PRIORITY` payloads with pad
    ///   length 3, a 5-octet priority and three padding octets around it.
    /// - With a dependency on stream 3, load the payload on stream 1, assert the remaining
    ///   source equals the encoded block, and decode it back to `Method::GET`.
    /// - With a dependency on stream 1, assert `FrameError::InvalidDependencyId`.
    #[test]
    fn load_strips_padding_and_rejects_self_dependency() {
        let pseudo = PseudoHeaders {
            method: Some(Method::GET),
            scheme: Some("https".into()),
            path: Some("/".into()),
            ..Default::default()
        };
        let mut dst = BytePages::default();
        Headers::new(StreamId::from(1), pseudo, HeaderMap::new(), true).encode(
            &mut hpack::Encoder::default(),
            &mut dst,
            16_384,
        );
        let mut buf = BytesMut::new();
        while let Some(page) = dst.take() {
            buf.extend_from_slice(&page.freeze());
        }
        let block = buf.freeze().slice(HEADER_LEN..);

        let payload = |dependency: u8| {
            let mut buf = BytesMut::new();
            buf.extend_from_slice(&[3, 0, 0, 0, dependency, 15]);
            buf.extend_from_slice(&block);
            buf.extend_from_slice(&[0; 3]);
            buf.freeze()
        };
        let flags = END_STREAM | END_HEADERS | PADDED | PRIORITY;
        let head = Head::new(Kind::Headers, flags, StreamId::from(1));

        let mut src = payload(3);
        let mut hdrs = Headers::load(head, &mut src).unwrap();
        assert_eq!(src, block);
        hdrs.load_hpack(&mut src, &mut hpack::Decoder::new(4096), 100, 16_384)
            .unwrap();
        assert_eq!(hdrs.pseudo().method, Some(Method::GET));
        assert!(hdrs.is_end_stream());

        let mut src = payload(1);
        assert_eq!(
            Headers::load(head, &mut src).unwrap_err(),
            FrameError::InvalidDependencyId
        );
    }
}
