use std::{cmp, collections::VecDeque, ops::Range, str::Utf8Error};

use ntex_bytes::{ByteString, Bytes, BytesMut};
use ntex_http::{Method, StatusCode, compat, header};

use super::{Header, header::pseudo_value, huffman};

/// Number of recently decoded `:path` values kept per connection.
const PATH_CACHE_SLOTS: usize = 4;
/// Longest encoded `:path` string that is cached.
const PATH_CACHE_MAX_KEY: usize = 128;

/// Stateful HPACK header decoder.
#[derive(Debug)]
pub struct Decoder {
    // Limit queued by `queue_size_update`, applied at the next `decode`
    max_size_update: Option<usize>,
    // Largest size a dynamic table size update may set
    last_max_update: usize,
    table: Table,
    buffer: BytesMut,
    paths: PathCache,
    /// Whether a decoded field is malformed
    malformed: bool,
}

/// Error decoding an HPACK header block.
#[derive(thiserror::Error, Debug, Copy, Clone, PartialEq, Eq)]
pub enum DecoderError {
    /// The first byte of a representation is invalid.
    #[error("InvalidRepresentation")]
    InvalidRepresentation,
    /// An integer prefix size is not between 1 and 8 bits.
    #[error("InvalidIntegerPrefix")]
    InvalidIntegerPrefix,
    /// A table index is zero or past the last entry.
    #[error("InvalidTableIndex")]
    InvalidTableIndex,
    /// A Huffman-encoded string is invalid.
    #[error("InvalidHuffmanCode")]
    InvalidHuffmanCode,
    /// A header name or value is invalid.
    ///
    /// Returned for a pseudo-header value that is not valid UTF-8, and also for an
    /// invalid name, value, method or literal-name `:status` value.
    #[error("InvalidUtf8")]
    InvalidUtf8,
    /// A `:status` value with an indexed name is invalid.
    #[error("InvalidStatusCode")]
    InvalidStatusCode,
    /// A pseudo-header name is unknown.
    #[error("InvalidPseudoheader")]
    InvalidPseudoheader,
    /// A dynamic table size update exceeds the allowed maximum or follows a header
    /// field (RFC 7541 §4.2).
    #[error("InvalidMaxDynamicSize")]
    InvalidMaxDynamicSize,
    /// An encoded integer is longer than 5 bytes.
    #[error("IntegerOverflow")]
    IntegerOverflow,
    /// More bytes are required to finish decoding.
    #[error("{0}")]
    NeedMore(NeedMore),
}

/// Reason an HPACK representation needs more input.
#[derive(thiserror::Error, Debug, Copy, Clone, PartialEq, Eq)]
pub enum NeedMore {
    /// The input ended where a string literal should start, or a literal header name is
    /// empty.
    #[error("Unexpected end of stream")]
    UnexpectedEndOfStream,
    /// The input ended while decoding an integer.
    #[error("Integer underflow")]
    IntegerUnderflow,
    /// The input ended while decoding a string.
    #[error("String underflow")]
    StringUnderflow,
}

/// Kind of a header field representation, given by its first byte.
enum Representation {
    /// Indexed header field (RFC 7541 §6.1)
    ///
    /// Identifies an entry in either the static table or the dynamic table.
    ///
    /// # Header encoding
    ///
    /// ```text
    ///   0   1   2   3   4   5   6   7
    /// +---+---+---+---+---+---+---+---+
    /// | 1 |        Index (7+)         |
    /// +---+---------------------------+
    /// ```
    Indexed,

    /// Literal header field with incremental indexing (RFC 7541 §6.2.1)
    ///
    /// Appends a header field to the decoded header list and inserts it into the
    /// dynamic table.
    ///
    /// # Header encoding
    ///
    /// The diagram shows an indexed name. An index of zero is followed by a literal
    /// name string.
    ///
    /// ```text
    ///   0   1   2   3   4   5   6   7
    /// +---+---+---+---+---+---+---+---+
    /// | 0 | 1 |      Index (6+)       |
    /// +---+---+-----------------------+
    /// | H |     Value Length (7+)     |
    /// +---+---------------------------+
    /// | Value String (Length octets)  |
    /// +-------------------------------+
    /// ```
    LiteralWithIndexing,

    /// Literal header field without indexing (RFC 7541 §6.2.2)
    ///
    /// Appends a header field to the decoded header list without altering the dynamic
    /// table.
    ///
    /// # Header encoding
    ///
    /// The diagram shows an indexed name. An index of zero is followed by a literal
    /// name string.
    ///
    /// ```text
    ///   0   1   2   3   4   5   6   7
    /// +---+---+---+---+---+---+---+---+
    /// | 0 | 0 | 0 | 0 |  Index (4+)   |
    /// +---+---+-----------------------+
    /// | H |     Value Length (7+)     |
    /// +---+---------------------------+
    /// | Value String (Length octets)  |
    /// +-------------------------------+
    /// ```
    LiteralWithoutIndexing,

    /// Literal header field never indexed (RFC 7541 §6.2.3)
    ///
    /// Appends a header field to the decoded header list without altering the dynamic
    /// table. Intermediaries must use the same representation when encoding the field.
    ///
    /// # Header encoding
    ///
    /// The diagram shows an indexed name. An index of zero is followed by a literal
    /// name string.
    ///
    /// ```text
    ///   0   1   2   3   4   5   6   7
    /// +---+---+---+---+---+---+---+---+
    /// | 0 | 0 | 0 | 1 |  Index (4+)   |
    /// +---+---+-----------------------+
    /// | H |     Value Length (7+)     |
    /// +---+---------------------------+
    /// | Value String (Length octets)  |
    /// +-------------------------------+
    /// ```
    LiteralNeverIndexed,

    /// Dynamic table size update (RFC 7541 §6.3)
    ///
    /// Changes the maximum size of the dynamic table.
    ///
    /// # Header encoding
    ///
    /// ```text
    ///   0   1   2   3   4   5   6   7
    /// +---+---+---+---+---+---+---+---+
    /// | 0 | 0 | 1 |   Max size (5+)   |
    /// +---+---------------------------+
    /// ```
    SizeUpdate,
}

/// Decoder dynamic table.
#[derive(Debug)]
struct Table {
    // Newest entry first
    entries: VecDeque<Entry>,
    size: usize,
    max_size: usize,
    /// Number of entries with an invalid pseudo-header value. Entries are checked on
    /// use only while it is not zero.
    invalid: usize,
}

/// Dynamic table entry.
#[derive(Debug, PartialEq)]
enum Entry {
    Valid(Header),
    /// A field with an invalid name or value that `Header` cannot hold.
    ///
    /// The peer's table has it, so it takes up an index and its size, and later fields may
    /// use its name.
    Malformed {
        name: Bytes,
        value_len: usize,
    },
}

/// Recently decoded `:path` literals, keyed on their encoded octets.
///
/// Encoders such as nghttp2 never index `:path`, so a repeated path is sent as the same
/// literal. A hit skips the Huffman decode, the UTF-8 check and the allocation. A value
/// is stored once its key repeats, so unique paths only cost a key copy. Slots are
/// replaced in CLOCK order.
#[derive(Debug, Default)]
struct PathCache {
    slots: [PathSlot; PATH_CACHE_SLOTS],
    hand: usize,
}

#[derive(Debug, Default)]
struct PathSlot {
    /// `key_tag` of the key; rejects most mismatches without comparing keys
    tag: u64,
    /// Encoded string, including the Huffman flag and the length prefix
    key: Vec<u8>,
    /// Decoded value, set once the key repeats
    value: Option<ByteString>,
    /// CLOCK reference bit
    referenced: bool,
}

enum PathLookup {
    Hit(ByteString),
    /// The key is in this slot, but its value is not stored yet
    Seen(usize),
    Miss,
}

/// Read position within the header block being decoded.
struct Input<'a> {
    src: &'a Bytes,
    /// `src` as a slice
    data: &'a [u8],
    pos: usize,
    /// End of the last fully decoded representation
    committed: usize,
}

// ===== impl Decoder =====

impl Decoder {
    /// Creates a decoder with the specified maximum dynamic table size.
    ///
    /// Size updates from the peer may not exceed it.
    pub fn new(size: usize) -> Decoder {
        Decoder {
            max_size_update: None,
            last_max_update: size,
            table: Table::new(size),
            buffer: BytesMut::with_capacity(4096),
            paths: PathCache::default(),
            malformed: false,
        }
    }

    /// Releases the dynamic table, the decoding buffer and the `:path` cache.
    ///
    /// The table no longer matches the peer's, so the decoder must not be used for the
    /// same connection afterwards.
    pub(crate) fn release(&mut self) {
        self.max_size_update = None;
        self.table = Table::new(self.table.max_size);
        self.buffer = BytesMut::new();
        self.paths = PathCache::default();
        self.malformed = false;
    }

    /// Returns whether a field decoded since the last call is malformed.
    ///
    /// Such a field was skipped by `decode_message`, or is a `:authority`, `:scheme`,
    /// `:path` or `:protocol` value with a control character, space or DEL.
    ///
    /// A value is checked once, when it is read from a literal. Only valid
    /// values are kept in the `:path` cache, and dynamic table entries are
    /// checked on use only while the table holds an invalid one.
    pub(crate) fn take_malformed(&mut self) -> bool {
        std::mem::take(&mut self.malformed)
    }

    #[cfg(test)]
    /// Returns the dynamic table size and the decoding buffer capacity.
    pub(crate) fn retained(&self) -> (usize, usize) {
        (self.table.size(), self.buffer.capacity())
    }

    /// Sets the largest size that dynamic table size updates may set.
    ///
    /// The limit applies from the next `decode` call. Repeated calls before it keep the
    /// largest size.
    #[allow(dead_code)]
    pub fn queue_size_update(&mut self, size: usize) {
        let size = match self.max_size_update {
            Some(v) => cmp::max(v, size),
            None => size,
        };

        self.max_size_update = Some(size);
    }

    /// Decodes one HPACK header block and invokes `f` for each header.
    ///
    /// Decoded representations are removed from `src`, and their headers are passed to
    /// `f` even if a later one fails. On error `src` starts with the representation that
    /// failed, so decoding can be resumed once more data is available.
    pub fn decode<F>(&mut self, src: &mut Bytes, f: F) -> Result<(), DecoderError>
    where
        F: FnMut(Header),
    {
        self.decode_with(src, false, f)
    }

    /// Decodes the HPACK header block of a request, response or trailers.
    ///
    /// Works like [`decode`](Self::decode), but skips a field with an invalid name or value
    /// instead of failing. Such a field makes only its message malformed (RFC 9113 §8.1.1),
    /// so the rest of the block is decoded to keep the dynamic table in sync. The caller
    /// must check `take_malformed`.
    pub(crate) fn decode_message<F>(&mut self, src: &mut Bytes, f: F) -> Result<(), DecoderError>
    where
        F: FnMut(Header),
    {
        self.decode_with(src, true, f)
    }

    fn decode_with<F>(&mut self, src: &mut Bytes, skip: bool, f: F) -> Result<(), DecoderError>
    where
        F: FnMut(Header),
    {
        if let Some(size) = self.max_size_update.take() {
            self.last_max_update = size;
        }

        let mut input = Input::new(src);
        let res = self.decode_block(&mut input, skip, f);
        let (committed, len) = (input.committed, input.data.len());

        if committed == len {
            // Advancing alone would keep the allocation alive.
            src.clear();
        } else if committed != 0 {
            src.advance_to(committed);
        }
        res
    }

    fn decode_block<F>(&mut self, src: &mut Input<'_>, skip: bool, mut f: F) -> Result<(), DecoderError>
    where
        F: FnMut(Header),
    {
        let mut can_resize = true;

        while let Some(ty) = src.peek() {
            // Each representation starts here, and its first byte gives its type
            match Representation::load(ty)? {
                Representation::Indexed => {
                    // tracing::trace!(rem = src.remaining(), kind = %"Indexed");
                    can_resize = false;
                    let index = decode_int(src, 7)?;
                    self.table.visit(index, &mut self.malformed, &mut f)?;
                    src.commit();
                }
                Representation::LiteralWithIndexing => {
                    // tracing::trace!(rem = src.remaining(), kind = %"LiteralWithIndexing");
                    can_resize = false;
                    let Some(entry) = self.decode_field(src, true, true, skip)? else {
                        continue;
                    };

                    // The value can be invalid only if `malformed` is set
                    self.table.insert(entry.clone(), self.malformed);
                    src.commit();

                    f(entry);
                }
                Representation::LiteralWithoutIndexing => {
                    // tracing::trace!(rem = src.remaining(), kind = %"LiteralWithoutIndexing");
                    can_resize = false;
                    let Some(entry) = self.decode_field(src, false, true, skip)? else {
                        continue;
                    };
                    src.commit();
                    f(entry);
                }
                Representation::LiteralNeverIndexed => {
                    // tracing::trace!(rem = src.remaining(), kind = %"LiteralNeverIndexed");
                    can_resize = false;
                    // Sensitive values are not kept in the `:path` cache
                    let Some(entry) = self.decode_field(src, false, false, skip)? else {
                        continue;
                    };
                    src.commit();

                    // TODO: Track that this should never be indexed

                    f(entry);
                }
                Representation::SizeUpdate => {
                    // tracing::trace!(rem = src.remaining(), kind = %"SizeUpdate");
                    if !can_resize {
                        return Err(DecoderError::InvalidMaxDynamicSize);
                    }

                    self.process_size_update(src)?;
                    src.commit();
                }
            }
        }

        Ok(())
    }

    fn process_size_update(&mut self, buf: &mut Input<'_>) -> Result<(), DecoderError> {
        let new_size = decode_int(buf, 5)?;

        if new_size > self.last_max_update {
            return Err(DecoderError::InvalidMaxDynamicSize);
        }

        log::debug!(
            "Decoder changed max table size, from {} to {}",
            self.table.size(),
            new_size,
        );

        self.table.set_max_size(new_size);

        Ok(())
    }

    /// Decodes a literal field, or returns `None` if it is malformed and was skipped.
    #[inline]
    fn decode_field(
        &mut self,
        buf: &mut Input<'_>,
        index: bool,
        cache: bool,
        skip: bool,
    ) -> Result<Option<Header>, DecoderError> {
        match self.decode_literal(buf, index, cache) {
            Ok(entry) => Ok(Some(entry)),
            Err(err) if skip && self.skip_malformed(buf, index, err) => Ok(None),
            Err(err) => Err(err),
        }
    }

    fn decode_literal(
        &mut self,
        buf: &mut Input<'_>,
        index: bool,
        cache: bool,
    ) -> Result<Header, DecoderError> {
        let prefix = if index { 6 } else { 4 };

        // Extract the table index for the name, or 0 if not indexed
        let table_idx = decode_int(buf, prefix)?;

        if table_idx == 0 {
            // Literal name
            let name = self.decode_string(buf)?;
            let value = self.decode_string(buf)?;
            Header::decode(&name, value, &mut self.malformed)
        } else if cache && (table_idx == 4 || table_idx == 5) {
            // static `:path` name
            self.decode_path(buf)
        } else {
            // Validate the index before reading the value
            self.table.check_index(table_idx)?;
            let value = self.decode_string(buf)?;

            self.table.get_with_value(table_idx, value, &mut self.malformed)
        }
    }

    /// Skips the literal that failed with `err` if only its name or value is invalid.
    ///
    /// Returns `false` if the literal itself cannot be decoded, which is a connection error
    /// (RFC 9113 §4.3).
    #[cold]
    #[inline(never)]
    fn skip_malformed(&mut self, buf: &mut Input<'_>, index: bool, err: DecoderError) -> bool {
        // Read the literal again, without checking its name and value
        buf.pos = buf.committed;
        let Ok((name, value)) = self.decode_raw_literal(buf, index) else {
            return false;
        };
        log::trace!("skip malformed header field {name:?}; err={err:?}");

        if index {
            self.table.insert_malformed(name, value.len());
        }
        self.malformed = true;
        buf.commit();
        true
    }

    fn decode_raw_literal(
        &mut self,
        buf: &mut Input<'_>,
        index: bool,
    ) -> Result<(Bytes, Bytes), DecoderError> {
        let name = match decode_int(buf, if index { 6 } else { 4 })? {
            0 => self.decode_string(buf)?,
            idx => self.table.name(idx)?,
        };
        Ok((name, self.decode_string(buf)?))
    }

    /// Decodes a `:path` value, reusing a recently decoded one.
    fn decode_path(&mut self, buf: &mut Input<'_>) -> Result<Header, DecoderError> {
        let data = buf.data;
        let start = buf.pos;
        let (huff, range) = read_string(buf)?;
        let key = &data[start..buf.pos];

        let cacheable = key.len() <= PATH_CACHE_MAX_KEY;
        let tag = key_tag(key);
        let lookup = if cacheable {
            self.paths.lookup(key, tag)
        } else {
            PathLookup::Miss
        };
        if let PathLookup::Hit(value) = lookup {
            return Ok(Header::Path(value));
        }

        // Only valid values are cached, so a hit needs no check
        let mut invalid = false;
        let value = pseudo_value(self.string_value(buf, huff, range)?, &mut invalid)?;
        if invalid {
            self.malformed = true;
            return Ok(Header::Path(value));
        }
        match lookup {
            PathLookup::Seen(idx) => self.paths.fill(idx, &value),
            PathLookup::Miss if cacheable => self.paths.admit(key, tag),
            _ => (),
        }
        Ok(Header::Path(value))
    }

    fn decode_string(&mut self, buf: &mut Input<'_>) -> Result<Bytes, DecoderError> {
        let (huff, range) = read_string(buf)?;
        self.string_value(buf, huff, range)
    }

    #[inline]
    fn string_value(
        &mut self,
        buf: &Input<'_>,
        huff: bool,
        range: Range<usize>,
    ) -> Result<Bytes, DecoderError> {
        if huff {
            huffman::decode(&buf.data[range], &mut self.buffer)
        } else {
            // Short values are copied inline and do not retain the source
            Ok(buf.src.slice(range))
        }
    }
}

impl Default for Decoder {
    fn default() -> Decoder {
        Decoder::new(4096)
    }
}

// ===== impl Representation =====

impl Representation {
    pub(super) fn load(byte: u8) -> Result<Representation, DecoderError> {
        const INDEXED: u8 = 0b1000_0000;
        const LITERAL_WITH_INDEXING: u8 = 0b0100_0000;
        const LITERAL_WITHOUT_INDEXING: u8 = 0b1111_0000;
        const LITERAL_NEVER_INDEXED: u8 = 0b0001_0000;
        const SIZE_UPDATE_MASK: u8 = 0b1110_0000;
        const SIZE_UPDATE: u8 = 0b0010_0000;

        // `LITERAL_WITHOUT_INDEXING` is the mask of the 4-bit patterns. Every byte
        // matches one representation.
        if byte & INDEXED == INDEXED {
            Ok(Representation::Indexed)
        } else if byte & LITERAL_WITH_INDEXING == LITERAL_WITH_INDEXING {
            Ok(Representation::LiteralWithIndexing)
        } else if byte & LITERAL_WITHOUT_INDEXING == 0 {
            Ok(Representation::LiteralWithoutIndexing)
        } else if byte & LITERAL_WITHOUT_INDEXING == LITERAL_NEVER_INDEXED {
            Ok(Representation::LiteralNeverIndexed)
        } else if byte & SIZE_UPDATE_MASK == SIZE_UPDATE {
            Ok(Representation::SizeUpdate)
        } else {
            Err(DecoderError::InvalidRepresentation)
        }
    }
}

#[inline]
fn decode_int(buf: &mut Input<'_>, prefix_size: u8) -> Result<usize, DecoderError> {
    if !(1..=8).contains(&prefix_size) {
        return Err(DecoderError::InvalidIntegerPrefix);
    }

    let Some(b) = buf.read_u8() else {
        return Err(DecoderError::NeedMore(NeedMore::IntegerUnderflow));
    };

    let mask = if prefix_size == 8 {
        0xFF
    } else {
        (1u8 << prefix_size).wrapping_sub(1)
    };

    let ret = (b & mask) as usize;

    if ret < mask as usize {
        // Value fits in the prefix bits
        Ok(ret)
    } else {
        decode_int_multi(buf, ret)
    }
}

/// Decodes the varint continuation of an integer that did not fit in the
/// prefix bits.
#[cold]
#[inline(never)]
fn decode_int_multi(buf: &mut Input<'_>, mut ret: usize) -> Result<usize, DecoderError> {
    // The limit keeps any value below 2^32: 5 octets, including the prefix octet,
    // encode values up to about 2^28
    const MAX_BYTES: usize = 5;
    const VARINT_MASK: u8 = 0b0111_1111;
    const VARINT_FLAG: u8 = 0b1000_0000;

    // Octets read so far, including the prefix octet
    let mut bytes = 1;

    // Each continuation octet holds 7 value bits, least significant first, and a
    // flag that is set on all octets but the last
    let mut shift = 0;

    while let Some(b) = buf.read_u8() {
        bytes += 1;
        ret += ((b & VARINT_MASK) as usize) << shift;
        shift += 7;

        if b & VARINT_FLAG == 0 {
            return Ok(ret);
        }

        if bytes == MAX_BYTES {
            // RFC 7541 §5.1 requires integers beyond implementation limits to fail
            return Err(DecoderError::IntegerOverflow);
        }
    }

    Err(DecoderError::NeedMore(NeedMore::IntegerUnderflow))
}

// ===== impl Input =====

impl<'a> Input<'a> {
    fn new(src: &'a Bytes) -> Self {
        Input {
            src,
            data: src.as_ref(),
            pos: 0,
            committed: 0,
        }
    }

    #[inline]
    fn peek(&self) -> Option<u8> {
        self.data.get(self.pos).copied()
    }

    #[inline]
    fn read_u8(&mut self) -> Option<u8> {
        let b = self.peek()?;
        self.pos += 1;
        Some(b)
    }

    #[inline]
    fn remaining(&self) -> usize {
        self.data.len() - self.pos
    }

    /// Marks the input read so far as decoded.
    #[inline]
    fn commit(&mut self) {
        self.committed = self.pos;
    }
}

/// Reads a string literal and returns whether it is Huffman encoded and
/// the range of its octets.
#[inline]
fn read_string(buf: &mut Input<'_>) -> Result<(bool, Range<usize>), DecoderError> {
    const HUFF_FLAG: u8 = 0b1000_0000;

    // The first bit of the first byte is the Huffman flag
    let huff = match buf.peek() {
        Some(hdr) => (hdr & HUFF_FLAG) == HUFF_FLAG,
        None => return Err(DecoderError::NeedMore(NeedMore::UnexpectedEndOfStream)),
    };

    let len = decode_int(buf, 7)?;

    if len > buf.remaining() {
        log::trace!("decode_string underflow {:?} {:?}", len, buf.remaining());
        return Err(DecoderError::NeedMore(NeedMore::StringUnderflow));
    }

    let start = buf.pos;
    buf.pos += len;
    Ok((huff, start..buf.pos))
}

/// Combines the length and the last 8 octets of a `:path` key.
///
/// Paths that share a prefix usually differ at the end.
#[inline]
fn key_tag(key: &[u8]) -> u64 {
    let mut tail = [0; 8];
    let n = cmp::min(key.len(), 8);
    tail[..n].copy_from_slice(&key[key.len() - n..]);
    u64::from_ne_bytes(tail) ^ (key.len() as u64).rotate_left(56)
}

// ===== impl PathCache =====

impl PathCache {
    fn lookup(&mut self, key: &[u8], tag: u64) -> PathLookup {
        for (idx, slot) in self.slots.iter_mut().enumerate() {
            if slot.tag == tag && slot.key == key {
                return match slot.value {
                    Some(ref value) => {
                        slot.referenced = true;
                        PathLookup::Hit(value.clone())
                    }
                    None => PathLookup::Seen(idx),
                };
            }
        }
        PathLookup::Miss
    }

    /// Stores the decoded value of a repeated key.
    fn fill(&mut self, idx: usize, value: &ByteString) {
        let mut value = value.clone();
        // The cached value must not retain the frame or the decoding buffer
        value.trimdown();

        let slot = &mut self.slots[idx];
        slot.value = Some(value);
        slot.referenced = true;
    }

    /// Records the first sighting of a key.
    fn admit(&mut self, key: &[u8], tag: u64) {
        // Skip referenced slots once, clearing their reference
        let idx = loop {
            let idx = self.hand;
            self.hand = (idx + 1) % PATH_CACHE_SLOTS;
            if !std::mem::take(&mut self.slots[idx].referenced) {
                break idx;
            }
        };

        let slot = &mut self.slots[idx];
        slot.tag = tag;
        slot.key.clear();
        slot.key.extend_from_slice(key);
        slot.value = None;
    }
}

// ===== impl Table =====

impl Table {
    fn new(max_size: usize) -> Table {
        Table {
            entries: VecDeque::new(),
            size: 0,
            max_size,
            invalid: 0,
        }
    }

    fn size(&self) -> usize {
        self.size
    }

    /// Passes the entry at `index` to `f`, except for a malformed one.
    ///
    /// Sets `invalid` if the entry is malformed or has an invalid pseudo-header value.
    /// Indices 1 to 61 address the static table and higher ones the dynamic table, newest
    /// first ([HPACK section 2.3.3]).
    ///
    /// [HPACK section 2.3.3]: https://www.rfc-editor.org/rfc/rfc7541#section-2.3.3
    #[inline]
    fn visit(
        &self,
        index: usize,
        invalid: &mut bool,
        f: &mut impl FnMut(Header),
    ) -> Result<(), DecoderError> {
        match index {
            0 => return Err(DecoderError::InvalidTableIndex),
            1..=61 => f(get_static(index)),
            _ => {
                let entry = self
                    .entries
                    .get(index - 62)
                    .ok_or(DecoderError::InvalidTableIndex)?;
                match entry {
                    Entry::Valid(entry) => {
                        if self.invalid != 0 && entry.has_invalid_value() {
                            *invalid = true;
                        }
                        f(entry.clone());
                    }
                    Entry::Malformed { .. } => *invalid = true,
                }
            }
        }
        Ok(())
    }

    /// Checks that the index refers to an existing entry.
    fn check_index(&self, index: usize) -> Result<(), DecoderError> {
        if index == 0 || index > 61 + self.entries.len() {
            Err(DecoderError::InvalidTableIndex)
        } else {
            Ok(())
        }
    }

    /// Combines the name of the entry at `index` with `value`.
    ///
    /// The stored value is not cloned. Sets `invalid` for an invalid pseudo-header value.
    fn get_with_value(
        &self,
        index: usize,
        value: Bytes,
        invalid: &mut bool,
    ) -> Result<Header, DecoderError> {
        if index == 0 {
            return Err(DecoderError::InvalidTableIndex);
        }

        if index <= 61 {
            return get_static(index).name().decode_entry(value, invalid);
        }

        match self.entries.get(index - 62) {
            Some(Entry::Valid(e)) => e.name().decode_entry(value, invalid),
            Some(Entry::Malformed { name, .. }) => Header::decode(name, value, invalid),
            None => Err(DecoderError::InvalidTableIndex),
        }
    }

    /// Returns the name of the entry at `index`.
    fn name(&self, index: usize) -> Result<Bytes, DecoderError> {
        self.check_index(index)?;
        if index <= 61 {
            return Ok(Bytes::copy_from_slice(get_static(index).name().as_slice()));
        }

        Ok(match &self.entries[index - 62] {
            Entry::Valid(e) => Bytes::copy_from_slice(e.name().as_slice()),
            Entry::Malformed { name, .. } => name.clone(),
        })
    }

    /// Inserts an entry, evicting the oldest entries to make room.
    ///
    /// An entry larger than the maximum table size empties the table and is not inserted
    /// (RFC 7541 §4.4). The value is checked only if `may_be_invalid` is set.
    fn insert(&mut self, entry: Header, may_be_invalid: bool) {
        let len = entry.len();

        self.reserve(len);

        if self.size + len <= self.max_size {
            self.size += len;
            if may_be_invalid && entry.has_invalid_value() {
                self.invalid += 1;
            }

            // Detach the entry so it does not retain the frame or the decoding buffer
            self.entries.push_front(Entry::Valid(entry.detach()));
        }
    }

    /// Inserts a malformed field like `insert`.
    fn insert_malformed(&mut self, mut name: Bytes, value_len: usize) {
        // The name must not retain the frame or the decoding buffer
        name.trimdown();
        let entry = Entry::Malformed { name, value_len };
        let len = entry.len();

        self.reserve(len);

        if self.size + len <= self.max_size {
            self.size += len;
            self.entries.push_front(entry);
        }
    }

    /// Sets the maximum table size and evicts the entries that no longer fit.
    fn set_max_size(&mut self, size: usize) {
        self.max_size = size;
        self.consolidate();
    }

    /// Evicts the oldest entries until `size` more bytes fit or the table is empty.
    fn reserve(&mut self, size: usize) {
        while self.size + size > self.max_size {
            match self.entries.pop_back() {
                Some(last) => {
                    self.size -= last.len();
                    self.forget_invalid(&last);
                }
                None => return,
            }
        }
    }

    /// Evicts the oldest entries until the table fits its maximum size.
    fn consolidate(&mut self) {
        while self.size > self.max_size {
            let Some(last) = self.entries.pop_back() else {
                // Unreachable: the size reaches 0 once all entries are evicted
                panic!("Size of table != 0, but no headers left!");
            };

            self.size -= last.len();
            self.forget_invalid(&last);
        }
    }

    /// Updates the invalid entry count for an evicted entry.
    fn forget_invalid(&mut self, entry: &Entry) {
        if self.invalid != 0 && matches!(entry, Entry::Valid(e) if e.has_invalid_value()) {
            self.invalid -= 1;
        }
    }
}

// ===== impl Entry =====

impl Entry {
    /// Returns the size of the entry, see `Header::len`.
    #[inline]
    fn len(&self) -> usize {
        match self {
            Entry::Valid(e) => e.len(),
            Entry::Malformed { name, value_len } => name.len() + value_len + 32,
        }
    }
}

// ===== impl DecoderError =====

impl From<Utf8Error> for DecoderError {
    fn from(_: Utf8Error) -> DecoderError {
        DecoderError::InvalidUtf8
    }
}

impl From<()> for DecoderError {
    fn from(_e: ()) -> DecoderError {
        DecoderError::InvalidUtf8
    }
}

impl From<header::InvalidHeaderValue> for DecoderError {
    fn from(_: header::InvalidHeaderValue) -> DecoderError {
        DecoderError::InvalidUtf8
    }
}

impl From<header::InvalidHeaderName> for DecoderError {
    fn from(_: header::InvalidHeaderName) -> DecoderError {
        DecoderError::InvalidUtf8
    }
}

impl From<compat::InvalidMethod> for DecoderError {
    fn from(_: compat::InvalidMethod) -> DecoderError {
        DecoderError::InvalidUtf8
    }
}

impl From<compat::InvalidStatusCode> for DecoderError {
    fn from(_: compat::InvalidStatusCode) -> DecoderError {
        // TODO: Better error
        DecoderError::InvalidUtf8
    }
}

/// Returns the static table entry at `idx` (RFC 7541 Appendix A).
///
/// Panics if `idx` is not in `1..=61`.
pub(super) fn get_static(idx: usize) -> Header {
    use ntex_http::header::HeaderValue;

    match idx {
        1 => Header::Authority(ByteString::from_static("")),
        2 => Header::Method(Method::GET),
        3 => Header::Method(Method::POST),
        4 => Header::Path(ByteString::from_static("/")),
        5 => Header::Path(ByteString::from_static("/index.html")),
        6 => Header::Scheme(ByteString::from_static("http")),
        7 => Header::Scheme(ByteString::from_static("https")),
        8 => Header::Status(StatusCode::OK),
        9 => Header::Status(StatusCode::NO_CONTENT),
        10 => Header::Status(StatusCode::PARTIAL_CONTENT),
        11 => Header::Status(StatusCode::NOT_MODIFIED),
        12 => Header::Status(StatusCode::BAD_REQUEST),
        13 => Header::Status(StatusCode::NOT_FOUND),
        14 => Header::Status(StatusCode::INTERNAL_SERVER_ERROR),
        15 => Header::Field {
            name: header::ACCEPT_CHARSET,
            value: HeaderValue::from_static(""),
        },
        16 => Header::Field {
            name: header::ACCEPT_ENCODING,
            value: HeaderValue::from_static("gzip, deflate"),
        },
        17 => Header::Field {
            name: header::ACCEPT_LANGUAGE,
            value: HeaderValue::from_static(""),
        },
        18 => Header::Field {
            name: header::ACCEPT_RANGES,
            value: HeaderValue::from_static(""),
        },
        19 => Header::Field {
            name: header::ACCEPT,
            value: HeaderValue::from_static(""),
        },
        20 => Header::Field {
            name: header::ACCESS_CONTROL_ALLOW_ORIGIN,
            value: HeaderValue::from_static(""),
        },
        21 => Header::Field {
            name: header::AGE,
            value: HeaderValue::from_static(""),
        },
        22 => Header::Field {
            name: header::ALLOW,
            value: HeaderValue::from_static(""),
        },
        23 => Header::Field {
            name: header::AUTHORIZATION,
            value: HeaderValue::from_static(""),
        },
        24 => Header::Field {
            name: header::CACHE_CONTROL,
            value: HeaderValue::from_static(""),
        },
        25 => Header::Field {
            name: header::CONTENT_DISPOSITION,
            value: HeaderValue::from_static(""),
        },
        26 => Header::Field {
            name: header::CONTENT_ENCODING,
            value: HeaderValue::from_static(""),
        },
        27 => Header::Field {
            name: header::CONTENT_LANGUAGE,
            value: HeaderValue::from_static(""),
        },
        28 => Header::Field {
            name: header::CONTENT_LENGTH,
            value: HeaderValue::from_static(""),
        },
        29 => Header::Field {
            name: header::CONTENT_LOCATION,
            value: HeaderValue::from_static(""),
        },
        30 => Header::Field {
            name: header::CONTENT_RANGE,
            value: HeaderValue::from_static(""),
        },
        31 => Header::Field {
            name: header::CONTENT_TYPE,
            value: HeaderValue::from_static(""),
        },
        32 => Header::Field {
            name: header::COOKIE,
            value: HeaderValue::from_static(""),
        },
        33 => Header::Field {
            name: header::DATE,
            value: HeaderValue::from_static(""),
        },
        34 => Header::Field {
            name: header::ETAG,
            value: HeaderValue::from_static(""),
        },
        35 => Header::Field {
            name: header::EXPECT,
            value: HeaderValue::from_static(""),
        },
        36 => Header::Field {
            name: header::EXPIRES,
            value: HeaderValue::from_static(""),
        },
        37 => Header::Field {
            name: header::FROM,
            value: HeaderValue::from_static(""),
        },
        38 => Header::Field {
            name: header::HOST,
            value: HeaderValue::from_static(""),
        },
        39 => Header::Field {
            name: header::IF_MATCH,
            value: HeaderValue::from_static(""),
        },
        40 => Header::Field {
            name: header::IF_MODIFIED_SINCE,
            value: HeaderValue::from_static(""),
        },
        41 => Header::Field {
            name: header::IF_NONE_MATCH,
            value: HeaderValue::from_static(""),
        },
        42 => Header::Field {
            name: header::IF_RANGE,
            value: HeaderValue::from_static(""),
        },
        43 => Header::Field {
            name: header::IF_UNMODIFIED_SINCE,
            value: HeaderValue::from_static(""),
        },
        44 => Header::Field {
            name: header::LAST_MODIFIED,
            value: HeaderValue::from_static(""),
        },
        45 => Header::Field {
            name: header::LINK,
            value: HeaderValue::from_static(""),
        },
        46 => Header::Field {
            name: header::LOCATION,
            value: HeaderValue::from_static(""),
        },
        47 => Header::Field {
            name: header::MAX_FORWARDS,
            value: HeaderValue::from_static(""),
        },
        48 => Header::Field {
            name: header::PROXY_AUTHENTICATE,
            value: HeaderValue::from_static(""),
        },
        49 => Header::Field {
            name: header::PROXY_AUTHORIZATION,
            value: HeaderValue::from_static(""),
        },
        50 => Header::Field {
            name: header::RANGE,
            value: HeaderValue::from_static(""),
        },
        51 => Header::Field {
            name: header::REFERER,
            value: HeaderValue::from_static(""),
        },
        52 => Header::Field {
            name: header::REFRESH,
            value: HeaderValue::from_static(""),
        },
        53 => Header::Field {
            name: header::RETRY_AFTER,
            value: HeaderValue::from_static(""),
        },
        54 => Header::Field {
            name: header::SERVER,
            value: HeaderValue::from_static(""),
        },
        55 => Header::Field {
            name: header::SET_COOKIE,
            value: HeaderValue::from_static(""),
        },
        56 => Header::Field {
            name: header::STRICT_TRANSPORT_SECURITY,
            value: HeaderValue::from_static(""),
        },
        57 => Header::Field {
            name: header::TRANSFER_ENCODING,
            value: HeaderValue::from_static(""),
        },
        58 => Header::Field {
            name: header::USER_AGENT,
            value: HeaderValue::from_static(""),
        },
        59 => Header::Field {
            name: header::VARY,
            value: HeaderValue::from_static(""),
        },
        60 => Header::Field {
            name: header::VIA,
            value: HeaderValue::from_static(""),
        },
        61 => Header::Field {
            name: header::WWW_AUTHENTICATE,
            value: HeaderValue::from_static(""),
        },
        _ => unreachable!(),
    }
}

#[cfg(test)]
mod test {
    use super::*;

    /// STATEMENT: `decode` removes decoded representations from `src`, keeps an incomplete one,
    /// and releases a fully decoded buffer.
    ///
    /// HOW:
    /// - Decode an indexed `:method` followed by a truncated literal and check `NeedMore`, the
    ///   single emitted header, and that `src` holds exactly the truncated literal.
    /// - Decode the complete literal from a heap-allocated buffer and check that `src` ends
    ///   empty and inline.
    #[test]
    fn test_decode_commits_representations() {
        let mut data = vec![0x82, 0x00, 3];
        data.extend(b"foo");
        data.push(100);
        data.extend([b'v'; 100]);

        let mut de = Decoder::default();
        let mut res = vec![];
        let mut src = Bytes::copy_from_slice(&data[..50]);
        let err = de.decode(&mut src, |h| res.push(h)).unwrap_err();
        assert_eq!(err, DecoderError::NeedMore(NeedMore::StringUnderflow));
        assert_eq!(res, vec![Header::Method(Method::GET)]);
        assert_eq!(src, &data[1..50]);

        let mut src = Bytes::copy_from_slice(&data[1..]);
        assert!(!src.is_inline());
        de.decode(&mut src, |h| res.push(h)).unwrap();
        assert_eq!(res.len(), 2);
        assert!(src.is_empty());
        assert!(src.is_inline(), "decoded buffer must not retain the allocation");
    }

    /// STATEMENT: Raw literal values share the source buffer, values that fit inline are copied
    /// and do not retain it.
    ///
    /// HOW:
    /// - Decode two non-indexed literals with raw 4-byte and 64-byte values.
    /// - Check that only the 64-byte value points into the source allocation.
    #[test]
    fn test_decode_raw_values() {
        let mut data = vec![];
        for len in [4, 64] {
            data.extend([0x00, 3]);
            data.extend(b"foo");
            data.push(len as u8);
            data.extend(vec![b'v'; len]);
        }
        let src = Bytes::copy_from_slice(&data);
        let range = src.as_ref().as_ptr_range();

        let mut res = vec![];
        Decoder::default()
            .decode(&mut src.clone(), |h| res.push(h))
            .unwrap();

        let values: Vec<_> = res
            .iter()
            .map(|h| match h {
                Header::Field { value, .. } => (value.len(), range.contains(&value.as_bytes().as_ptr())),
                h => panic!("unexpected header {h:?}"),
            })
            .collect();
        assert_eq!(values, vec![(4, false), (64, true)]);
    }

    /// STATEMENT: Decoding a string from empty input requests more bytes.
    ///
    /// HOW:
    /// - Create a `Decoder` with zero table capacity and an empty input buffer.
    /// - Call `decode_string` and assert `NeedMore::UnexpectedEndOfStream`.
    #[test]
    fn test_decode_string_empty() {
        let mut de = Decoder::new(0);
        let buf = Bytes::new();
        let err = de.decode_string(&mut Input::new(&buf)).unwrap_err();
        assert_eq!(err, DecoderError::NeedMore(NeedMore::UnexpectedEndOfStream));
    }

    /// STATEMENT: Decoding an empty HPACK header block succeeds.
    ///
    /// HOW:
    /// - Create a `Decoder` with zero table capacity and an empty input buffer.
    /// - Call `decode` and assert that it returns `Ok(())`.
    #[test]
    #[allow(clippy::unit_cmp, clippy::let_unit_value)]
    fn test_decode_empty() {
        let mut de = Decoder::new(0);
        let mut buf = Bytes::new();
        let empty = de.decode(&mut buf, |_| {}).unwrap();
        assert_eq!(empty, ());
    }

    /// STATEMENT: Decoded dynamic-table values do not retain the source allocation.
    ///
    /// HOW:
    /// - Place indexed literals for `foo` and `:path` after a 16 KiB allocation prefix.
    /// - Decode the sliced header block and check that two headers and table entries result.
    /// - Assert each stored value pointer lies outside the original allocation range.
    #[test]
    fn test_table_entries_do_not_reference_source() {
        let mut de = Decoder::default();

        // the header block is at the end of a larger allocation
        let mut data = vec![0; 16 * 1024];
        // literal with indexing, new name, not huffman encoded
        data.extend(&[0b0100_0000, 3]);
        data.extend(b"foo");
        data.extend(&[40]);
        data.extend(&[b'b'; 40]);
        // `:path` literal with indexing, indexed name
        data.extend(&[0b0100_0000 | 4, 40]);
        data.extend(&[b'/'; 40]);
        let src = Bytes::from(data);
        let range = src.as_ref().as_ptr_range();
        let mut buf = src.slice(16 * 1024..);
        drop(src);

        let mut res = vec![];
        de.decode(&mut buf, |h| res.push(h)).unwrap();
        assert_eq!(res.len(), 2);
        assert_eq!(de.table.entries.len(), 2);

        for entry in &de.table.entries {
            let Entry::Valid(entry) = entry else {
                panic!("unexpected entry: {entry:?}")
            };
            let ptr = match entry {
                Header::Field { value, .. } => value.as_bytes().as_ptr(),
                Header::Path(v) => v.as_bytes().as_ptr(),
                h => panic!("unexpected entry {h:?}"),
            };
            assert!(!range.contains(&ptr), "{entry:?}");
        }
    }

    /// STATEMENT: An incrementally indexed literal decodes even when the dynamic table has no
    /// capacity.
    ///
    /// HOW:
    /// - Decode a literal with Huffman-encoded name `foo` and value `bar` using
    ///   `Decoder::new(0)`.
    /// - Assert one matching `Header::Field` is emitted and the dynamic table size remains
    ///   zero.
    #[test]
    fn test_decode_indexed_larger_than_table() {
        let mut de = Decoder::new(0);

        let mut buf = BytesMut::new();
        buf.extend(&[0b0100_0000, 0x80 | 2]);
        buf.extend(huff_encode(b"foo"));
        buf.extend(&[0x80 | 3]);
        buf.extend(huff_encode(b"bar"));
        let mut buf = buf.freeze();

        let mut res = vec![];
        de.decode(&mut buf, |h| {
            res.push(h);
        })
        .unwrap();

        assert_eq!(res.len(), 1);
        assert_eq!(de.table.size(), 0);

        match res[0] {
            Header::Field { ref name, ref value } => {
                assert_eq!(name, "foo");
                assert_eq!(value, "bar");
            }
            _ => panic!(),
        }
    }

    /// STATEMENT: A literal with an indexed dynamic-table name takes the name from the table
    /// and the value from the block.
    ///
    /// HOW:
    /// - Insert `foo: bar` with an incremental-indexing literal.
    /// - Decode a non-indexed literal that names dynamic index 62 with value `baz`.
    /// - Check both decoded fields and that the table entry still holds `bar`.
    #[test]
    fn test_decode_literal_with_dynamic_name() {
        let mut de = Decoder::default();
        let mut buf = Bytes::from_static(b"\x40\x03foo\x03bar\x0f\x2f\x03baz");

        let mut res = vec![];
        de.decode(&mut buf, |h| res.push(h)).unwrap();

        let foo = Bytes::from_static(b"foo");
        assert_eq!(
            res,
            vec![
                Header::new(&foo, Bytes::from_static(b"bar")).unwrap(),
                Header::new(&foo, Bytes::from_static(b"baz")).unwrap(),
            ]
        );
        assert_eq!(
            de.table.entries[0],
            Entry::Valid(Header::new(&foo, Bytes::from_static(b"bar")).unwrap())
        );
    }

    /// STATEMENT: A literal naming a missing table entry fails before its value is read.
    ///
    /// HOW:
    /// - Decode a non-indexed literal naming index 62 against an empty dynamic table, with no
    ///   value bytes following.
    /// - Check the result is `InvalidTableIndex`, not `NeedMore`.
    /// - Check that `Table::get_with_value` also rejects index 0.
    #[test]
    fn test_decode_literal_with_invalid_name_index() {
        let mut de = Decoder::default();
        let mut buf = Bytes::from_static(b"\x0f\x2f");

        let res = de.decode(&mut buf, |_| {});
        assert!(matches!(res, Err(DecoderError::InvalidTableIndex)), "{res:?}");
        assert!(matches!(
            de.table.get_with_value(0, Bytes::new(), &mut false),
            Err(DecoderError::InvalidTableIndex)
        ));
    }

    /// STATEMENT: A missing indexed field neither emits a header nor consumes its representation.
    ///
    /// HOW:
    /// - Precede index zero or the missing first dynamic entry with an indexed `:method` and
    ///   the final static entry. Check the two callbacks and the remaining invalid byte.
    #[test]
    fn indexed_lookup_failure_keeps_representation() {
        for bad in [0x80, 0xbe] {
            let mut src = Bytes::from(vec![0x82, 0xbd, bad]);
            let mut headers = Vec::new();
            let res = Decoder::default().decode(&mut src, |h| headers.push(h));
            assert_eq!(res, Err(DecoderError::InvalidTableIndex));
            assert_eq!(headers, [Header::Method(Method::GET), get_static(61)]);
            assert_eq!(src.as_ref(), &[bad]);
        }
    }

    /// STATEMENT: Resuming a split integer emits its dynamic entry once in table order.
    ///
    /// HOW:
    /// - Populate 66 dynamic entries, decode the newest and an incomplete reference to the oldest.
    /// - Supply the missing octet and check that only the oldest entry is emitted on retry.
    #[test]
    fn indexed_continuation_resumes_without_duplicate_callback() {
        let mut de = Decoder::default();
        let first = Header::Path(ByteString::from("/first"));
        let last = Header::Path(ByteString::from("/last"));
        de.table.insert(first.clone(), false);
        for _ in 0..64 {
            de.table.insert(Header::Path(ByteString::from("/other")), false);
        }
        de.table.insert(last.clone(), false);
        let mut src = Bytes::from_static(&[0xbe, 0xff]);
        let mut headers = Vec::new();
        assert_eq!(
            de.decode(&mut src, |h| headers.push(h)),
            Err(DecoderError::NeedMore(NeedMore::IntegerUnderflow))
        );
        assert_eq!(headers.as_slice(), std::slice::from_ref(&last));
        assert_eq!(src.as_ref(), &[0xff]);
        let mut complete = src.to_vec();
        complete.push(0);
        let mut src = Bytes::from(complete);
        de.decode(&mut src, |h| headers.push(h)).unwrap();
        assert_eq!(headers, [last, first]);
        assert!(src.is_empty());
    }

    /// Encodes a Huffman `:path` literal that names static index 4.
    fn path_literal(first: u8, path: &[u8]) -> Vec<u8> {
        let enc = huff_encode(path);
        let mut buf = vec![first, 0x80 | u8::try_from(enc.len()).unwrap()];
        buf.extend_from_slice(&enc);
        buf
    }

    fn decode_one_path(de: &mut Decoder, block: &[u8]) -> Result<ByteString, DecoderError> {
        let mut res = vec![];
        de.decode(&mut Bytes::copy_from_slice(block), |h| res.push(h))?;
        match res.as_slice() {
            [Header::Path(v)] => Ok(v.clone()),
            r => panic!("unexpected headers {r:?}"),
        }
    }

    /// Returns the cached keys and their values.
    fn cached_paths(de: &Decoder) -> Vec<(&[u8], Option<&str>)> {
        de.paths
            .slots
            .iter()
            .filter(|s| !s.key.is_empty())
            .map(|s| (s.key.as_slice(), s.value.as_deref()))
            .collect()
    }

    /// STATEMENT: A repeated `:path` literal is cached on its second sighting, later hits share
    /// a detached value, and `release` clears the cache.
    ///
    /// HOW:
    /// - Decode the same 40-byte Huffman `:path` literal without indexing three times.
    /// - After the first decode, check the slot holds only the encoded key; after the second,
    ///   that it holds the value in a separate allocation from the decoded header.
    /// - Check the third result shares the cached value's pointer.
    /// - Decode it as a literal with indexing, check the same value and a table entry.
    /// - Call `release` and check the cache is empty.
    #[test]
    fn test_decode_path_cache() {
        const PATH: &str = "/grpc.testing.BenchmarkService/UnaryCall";
        let block = path_literal(0x04, PATH.as_bytes());
        let key = &block[1..];
        let mut de = Decoder::default();

        assert_eq!(decode_one_path(&mut de, &block).unwrap(), PATH);
        assert_eq!(cached_paths(&de), vec![(key, None)]);

        let second = decode_one_path(&mut de, &block).unwrap();
        assert_eq!(second, PATH);
        assert_eq!(cached_paths(&de), vec![(key, Some(PATH))]);
        let cached = de.paths.slots[0].value.clone().unwrap();
        assert_ne!(cached.as_ptr(), second.as_ptr(), "cached value must be detached");

        let third = decode_one_path(&mut de, &block).unwrap();
        assert_eq!(third, PATH);
        assert_eq!(third.as_ptr(), cached.as_ptr());

        let mut indexed = block.clone();
        indexed[0] = 0x44;
        assert_eq!(decode_one_path(&mut de, &indexed).unwrap(), PATH);
        assert_eq!(
            de.table.entries[0],
            Entry::Valid(Header::Path(ByteString::from(PATH)))
        );

        de.release();
        assert_eq!(cached_paths(&de), Vec::<(&[u8], Option<&str>)>::new());
    }

    /// STATEMENT: The `:path` cache replaces slots that were not hit since the last sweep, so
    /// a hot path survives a stream of unique paths.
    ///
    /// HOW:
    /// - Decode a hot path twice so it is cached, then four unique paths once each.
    /// - Check the hot path is still cached and the oldest unique path was replaced.
    /// - Decode eight more unique paths without hitting the hot path and check it was
    ///   replaced.
    #[test]
    fn test_decode_path_cache_replacement() {
        let hot = path_literal(0x04, b"/hot.Service/Call");
        let unique: Vec<_> = (0..12)
            .map(|i| path_literal(0x04, format!("/unique.Service/Call{i}").as_bytes()))
            .collect();
        let mut de = Decoder::default();

        decode_one_path(&mut de, &hot).unwrap();
        decode_one_path(&mut de, &hot).unwrap();
        for block in &unique[..4] {
            decode_one_path(&mut de, block).unwrap();
        }
        let keys: Vec<_> = cached_paths(&de).into_iter().map(|(k, _)| k).collect();
        assert!(keys.contains(&&hot[1..]), "{keys:?}");
        assert!(!keys.contains(&&unique[0][1..]), "{keys:?}");
        assert_eq!(cached_paths(&de)[0].1, Some("/hot.Service/Call"));

        for block in &unique[4..] {
            decode_one_path(&mut de, block).unwrap();
        }
        let keys: Vec<_> = cached_paths(&de).into_iter().map(|(k, _)| k).collect();
        assert!(!keys.contains(&&hot[1..]), "{keys:?}");
    }

    /// STATEMENT: Never-indexed, oversized and invalid `:path` literals are not cached.
    ///
    /// HOW:
    /// - Decode a never-indexed Huffman `:path` literal twice and a raw 130-byte `:path`
    ///   literal twice, checking the values and an empty cache.
    /// - Decode a raw `:path` literal with invalid UTF-8 twice, checking `InvalidUtf8` and an
    ///   empty cache.
    #[test]
    fn test_decode_path_cache_bypass() {
        let mut de = Decoder::default();

        let never = path_literal(0x14, b"/secret.Service/Call");
        for _ in 0..2 {
            assert_eq!(decode_one_path(&mut de, &never).unwrap(), "/secret.Service/Call");
        }

        let long = format!("/{}", "a".repeat(129));
        let mut block = vec![0x04, 0x7f, 3];
        block.extend_from_slice(long.as_bytes());
        for _ in 0..2 {
            assert_eq!(decode_one_path(&mut de, &block).unwrap(), long.as_str());
        }
        assert_eq!(cached_paths(&de), Vec::<(&[u8], Option<&str>)>::new());

        for _ in 0..2 {
            let res = decode_one_path(&mut de, b"\x04\x02\xff\xfe");
            assert_eq!(res.unwrap_err(), DecoderError::InvalidUtf8);
        }
        assert_eq!(cached_paths(&de), Vec::<(&[u8], Option<&str>)>::new());
    }

    /// STATEMENT: `:path` keys with equal tags are told apart by their octets.
    ///
    /// HOW:
    /// - Build two raw `:path` literals of equal length that end in the same 8 octets and check
    ///   that their `key_tag` values are equal.
    /// - Decode the first twice so its value is cached, then decode the second twice and check
    ///   each result is the second path.
    #[test]
    fn test_decode_path_cache_tag_collision() {
        let raw = |path: &str| {
            let mut block = vec![0x04, u8::try_from(path.len()).unwrap()];
            block.extend_from_slice(path.as_bytes());
            block
        };
        let first = raw("/a.Service/Method");
        let second = raw("/b.Service/Method");
        assert_eq!(key_tag(&first[1..]), key_tag(&second[1..]));
        let mut de = Decoder::default();

        for _ in 0..2 {
            assert_eq!(decode_one_path(&mut de, &first).unwrap(), "/a.Service/Method");
        }
        for _ in 0..2 {
            assert_eq!(decode_one_path(&mut de, &second).unwrap(), "/b.Service/Method");
        }
    }

    fn huff_encode(src: &[u8]) -> BytesMut {
        let mut buf = BytesMut::new();
        huffman::encode(src, &mut buf);
        buf
    }

    /// STATEMENT: HPACK decoding resumes correctly at every byte boundary of a mixed header
    /// block.
    ///
    /// HOW:
    /// - Combine static indexes, a new literal, and a dynamic index with every name/value
    ///   Huffman choice.
    /// - Decode each possible prefix, accepting success or `DecoderError::NeedMore`, then
    ///   append the suffix.
    /// - Check the four expected headers in order and an empty, inline source buffer.
    #[test]
    fn test_decode_at_every_split() {
        for huff_name in [false, true] {
            for huff_value in [false, true] {
                let mut data = BytesMut::new();
                data.extend_from_slice(&[0x82, 0x40]);
                for (text, huff) in [(b"foo".as_slice(), huff_name), (b"bar", huff_value)] {
                    if huff {
                        let encoded = huff_encode(text);
                        data.extend_from_slice(&[0x80 | encoded.len() as u8]);
                        data.extend_from_slice(&encoded);
                    } else {
                        data.extend_from_slice(&[text.len() as u8]);
                        data.extend_from_slice(text);
                    }
                }
                data.extend_from_slice(&[0xbe, 0x84]);

                let field = Header::new(&Bytes::from_static(b"foo"), Bytes::from_static(b"bar")).unwrap();
                let expected = vec![
                    Header::Method(Method::GET),
                    field.clone(),
                    field,
                    Header::Path(ByteString::from_static("/")),
                ];

                for split in 0..=data.len() {
                    let mut de = Decoder::default();
                    let mut src = Bytes::copy_from_slice(&data[..split]);
                    let mut headers = Vec::new();
                    let result = de.decode(&mut src, |h| headers.push(h));
                    assert!(
                        matches!(result, Ok(()) | Err(DecoderError::NeedMore(_))),
                        "split={split}, huff_name={huff_name}, huff_value={huff_value}: {result:?}"
                    );

                    let mut src = BytesMut::from(src);
                    src.extend_from_slice(&data[split..]);
                    let mut src = src.freeze();
                    de.decode(&mut src, |h| headers.push(h)).unwrap();
                    assert_eq!(headers, expected, "split={split}");
                    assert!(src.is_empty());
                    assert!(src.is_inline());
                }
            }
        }
    }

    /// STATEMENT: A literal with a plain name resumes decoding after an incomplete Huffman
    /// value.
    ///
    /// HOW:
    /// - Decode `foo` with only the first byte of the Huffman-encoded `bar` value.
    /// - Assert `NeedMore::StringUnderflow`, append the remaining value bytes, and decode
    ///   again.
    /// - Check one `foo: bar` field is emitted and the zero-capacity table stays empty.
    #[test]
    fn test_decode_continuation_header_with_non_huff_encoded_name() {
        let mut de = Decoder::new(0);
        let value = huff_encode(b"bar");
        let mut buf = BytesMut::new();
        // header name is non_huff encoded
        buf.extend(&[0b0100_0000, 3]);
        buf.extend(b"foo");
        // header value is partial
        buf.extend(&[0x80 | 3]);
        buf.extend(&value[0..1]);
        let mut buf = buf.freeze();

        let mut res = vec![];
        let e = de
            .decode(&mut buf, |h| {
                res.push(h);
            })
            .unwrap_err();
        // decode error because the header value is partial
        assert_eq!(e, DecoderError::NeedMore(NeedMore::StringUnderflow));

        // extend buf with the remaining header value
        let mut buf = BytesMut::from(buf);
        buf.extend(&value[1..]);
        let mut buf = buf.freeze();
        de.decode(&mut buf, |h| {
            res.push(h);
        })
        .unwrap();

        assert_eq!(res.len(), 1);
        assert_eq!(de.table.size(), 0);

        match res[0] {
            Header::Field { ref name, ref value } => {
                assert_eq!(name, "foo");
                assert_eq!(value, "bar");
            }
            _ => panic!(),
        }
    }

    /// STATEMENT: Repeated `queue_size_update` calls keep the largest limit, and the next
    /// `decode` enforces it on dynamic table size updates.
    ///
    /// HOW:
    /// - Check that `Decoder::new(100)` rejects an update to 300 with `InvalidMaxDynamicSize`.
    /// - Queue limits of 300 then 200, decode an update to 300 and check that the table
    ///   maximum is 300.
    /// - Check that an update to 301 fails with `InvalidMaxDynamicSize`.
    #[test]
    fn queued_size_updates_keep_the_largest() {
        // 5-bit prefix: 31, then 300 - 31 = 269 = 0x0d + (2 << 7)
        const UPDATE_300: &[u8] = &[0x3f, 0x8d, 0x02];
        const UPDATE_301: &[u8] = &[0x3f, 0x8e, 0x02];
        let update =
            |de: &mut Decoder, block: &[u8]| de.decode(&mut Bytes::copy_from_slice(block), |_| {});

        let mut de = Decoder::new(100);
        assert_eq!(
            update(&mut de, UPDATE_300),
            Err(DecoderError::InvalidMaxDynamicSize)
        );

        de.queue_size_update(300);
        de.queue_size_update(200);
        assert_eq!(update(&mut de, UPDATE_300), Ok(()));
        assert_eq!(de.table.max_size, 300);
        assert_eq!(
            update(&mut de, UPDATE_301),
            Err(DecoderError::InvalidMaxDynamicSize)
        );
    }

    /// STATEMENT: `decode_int` requests more input when an integer's first byte is missing,
    /// without consuming anything.
    ///
    /// HOW:
    /// - Decode the one-byte integer 5 with a 7-bit prefix, leaving the `Input` at its end.
    /// - Call `decode_int` again on it and on an empty `Input`, and check
    ///   `NeedMore::IntegerUnderflow` and that neither position moved.
    #[test]
    fn decode_int_without_first_byte_needs_more() {
        let src = Bytes::from_static(&[0x05]);
        let mut input = Input::new(&src);
        assert_eq!(decode_int(&mut input, 7), Ok(5));
        let empty = Bytes::new();
        let mut empty = Input::new(&empty);

        for input in [&mut input, &mut empty] {
            let pos = input.pos;
            assert_eq!(
                decode_int(input, 7),
                Err(DecoderError::NeedMore(NeedMore::IntegerUnderflow))
            );
            assert_eq!(input.pos, pos);
        }
    }

    /// STATEMENT: Evicting a dynamic entry with an invalid pseudo-header value lowers the
    /// invalid-entry count, evicting a valid entry does not, and lookups of a remaining
    /// invalid entry are still flagged.
    ///
    /// HOW:
    /// - Use a table that holds two 45-byte `:authority` entries and insert `a b`
    ///   (invalid), `abc`, `c d` (invalid, evicts `a b`) and `xyz` (evicts `abc`), checking
    ///   `take_malformed` after each and that `Table::invalid` stays 1.
    /// - Reference `c d` by index 63 and check it is flagged.
    /// - Insert `123`, which evicts `c d`, and check that `Table::invalid` is 0 and that
    ///   referencing both remaining entries is not flagged.
    #[test]
    fn evicting_invalid_pseudo_entry_updates_count() {
        fn decode(de: &mut Decoder, block: &[u8]) -> bool {
            de.decode(&mut Bytes::copy_from_slice(block), |_| {}).unwrap();
            de.take_malformed()
        }
        // literal with incremental indexing, static `:authority` name
        let insert = |value: &[u8; 3]| [0x41, 3, value[0], value[1], value[2]];

        let mut de = Decoder::new(2 * 45);
        for (value, invalid) in [(b"a b", true), (b"abc", false), (b"c d", true), (b"xyz", false)] {
            assert_eq!(decode(&mut de, &insert(value)), invalid);
            assert_eq!(de.table.invalid, 1);
        }
        assert!(decode(&mut de, &[0xbf]));

        assert!(!decode(&mut de, &insert(b"123")));
        assert_eq!(de.table.invalid, 0);
        assert!(!decode(&mut de, &[0xbe, 0xbf]));
    }

    /// STATEMENT: Literals with an invalid name or value fail with the error the frame layer
    /// maps to `PROTOCOL_ERROR`, without emitting a header.
    ///
    /// HOW:
    /// - Decode non-indexed literals with a literal name: bad UTF-8 in `:authority`, an
    ///   invalid field value, an uppercase and an invalid field name, an invalid `:method`,
    ///   an invalid `:status` and an unknown pseudo-header.
    /// - Decode non-indexed literals naming static `:method` and `:status` with invalid values.
    /// - Check each error, `InvalidUtf8` except for `InvalidPseudoheader` and the indexed
    ///   `:status` name's `InvalidStatusCode`, and that no header was emitted.
    #[test]
    fn invalid_literal_headers_are_rejected() {
        fn literal(name: &[u8], value: &[u8]) -> Vec<u8> {
            let mut block = vec![0x00, u8::try_from(name.len()).unwrap()];
            block.extend_from_slice(name);
            block.push(u8::try_from(value.len()).unwrap());
            block.extend_from_slice(value);
            block
        }
        fn indexed_name(index: u8, value: &[u8]) -> Vec<u8> {
            let mut block = vec![index, u8::try_from(value.len()).unwrap()];
            block.extend_from_slice(value);
            block
        }

        let cases = [
            (
                "bad UTF-8 :authority",
                literal(b":authority", b"\xff"),
                DecoderError::InvalidUtf8,
            ),
            ("invalid value", literal(b"x", b"a\nb"), DecoderError::InvalidUtf8),
            (
                "uppercase name",
                literal(b"X-Id", b"a"),
                DecoderError::InvalidUtf8,
            ),
            ("invalid name", literal(b"x y", b"a"), DecoderError::InvalidUtf8),
            (
                "invalid :method",
                literal(b":method", b"G T"),
                DecoderError::InvalidUtf8,
            ),
            (
                "literal :status",
                literal(b":status", b"abc"),
                DecoderError::InvalidUtf8,
            ),
            (
                "unknown pseudo",
                literal(b":foo", b"a"),
                DecoderError::InvalidPseudoheader,
            ),
            (
                "indexed :method",
                indexed_name(2, b"G T"),
                DecoderError::InvalidUtf8,
            ),
            (
                "indexed :status",
                indexed_name(8, b"abc"),
                DecoderError::InvalidStatusCode,
            ),
        ];
        for (label, block, err) in cases {
            let mut headers = vec![];
            let res = Decoder::default().decode(&mut Bytes::from(block), |h| headers.push(h));
            assert_eq!(res, Err(err), "{label}");
            assert!(headers.is_empty(), "{label}: {headers:?}");
        }
    }

    /// STATEMENT: `decode_message` skips a field with an invalid name or value and keeps the
    /// dynamic table in sync with the peer's.
    ///
    /// HOW:
    /// - For each kind of malformed field, with plain and Huffman strings, decode a block with
    ///   `a: 1`, the field with and without indexing, and `b: 2`. Check that only `a` and `b`
    ///   are emitted, that the block is flagged, and that the table grows by the three indexed
    ///   fields.
    /// - Reference `b` and `a` by index and check they are emitted and not flagged, then the
    ///   malformed entry and check it is flagged only.
    /// - Use the name of the malformed entry with another value and check it is emitted if the
    ///   name is valid and flagged if not.
    /// - Set the table size to 0 and insert a malformed field, and check the table is empty.
    /// - Evict a malformed entry from a full table and check that a remaining `:authority`
    ///   value with a space is still flagged.
    #[test]
    fn malformed_fields_keep_table_in_sync() {
        fn decode(de: &mut Decoder, block: &[u8]) -> (Vec<Header>, bool) {
            let mut headers = vec![];
            let mut src = Bytes::copy_from_slice(block);
            de.decode_message(&mut src, |h| headers.push(h)).unwrap();
            assert!(src.is_empty());
            (headers, de.take_malformed())
        }
        fn string(dst: &mut Vec<u8>, value: &[u8], huff: bool) {
            let encoded = huff_encode(value);
            let (flag, value) = if huff { (0x80, &encoded[..]) } else { (0, value) };
            dst.push(flag | u8::try_from(value.len()).unwrap());
            dst.extend_from_slice(value);
        }
        fn header(name: &'static [u8], value: &'static [u8]) -> Header {
            Header::new(&Bytes::from_static(name), Bytes::from_static(value)).unwrap()
        }
        const A: &[u8] = &[0x40, 1, b'a', 1, b'1'];
        const B: &[u8] = &[0x40, 1, b'b', 1, b'2'];

        // static name index or 0, name, invalid value, whether the name is valid
        let cases: [(u8, &[u8], &[u8], bool); 9] = [
            (0, b"X-Id", b"200", false),
            (0, b"x y", b"200", false),
            (0, b"", b"200", false),
            (0, b":foo", b"200", false),
            (0, b"x-lf", b"a\nb", true),
            (0, b":scheme", b"\xff", true),
            (2, b":method", b"G T", true),
            (4, b":path", b"/\xff", true),
            (8, b":status", b"abc", true),
        ];
        let mut de = Decoder::default();
        for (index, name, value, valid_name) in cases {
            for huff in [false, true] {
                let mut field = vec![0x40 | index];
                if index == 0 {
                    string(&mut field, name, huff);
                }
                string(&mut field, value, huff);
                let mut block = [A, &field].concat();
                field[0] = index;
                block.extend([&field, B].concat());

                let label = format!("{name:?}: {value:?}, huffman: {huff}");
                let size = de.table.size() + 34 + (32 + name.len() + value.len()) + 34;
                let (a, b) = (header(b"a", b"1"), header(b"b", b"2"));
                assert_eq!(
                    decode(&mut de, &block),
                    (vec![a.clone(), b.clone()], true),
                    "{label}"
                );
                assert_eq!(de.table.size(), size, "{label}");

                assert_eq!(decode(&mut de, &[0xbe, 0xc0]), (vec![b, a], false), "{label}");
                assert_eq!(decode(&mut de, &[0xbf]), (vec![], true), "{label}");

                // literal without indexing, name index 63
                let res = decode(&mut de, &[0x0f, 63 - 15, 3, b'2', b'0', b'0']);
                if valid_name {
                    assert_eq!(res, (vec![header(name, b"200")], false), "{label}");
                } else {
                    assert_eq!(res, (vec![], true), "{label}");
                }
            }
        }
        assert_eq!(decode(&mut de, &[0x20, 0x40, 1, b'X', 1, b'a']), (vec![], true));
        assert_eq!((de.table.size(), de.table.entries.len()), (0, 0));

        let mut de = Decoder::new(2 * 45);
        assert!(decode(&mut de, b"\x40\x04X-Id\x09123456789").1);
        assert!(decode(&mut de, b"\x41\x03a b").1);
        assert!(!decode(&mut de, b"\x41\x03xyz").1);
        assert_eq!(de.table.entries.len(), 2);
        assert!(decode(&mut de, &[0xbf]).1);
    }

    /// STATEMENT: `Name::as_slice` returns the wire name of every pseudo-header, which
    /// `Header::new` parses back to the same header.
    ///
    /// HOW:
    /// - For a header of each pseudo-header kind, call `Header::new` with
    ///   `name().as_slice()` and `value_slice()`.
    /// - Check the result equals the original header.
    #[test]
    fn pseudo_header_names_round_trip() {
        let headers = [
            Header::Authority(ByteString::from_static("example.com")),
            Header::Method(Method::PUT),
            Header::Scheme(ByteString::from_static("https")),
            Header::Path(ByteString::from_static("/a")),
            Header::Protocol(ByteString::from_static("websocket")),
            Header::Status(StatusCode::PARTIAL_CONTENT),
        ];
        for header in headers {
            let name = Bytes::copy_from_slice(header.name().as_slice());
            let value = Bytes::copy_from_slice(header.value_slice());
            assert_eq!(Header::new(&name, value), Ok(header));
        }
    }
}
