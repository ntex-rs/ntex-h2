use std::rc::Rc;

use ntex_bytes::{BytesMut, SpareWriter};
use ntex_http::{HeaderMap, HeaderValue, StatusCode, header::HeaderName};

use super::header::{HeaderRef, has_edge_whitespace};
use super::{Header, huffman, table::Index, table::Table};

/// Stateful HPACK header encoder.
#[derive(Debug)]
pub struct Encoder {
    table: Table,
    size_update: Option<SizeUpdate>,
    blocks: BlockCache,
}

/// Largest header block kept by the block cache. An indexed field usually takes one or
/// two bytes.
const CACHED_BLOCK_MAX: usize = 32;

/// Recently encoded header blocks of shared header maps.
#[derive(Debug, Default)]
struct BlockCache {
    slots: [Option<CachedBlock>; 2],
    // The slot replaced by the next insertion
    next: usize,
}

#[derive(Debug)]
struct CachedBlock {
    // Keeps the map alive and unchanged. While this clone exists, the map cannot be
    // mutated and its address cannot be reused.
    fields: Rc<HeaderMap>,
    status: Option<StatusCode>,
    version: usize,
    len: u8,
    block: [u8; CACHED_BLOCK_MAX],
}

/// Pending dynamic table size update.
///
/// `Two` signals the smallest size before the final one (RFC 7541 §4.2).
#[derive(Debug, Copy, Clone, Eq, PartialEq)]
enum SizeUpdate {
    One(usize),
    Two(usize, usize), // min, max
}

impl Encoder {
    /// Creates an encoder with a dynamic table of `max_size` bytes.
    ///
    /// The table index holds at least `capacity` entries before it grows.
    pub fn new(max_size: usize, capacity: usize) -> Encoder {
        Encoder {
            table: Table::new(max_size, capacity),
            size_update: None,
            blocks: BlockCache::default(),
        }
    }

    /// Releases the dynamic table.
    ///
    /// The table no longer matches the peer's, so the encoder must not be used for the
    /// same connection afterwards.
    pub(crate) fn release(&mut self) {
        self.size_update = None;
        self.table = Table::new(self.table.max_size(), 0);
        self.blocks = BlockCache::default();
    }

    #[cfg(test)]
    /// Returns the dynamic table size and index capacity.
    pub(crate) fn retained(&self) -> (usize, usize) {
        (self.table.size(), self.table.capacity())
    }

    /// Queues a dynamic table size update.
    ///
    /// The next header block starts with it (RFC 7541 §6.3). If the size is lowered and
    /// then raised before that block, both the smallest and the final size are sent
    /// (RFC 7541 §4.2).
    pub fn update_max_size(&mut self, val: usize) {
        match self.size_update {
            Some(SizeUpdate::One(old)) => {
                if val > old {
                    if old > self.table.max_size() {
                        self.size_update = Some(SizeUpdate::One(val));
                    } else {
                        self.size_update = Some(SizeUpdate::Two(old, val));
                    }
                } else {
                    self.size_update = Some(SizeUpdate::One(val));
                }
            }
            Some(SizeUpdate::Two(min, _)) => {
                if val < min {
                    self.size_update = Some(SizeUpdate::One(val));
                } else {
                    self.size_update = Some(SizeUpdate::Two(min, val));
                }
            }
            None => {
                // No update is needed if the size already matches
                if val != self.table.max_size() {
                    self.size_update = Some(SizeUpdate::One(val));
                }
            }
        }
    }

    #[allow(clippy::missing_panics_doc)]
    /// Encodes a header block into `dst`, starting with any pending size update.
    ///
    /// A header with a `None` name reuses the name of the previous header, and its value
    /// is not added to the dynamic table. Leading and trailing whitespace of field values
    /// is not encoded, because a peer must reject it (RFC 9113 §8.2.1).
    ///
    /// # Panics
    ///
    /// Panics if the first header has a `None` name.
    pub fn encode<I>(&mut self, headers: I, dst: &mut BytesMut)
    where
        I: IntoIterator<Item = Header<Option<HeaderName>>>,
    {
        let mut dst = dst.spare_writer(0);
        self.encode_size_updates(&mut dst);

        let mut last = None;

        for header in headers {
            match header.reify() {
                Ok(header) => {
                    let index = self.encode_indexed(header.as_ref(), &mut dst);

                    // The table does not change until the next named header,
                    // so the index stays valid for the nameless values.
                    last = Some(match Table::resolve_idx(index) {
                        Some(idx) => LastName::Index(idx),
                        None => LastName::Literal(header),
                    });
                }
                // The name repeats the previous one, so reuse its index or literal
                // without a table lookup. The value is not indexed, so only its bytes
                // are trimmed.
                Err(value) => match last.as_ref() {
                    Some(LastName::Index(idx)) => {
                        let bytes = value.as_bytes().trim_ascii();
                        encode_not_indexed(*idx, bytes, value.is_sensitive(), &mut dst);
                    }
                    Some(LastName::Literal(header)) => {
                        encode_not_indexed2(
                            header.name().as_slice(),
                            value.as_bytes().trim_ascii(),
                            value.is_sensitive(),
                            &mut dst,
                        );
                    }
                    None => {
                        panic!("encoding header without name, but no previous index to use for name")
                    }
                },
            }
        }
    }

    /// Encodes pending dynamic table size updates and resizes the table.
    ///
    /// Must be called once at the start of each header block encoded with `encode_ref`
    /// or `encode_shared`.
    pub(crate) fn encode_size_updates(&mut self, dst: &mut SpareWriter<'_>) {
        match self.size_update.take() {
            Some(SizeUpdate::One(val)) => {
                self.table.resize(val);
                encode_size_update(val, dst);
            }
            Some(SizeUpdate::Two(min, max)) => {
                self.table.resize(min);
                self.table.resize(max);
                encode_size_update(min, dst);
                encode_size_update(max, dst);
            }
            None => {}
        }
    }

    /// Returns the cached header block of a shared header map when no dynamic
    /// table size update is pending and the block fits in `max_size`.
    pub(crate) fn cached_shared(
        &mut self,
        fields: &Rc<HeaderMap>,
        status: Option<StatusCode>,
        max_size: usize,
    ) -> Option<&[u8]> {
        if self.size_update.is_some() {
            return None;
        }
        let version = self.table.version();
        self.blocks
            .get(fields, status, version)
            .filter(|block| block.len() <= max_size)
    }

    /// Encodes the header block of a shared header map into `dst`.
    ///
    /// `encode` writes the block. Of the pseudo-headers it may encode only `:status`,
    /// the only one in the cache key. A block of at most `CACHED_BLOCK_MAX` bytes that
    /// leaves the dynamic table unchanged is cached. It is reused while the table version,
    /// `fields` and `status` are the same.
    pub(crate) fn encode_shared<F>(
        &mut self,
        fields: &Rc<HeaderMap>,
        status: Option<StatusCode>,
        dst: &mut BytesMut,
        encode: F,
    ) where
        F: FnOnce(&mut Self, &mut SpareWriter<'_>),
    {
        let version = self.table.version();
        if let Some(block) = self.blocks.get(fields, status, version) {
            dst.extend_from_slice(block);
            return;
        }

        let start = dst.len();
        {
            let mut w = dst.spare_writer(0);
            encode(self, &mut w);
        }
        // A block that changed the table can never match, so keep the slot
        if self.table.version() == version {
            self.blocks.insert(fields, status, version, &dst[start..]);
        }
    }

    /// Encodes a borrowed header into `dst`.
    #[inline]
    pub(crate) fn encode_ref(&mut self, header: HeaderRef<'_>, dst: &mut SpareWriter<'_>) {
        self.encode_indexed(header, dst);
    }

    #[inline]
    fn encode_indexed(&mut self, header: HeaderRef<'_>, dst: &mut SpareWriter<'_>) -> Index {
        if let HeaderRef::Field { name, value } = header
            && has_edge_whitespace(value.as_bytes())
        {
            return self.encode_trimmed(name, value, dst);
        }
        let index = self.table.index(header);
        encode_header(index, header, dst);
        index
    }

    /// Encodes a field without the leading and trailing whitespace of its value.
    ///
    /// The dynamic table stores the trimmed value, so it matches the peer's table.
    #[cold]
    #[inline(never)]
    fn encode_trimmed(
        &mut self,
        name: &HeaderName,
        value: &HeaderValue,
        dst: &mut SpareWriter<'_>,
    ) -> Index {
        let bytes = value.as_bytes();
        let start = bytes.len() - bytes.trim_ascii_start().len();
        let end = start + bytes.trim_ascii().len();
        // SAFETY: a part of a valid value is valid
        let mut trimmed =
            unsafe { HeaderValue::from_shared_unchecked(value.as_shared().slice(start..end)) };
        trimmed.set_sensitive(value.is_sensitive());
        let header = HeaderRef::Field {
            name,
            value: &trimmed,
        };
        let index = self.table.index(header);
        encode_header(index, header, dst);
        index
    }
}

impl BlockCache {
    fn get(
        &mut self,
        fields: &Rc<HeaderMap>,
        status: Option<StatusCode>,
        version: usize,
    ) -> Option<&[u8]> {
        let idx = self.slots.iter().position(|slot| {
            slot.as_ref().is_some_and(|slot| {
                slot.version == version && slot.status == status && Rc::ptr_eq(&slot.fields, fields)
            })
        })?;
        self.next = idx ^ 1;
        self.slots[idx]
            .as_ref()
            .map(|slot| &slot.block[..slot.len as usize])
    }

    fn insert(
        &mut self,
        fields: &Rc<HeaderMap>,
        status: Option<StatusCode>,
        version: usize,
        block: &[u8],
    ) {
        if block.len() > CACHED_BLOCK_MAX {
            return;
        }
        // `next` is never the most recently used slot, so that block is kept
        let idx = self.next;
        let mut cached = CachedBlock {
            fields: fields.clone(),
            status,
            version,
            len: block.len() as u8,
            block: [0; CACHED_BLOCK_MAX],
        };
        cached.block[..block.len()].copy_from_slice(block);
        self.slots[idx] = Some(cached);
        self.next = idx ^ 1;
    }
}

/// Name of the previous header, used for nameless values.
enum LastName {
    Index(usize),
    Literal(Header),
}

/// Maximum input length whose Huffman encoding always fits in a one-byte
/// 7-bit HPACK integer prefix (`33 * 30 / 8 = 123.75 < 127`).
const SHORT_STR_MAX: usize = 33;

/// Encodes `header` with the representation chosen by the table (RFC 7541 §6).
#[inline]
fn encode_header(index: Index, header: HeaderRef<'_>, dst: &mut SpareWriter<'_>) {
    match index {
        Index::Indexed(idx) => {
            encode_int(idx, 7, 0x80, dst);
        }
        Index::Name(idx) => {
            encode_not_indexed(idx, header.value_slice(), header.is_sensitive(), dst);
        }
        Index::Inserted(_) => {
            assert!(!header.is_sensitive());

            dst.push(0b0100_0000);

            encode_str(header.name().as_slice(), dst);
            encode_str(header.value_slice(), dst);
        }
        Index::InsertedValue(idx, _) => {
            assert!(!header.is_sensitive());

            encode_int(idx, 6, 0b0100_0000, dst);
            encode_str(header.value_slice(), dst);
        }
        Index::NotIndexed => {
            encode_not_indexed2(
                header.name().as_slice(),
                header.value_slice(),
                header.is_sensitive(),
                dst,
            );
        }
    }
}

impl Default for Encoder {
    fn default() -> Encoder {
        Encoder::new(4096, 0)
    }
}

/// Encodes a dynamic table size update (RFC 7541 §6.3).
fn encode_size_update(val: usize, dst: &mut SpareWriter<'_>) {
    encode_int(val, 5, 0b0010_0000, dst);
}

/// Encodes a literal without indexing, or never indexed if `sensitive`, with an indexed
/// name (RFC 7541 §6.2.2, §6.2.3).
#[inline]
fn encode_not_indexed(name: usize, value: &[u8], sensitive: bool, dst: &mut SpareWriter<'_>) {
    if sensitive {
        encode_int(name, 4, 0b10000, dst);
    } else {
        encode_int(name, 4, 0, dst);
    }

    encode_str(value, dst);
}

/// Encodes a literal without indexing, or never indexed if `sensitive`, with a literal
/// name (RFC 7541 §6.2.2, §6.2.3).
fn encode_not_indexed2(name: &[u8], value: &[u8], sensitive: bool, dst: &mut SpareWriter<'_>) {
    if sensitive {
        dst.push(0b10000);
    } else {
        dst.push(0);
    }

    encode_str(name, dst);
    encode_str(value, dst);
}

/// Encodes a string literal (RFC 7541 §5.2). Non-empty strings are always Huffman-encoded.
fn encode_str(val: &[u8], dst: &mut SpareWriter<'_>) {
    if val.is_empty() {
        dst.push(0);
    } else if val.len() <= SHORT_STR_MAX {
        // The length fits in one byte, so reserve room for the longest codes and
        // write the length after the string
        let max_len = (val.len() * 30).div_ceil(8);
        dst.reserve(1 + max_len);
        let spare = dst.spare_capacity_mut();
        let huff_len = huffman::encode_into(val, &mut spare[1..]);
        debug_assert!(encode_int_one_byte(huff_len, 7));
        spare[0].write(0x80 | huff_len as u8);
        // SAFETY: `spare[0]` and `spare[1..1 + huff_len]` were initialized above.
        unsafe { dst.advance(1 + huff_len) };
    } else {
        let huff_len = huffman::encoded_len(val);
        encode_int(huff_len, 7, 0x80, dst);
        dst.reserve(huff_len);
        let written = huffman::encode_into(val, dst.spare_capacity_mut());
        debug_assert_eq!(written, huff_len);
        // SAFETY: `encode_into` initialized `written` bytes at the start of `spare_capacity_mut()`.
        unsafe { dst.advance(written) };
    }
}

/// Encodes an integer with a `prefix_bits`-bit prefix (RFC 7541 §5.1).
///
/// `first_byte` holds the representation bits above the prefix.
#[inline]
fn encode_int(value: usize, prefix_bits: usize, first_byte: u8, dst: &mut SpareWriter<'_>) {
    if encode_int_one_byte(value, prefix_bits) {
        dst.push(first_byte | value as u8);
    } else {
        encode_int_multi(value, prefix_bits, first_byte, dst);
    }
}

/// Encodes an integer that does not fit in the prefix.
#[cold]
#[inline(never)]
fn encode_int_multi(mut value: usize, prefix_bits: usize, first_byte: u8, dst: &mut SpareWriter<'_>) {
    let low = (1 << prefix_bits) - 1;

    value -= low;

    dst.push(first_byte | low as u8);

    while value >= 128 {
        dst.push(0b1000_0000 | value as u8);

        value >>= 7;
    }

    dst.push(value as u8);
}

/// Returns whether `value` fits in the prefix of the first byte.
#[inline]
fn encode_int_one_byte(value: usize, prefix_bits: usize) -> bool {
    value < (1 << prefix_bits) - 1
}

#[cfg(test)]
#[allow(clippy::decimal_bitwise_operands)]
mod test {
    use std::cell::Cell;

    use ntex_bytes::{ByteString, Bytes};
    use ntex_http::*;

    use super::*;

    /// STATEMENT: `GET` uses its static HPACK index without populating the dynamic table.
    ///
    /// HOW:
    /// - Encode a `GET` method header with the default `Encoder`.
    /// - Assert the single byte references static index 2 and the dynamic table is empty.
    #[test]
    fn test_encode_method_get() {
        let mut encoder = Encoder::default();
        let res = encode(&mut encoder, vec![method("GET")]);
        assert_eq!(*res, [0x80 | 2]);
        assert_eq!(encoder.table.len(), 0);
    }

    /// STATEMENT: `POST` uses its static HPACK index without populating the dynamic table.
    ///
    /// HOW:
    /// - Encode a `POST` method header with the default `Encoder`.
    /// - Assert the single byte references static index 3 and the dynamic table is empty.
    #[test]
    fn test_encode_method_post() {
        let mut encoder = Encoder::default();
        let res = encode(&mut encoder, vec![method("POST")]);
        assert_eq!(*res, [0x80 | 3]);
        assert_eq!(encoder.table.len(), 0);
    }

    /// STATEMENT: `PATCH` is inserted as an indexed-name literal and subsequently encoded by
    /// dynamic index.
    ///
    /// HOW:
    /// - Encode `PATCH` and check static name index 2, its Huffman value, and one table entry.
    /// - Encode it again and assert the output is a single reference to dynamic index 62.
    #[test]
    fn test_encode_method_patch() {
        let mut encoder = Encoder::default();
        let res = encode(&mut encoder, vec![method("PATCH")]);

        assert_eq!(res[0], 0b0100_0000 | 2); // Incremental indexing w/ name pulled from table
        assert_eq!(res[1], 0x80 | 5); // header value w/ huffman coding

        assert_eq!("PATCH", huff_decode(&res[2..7]));
        assert_eq!(encoder.table.len(), 1);

        let res = encode(&mut encoder, vec![method("PATCH")]);

        assert_eq!(1 << 7 | 62, res[0]);
        assert_eq!(1, res.len());
    }

    /// STATEMENT: Repeated `:status` values outside the static table reuse distinct dynamic entries.
    ///
    /// HOW:
    /// - Encode `201` and `202` as literals and check their values.
    /// - Encode each again and check it references its own entry without growing the table.
    #[test]
    fn test_repeated_statuses_are_indexed() {
        let mut encoder = Encoder::default();
        let statuses = [StatusCode::CREATED, StatusCode::ACCEPTED];

        for status in statuses {
            let res = encode(&mut encoder, vec![Header::Status(status)]);
            assert_eq!(res[0], 0x40 | 8);
            assert_eq!(huff_decode(&res[2..]).as_ref(), status.as_str().as_bytes());
        }

        for (status, index) in statuses.into_iter().zip([63, 62]) {
            let res = encode(&mut encoder, vec![Header::Status(status)]);
            assert_eq!(*res, [0x80 | index]);
        }
        assert_eq!(encoder.table.len(), 2);
    }

    /// STATEMENT: Different values for a static header name use incrementally indexed literals.
    ///
    /// HOW:
    /// - Encode `content-language` first as `foo`, then as `bar`, with the same `Encoder`.
    /// - Check both literals use static name index 27 and the expected Huffman-encoded values.
    #[test]
    fn test_encode_indexed_name_literal_value() {
        let mut encoder = Encoder::default();
        let res = encode(&mut encoder, vec![header("content-language", "foo")]);

        assert_eq!(res[0], 0b0100_0000 | 27); // Indexed name
        assert_eq!(res[1], 0x80 | 2); // header value w/ huffman coding

        assert_eq!("foo", huff_decode(&res[2..4]));

        // Same name, new value should still use incremental
        let res = encode(&mut encoder, vec![header("content-language", "bar")]);
        assert_eq!(res[0], 0b0100_0000 | 27); // Indexed name
        assert_eq!(res[1], 0x80 | 3); // header value w/ huffman coding
        assert_eq!("bar", huff_decode(&res[2..5]));
    }

    /// STATEMENT: A repeated custom header reuses its dynamic-table entry.
    ///
    /// HOW:
    /// - Encode `foo: hello` and check its literal bytes, Huffman name/value, and one table
    ///   entry.
    /// - Encode it again and assert a single dynamic index 62 byte with no additional entry.
    #[test]
    fn test_repeated_headers_are_indexed() {
        let mut encoder = Encoder::default();
        let res = encode(&mut encoder, vec![header("foo", "hello")]);

        assert_eq!(&[0b0100_0000, 0x80 | 2], &res[0..2]);
        assert_eq!("foo", huff_decode(&res[2..4]));
        assert_eq!(0x80 | 4, res[4]);
        assert_eq!("hello", huff_decode(&res[5..]));
        assert_eq!(9, res.len());

        assert_eq!(1, encoder.table.len());

        let res = encode(&mut encoder, vec![header("foo", "hello")]);
        assert_eq!([0x80 | 62], *res);

        assert_eq!(encoder.table.len(), 1);
    }

    /// STATEMENT: A full dynamic table evicts its oldest header and preserves indexes for
    /// retained headers.
    ///
    /// HOW:
    /// - Insert 64 distinct headers, verify their literal bytes and indexed reuse, and check a
    ///   4096-byte table.
    /// - Confirm all existing headers are indexed, then insert a 65th literal without growing
    ///   the entry count.
    /// - Re-encode the 64 retained headers and verify their expected dynamic indexes.
    #[test]
    fn test_evicting_headers() {
        let mut encoder = Encoder::default();

        // Fill the table
        for i in 0..64 {
            let key = format!("x-hello-world-{i:02}");
            let res = encode(&mut encoder, vec![header(&key, &key)]);

            assert_eq!(&[0b0100_0000, 0x80 | 12], &res[0..2]);
            assert_eq!(key, huff_decode(&res[2..14]));
            assert_eq!(0x80 | 12, res[14]);
            assert_eq!(key, huff_decode(&res[15..]));
            assert_eq!(27, res.len());

            // Make sure the header can be found...
            let res = encode(&mut encoder, vec![header(&key, &key)]);

            // Only check that it is found
            assert_eq!(0x80, res[0] & 0x80);
        }

        assert_eq!(4096, encoder.table.size());
        assert_eq!(64, encoder.table.len());

        // Find existing headers
        for i in 0..64 {
            let key = format!("x-hello-world-{i:02}");
            let res = encode(&mut encoder, vec![header(&key, &key)]);
            assert_eq!(0x80, res[0] & 0x80);
        }

        // Insert a new header
        let key = "x-hello-world-64";
        let res = encode(&mut encoder, vec![header(key, key)]);

        assert_eq!(&[0b0100_0000, 0x80 | 12], &res[0..2]);
        assert_eq!(key, huff_decode(&res[2..14]));
        assert_eq!(0x80 | 12, res[14]);
        assert_eq!(key, huff_decode(&res[15..]));
        assert_eq!(27, res.len());

        assert_eq!(64, encoder.table.len());

        // Now try encoding entries that should exist in the table
        for i in 1..65 {
            let key = format!("x-hello-world-{i:02}");
            let res = encode(&mut encoder, vec![header(&key, &key)]);
            assert_eq!(0x80 | (61 + (65 - i)), res[0]);
        }
    }

    /// STATEMENT: A large custom header is encoded without indexing and leaves the dynamic
    /// table empty.
    ///
    /// HOW:
    /// - Encode a long name/value pair with `Encoder::new(128, 0)`.
    /// - Check the non-indexed literal prefix and zero dynamic-table entry count and byte size.
    #[test]
    fn test_large_headers_are_not_indexed() {
        let mut encoder = Encoder::new(128, 0);
        let key = "hello-world-hello-world-HELLO-zzz";

        let res = encode(&mut encoder, vec![header(key, key)]);

        assert_eq!(&[0, 0x80 | 25], &res[..2]);

        assert_eq!(0, encoder.table.len());
        assert_eq!(0, encoder.table.size());
    }

    /// STATEMENT: A large value for a name already in the dynamic table is encoded without
    /// indexing and leaves the table unchanged.
    ///
    /// HOW:
    /// - Insert a short `my-hdr` field with `Encoder::new(128, 0)`.
    /// - Encode a `my-hdr` value larger than three quarters of the table size.
    /// - Check the literal-name, non-indexed prefix and the unchanged entry count and byte
    ///   size.
    #[test]
    fn test_large_value_for_indexed_name_is_not_indexed() {
        let mut encoder = Encoder::new(128, 0);
        encode(&mut encoder, vec![header("my-hdr", "a")]);
        assert_eq!(1, encoder.table.len());
        let size = encoder.table.size();

        let value = "v".repeat(80);
        let res = encode(&mut encoder, vec![header("my-hdr", &value)]);

        assert_eq!(0, res[0]);
        assert_eq!(1, encoder.table.len());
        assert_eq!(size, encoder.table.size());
    }

    /// STATEMENT: Sensitive header values use the never-indexed representation for every name
    /// source.
    ///
    /// HOW:
    /// - Mark `12345` sensitive and encode it with a new `my-password` name and static
    ///   `authorization` name.
    /// - Insert a non-sensitive `my-password` field, then encode the sensitive value using its
    ///   dynamic name.
    /// - Check never-indexed prefixes, name indexes or literal name, and the decoded Huffman
    ///   value.
    #[test]
    fn test_sensitive_headers_are_never_indexed() {
        use ntex_http::HeaderValue;

        let name = "my-password".parse().unwrap();
        let mut value = HeaderValue::from_bytes(b"12345").unwrap();
        value.set_sensitive(true);

        let header = Header::Field {
            name: Some(name),
            value,
        };

        // Now, try to encode the sensitive header

        let mut encoder = Encoder::default();
        let res = encode(&mut encoder, vec![header]);

        assert_eq!(&[0b10000, 0x80 | 8], &res[..2]);
        assert_eq!("my-password", huff_decode(&res[2..10]));
        assert_eq!(0x80 | 4, res[10]);
        assert_eq!("12345", huff_decode(&res[11..]));

        // Now, try to encode a sensitive header w/ a name in the static table
        let name = "authorization".parse().unwrap();
        let mut value = HeaderValue::from_bytes(b"12345").unwrap();
        value.set_sensitive(true);

        let header = Header::Field {
            name: Some(name),
            value,
        };

        let mut encoder = Encoder::default();
        let res = encode(&mut encoder, vec![header]);

        assert_eq!(&[0b11111, 8], &res[..2]);
        assert_eq!(0x80 | 4, res[2]);
        assert_eq!("12345", huff_decode(&res[3..]));

        // Using the name component of a previously indexed header (without
        // sensitive flag set)

        let _ = encode(&mut encoder, vec![self::header("my-password", "not-so-secret")]);

        let name = "my-password".parse().unwrap();
        let mut value = HeaderValue::from_bytes(b"12345").unwrap();
        value.set_sensitive(true);

        let header = Header::Field {
            name: Some(name),
            value,
        };
        let res = encode(&mut encoder, vec![header]);

        assert_eq!(&[0b11111, 47], &res[..2]);
        assert_eq!(0x80 | 4, res[2]);
        assert_eq!("12345", huff_decode(&res[3..]));
    }

    /// STATEMENT: `content-length` values use a non-indexed literal with the static name index.
    ///
    /// HOW:
    /// - Encode `content-length: 1234` with the default `Encoder`.
    /// - Check the literal prefix and Huffman length, decode `1234`, and assert six output
    ///   bytes.
    #[test]
    fn test_content_length_value_not_indexed() {
        let mut encoder = Encoder::default();
        let res = encode(&mut encoder, vec![header("content-length", "1234")]);

        assert_eq!(&[15, 13, 0x80 | 3], &res[0..3]);
        assert_eq!("1234", huff_decode(&res[3..]));
        assert_eq!(6, res.len());
    }

    /// STATEMENT: Distinct values sharing a header name can be indexed and retrieved
    /// independently.
    ///
    /// HOW:
    /// - Encode `hello: one`, then verify `hello: two` reuses the dynamic name in a new
    ///   literal.
    /// - Encode both fields again and check dynamic indexes 63 and 62 respectively.
    #[test]
    fn test_encoding_headers_with_same_name() {
        let mut encoder = Encoder::default();
        let name = "hello";

        // Encode first one
        let _ = encode(&mut encoder, vec![header(name, "one")]);

        // Encode second one
        let res = encode(&mut encoder, vec![header(name, "two")]);
        assert_eq!(&[0x40 | 62, 0x80 | 3], &res[0..2]);
        assert_eq!("two", huff_decode(&res[2..]));
        assert_eq!(5, res.len());

        // Encode the first one again
        let res = encode(&mut encoder, vec![header(name, "one")]);
        assert_eq!(&[0x80 | 63], &res[..]);

        // Now the second one
        let res = encode(&mut encoder, vec![header(name, "two")]);
        assert_eq!(&[0x80 | 62], &res[..]);
    }

    /// STATEMENT: A literal may reference a dynamic name while inserting it evicts the
    /// referenced entry.
    ///
    /// HOW:
    /// - Fill a two-entry, 76-byte table with `foo: bar` and `bar: foo`.
    /// - Insert `foo: baz`, checking its reference to name index 63 and the unchanged entry
    ///   count.
    /// - Encode `foo: baz` again and check dynamic index 62 and two retained entries.
    #[test]
    fn test_evicting_headers_when_multiple_of_same_name_are_in_table() {
        // The encoder only has space for 2 headers
        let mut encoder = Encoder::new(76, 0);

        let _ = encode(&mut encoder, vec![header("foo", "bar")]);
        assert_eq!(1, encoder.table.len());

        let _ = encode(&mut encoder, vec![header("bar", "foo")]);
        assert_eq!(2, encoder.table.len());

        // This will evict the first header, while still referencing the header
        // name
        let res = encode(&mut encoder, vec![header("foo", "baz")]);
        assert_eq!(&[0x40 | 63, 0, 0x80 | 3], &res[..3]);
        assert_eq!(2, encoder.table.len());

        // Try adding the same header again
        let res = encode(&mut encoder, vec![header("foo", "baz")]);
        assert_eq!(&[0x80 | 62], &res[..]);
        assert_eq!(2, encoder.table.len());
    }

    /// STATEMENT: A header whose value keeps changing references its newest entry and still
    /// finds retained older values after the oldest ones are evicted.
    ///
    /// HOW:
    /// - Encode ten values of `x-d` into a table that holds three of them.
    /// - Check every new value after the first is inserted with the newest entry's name, index
    ///   62, and that the table keeps three entries.
    /// - Encode the three retained values and check indexes 62, 63 and 64, then an evicted
    ///   value and check it is inserted again with name index 62.
    #[test]
    fn test_rotating_value_uses_newest_entry() {
        // 32 + "x-d" + "vN" = 37 bytes per entry
        let mut encoder = Encoder::new(3 * 37, 0);

        let res = encode(&mut encoder, vec![header("x-d", "v0")]);
        assert_eq!(0x40, res[0]);

        for i in 1..10 {
            let res = encode(&mut encoder, vec![header("x-d", &format!("v{i}"))]);
            assert_eq!(0x40 | 62, res[0], "value {i}");
            assert_eq!(encoder.table.len(), (i + 1).min(3));
        }

        for (value, idx) in [("v9", 62), ("v8", 63), ("v7", 64)] {
            let res = encode(&mut encoder, vec![header("x-d", value)]);
            assert_eq!(&[0x80 | idx], &res[..], "{value}");
        }

        let res = encode(&mut encoder, vec![header("x-d", "v6")]);
        assert_eq!(0x40 | 62, res[0]);
        assert_eq!(3, encoder.table.len());

        let res = encode(&mut encoder, vec![header("x-d", "v6")]);
        assert_eq!(&[0x80 | 62], &res[..]);
    }

    /// STATEMENT: A zero-capacity dynamic table still permits static indexes and non-indexed
    /// literals.
    ///
    /// HOW:
    /// - Encode `GET` by static index and check that the table remains empty.
    /// - Encode `foo: bar` without indexing and check its Huffman name/value and empty table.
    /// - Encode `transfer-encoding: chunked` using its static name and verify the Huffman
    ///   value.
    #[test]
    fn test_max_size_zero() {
        // Static table only
        let mut encoder = Encoder::new(0, 0);
        let res = encode(&mut encoder, vec![method("GET")]);
        assert_eq!(*res, [0x80 | 2]);
        assert_eq!(encoder.table.len(), 0);

        let res = encode(&mut encoder, vec![header("foo", "bar")]);
        assert_eq!(&[0, 0x80 | 2], &res[..2]);
        assert_eq!("foo", huff_decode(&res[2..4]));
        assert_eq!(0x80 | 3, res[4]);
        assert_eq!("bar", huff_decode(&res[5..8]));
        assert_eq!(0, encoder.table.len());

        // Encode a custom value
        let res = encode(&mut encoder, vec![header("transfer-encoding", "chunked")]);
        assert_eq!(&[15, 42, 0x80 | 6], &res[..3]);
        assert_eq!("chunked", huff_decode(&res[3..]));
    }

    /// STATEMENT: Pending table-size updates retain the required minimum and final sizes.
    ///
    /// HOW:
    /// - Check the default capacity and that setting the same size queues no update.
    /// - Queue a shrink to zero followed by growth, checking `SizeUpdate::One` and
    ///   `SizeUpdate::Two`.
    /// - Apply growth and successive shrinks and verify the minimum and final queued sizes each
    ///   time.
    #[test]
    fn test_update_max_size_combos() {
        let mut encoder = Encoder::default();
        assert!(encoder.size_update.is_none());
        assert_eq!(4096, encoder.table.max_size());

        encoder.update_max_size(4096); // Default size
        assert!(encoder.size_update.is_none());

        encoder.update_max_size(0);
        assert_eq!(Some(SizeUpdate::One(0)), encoder.size_update);

        encoder.update_max_size(100);
        assert_eq!(Some(SizeUpdate::Two(0, 100)), encoder.size_update);

        let mut encoder = Encoder::default();
        encoder.update_max_size(8000);
        assert_eq!(Some(SizeUpdate::One(8000)), encoder.size_update);

        encoder.update_max_size(100);
        assert_eq!(Some(SizeUpdate::One(100)), encoder.size_update);

        encoder.update_max_size(8000);
        assert_eq!(Some(SizeUpdate::Two(100, 8000)), encoder.size_update);

        encoder.update_max_size(4000);
        assert_eq!(Some(SizeUpdate::Two(100, 4000)), encoder.size_update);

        encoder.update_max_size(50);
        assert_eq!(Some(SizeUpdate::One(50)), encoder.size_update);
    }

    /// STATEMENT: Table-size changes are emitted and applied when the next header block is
    /// encoded.
    ///
    /// HOW:
    /// - Insert `foo: bar`, request a one-byte table, and confirm the entry persists until
    ///   encoding `GET`.
    /// - Check the size-update prefix, ensuing eviction, and non-indexed re-encoding of the
    ///   custom field.
    /// - Resize to 100 and then zero, verifying update bytes and indexed versus non-indexed
    ///   literal prefixes.
    #[test]
    fn test_resizing_table() {
        let mut encoder = Encoder::default();

        // Add a header
        let _ = encode(&mut encoder, vec![header("foo", "bar")]);

        encoder.update_max_size(1);
        assert_eq!(1, encoder.table.len());

        let res = encode(&mut encoder, vec![method("GET")]);
        assert_eq!(&[32 | 1, 0x80 | 2], &res[..]);
        assert_eq!(0, encoder.table.len());

        let res = encode(&mut encoder, vec![header("foo", "bar")]);
        assert_eq!(0, res[0]);

        encoder.update_max_size(100);
        let res = encode(&mut encoder, vec![header("foo", "bar")]);
        assert_eq!(&[32 | 31, 69, 64], &res[..3]);

        encoder.update_max_size(0);
        let res = encode(&mut encoder, vec![header("foo", "bar")]);
        assert_eq!(&[32, 0], &res[..2]);
    }

    /// STATEMENT: Shrinking the table without exceeding the new capacity preserves indexed
    /// headers.
    ///
    /// HOW:
    /// - Insert `foo: bar`, reduce the maximum size to 100, and check one entry remains.
    /// - Encode the field again and assert the size update is followed by dynamic index 62.
    #[test]
    fn test_decreasing_table_size_without_eviction() {
        let mut encoder = Encoder::default();

        // Add a header
        let _ = encode(&mut encoder, vec![header("foo", "bar")]);

        encoder.update_max_size(100);
        assert_eq!(1, encoder.table.len());

        let res = encode(&mut encoder, vec![header("foo", "bar")]);
        assert_eq!(&[32 | 31, 69, 0x80 | 62], &res[..]);
    }

    /// STATEMENT: A nameless field reuses the previous header name without indexing its new
    /// value.
    ///
    /// HOW:
    /// - Encode `hello: world` followed by a field with no name and value `zomg`.
    /// - Check the first indexed literal and its Huffman name/value.
    /// - Check the second non-indexed literal references dynamic name index 62 and decodes to
    ///   `zomg`.
    #[test]
    fn test_nameless_header() {
        let mut encoder = Encoder::default();

        let res = encode(
            &mut encoder,
            vec![
                Header::Field {
                    name: Some("hello".parse().unwrap()),
                    value: HeaderValue::from_bytes(b"world").unwrap(),
                },
                Header::Field {
                    name: None,
                    value: HeaderValue::from_bytes(b"zomg").unwrap(),
                },
            ],
        );

        assert_eq!(&[0x40, 0x80 | 4], &res[0..2]);
        assert_eq!("hello", huff_decode(&res[2..6]));
        assert_eq!(0x80 | 4, res[6]);
        assert_eq!("world", huff_decode(&res[7..11]));

        // Next is not indexed
        assert_eq!(&[15, 47, 0x80 | 3], &res[11..14]);
        assert_eq!("zomg", huff_decode(&res[14..]));
    }

    /// STATEMENT: Large dynamic-table size updates use the expected multibyte HPACK integer
    /// encoding.
    ///
    /// HOW:
    /// - Request a maximum size of 1,912,930,560 and assert the pending `SizeUpdate::One`.
    /// - Encode size updates and compare all six output bytes with the expected representation.
    #[test]
    fn test_large_size_update() {
        let mut encoder = Encoder::default();

        encoder.update_max_size(1_912_930_560);
        assert_eq!(Some(SizeUpdate::One(1_912_930_560)), encoder.size_update);

        let mut dst = BytesMut::with_capacity(6);
        encoder.encode_size_updates(&mut dst.spare_writer(0));
        assert_eq!([63, 225, 129, 148, 144, 7], &dst[..]);
    }

    /// STATEMENT: Borrowed encoding produces the same block and table state as owned encoding.
    ///
    /// HOW:
    /// - Encode the same pseudo-headers and fields twice, once through `Encoder::encode` and
    ///   once through `encode_size_updates` plus `encode_ref`, after the same size update.
    /// - Repeat on the same encoders so the second block uses dynamic-table indexes.
    /// - Compare the encoded bytes of both rounds and the final table sizes.
    #[test]
    fn test_encode_ref_matches_owned_encode() {
        let status = StatusCode::NOT_FOUND;
        let scheme = ByteString::from_static("https");
        let authority = ByteString::from_static("example.com");
        let path = ByteString::from_static("/index.html");
        let name = HeaderName::from_static("x-custom");
        let value = HeaderValue::from_static("abc");
        let auth = header::AUTHORIZATION;
        let secret = HeaderValue::from_static("token");

        let mut owned = Encoder::default();
        let mut borrowed = Encoder::default();
        owned.update_max_size(1024);
        borrowed.update_max_size(1024);

        for round in 0..2 {
            let hdrs = vec![
                method("GET"),
                Header::Scheme(scheme.clone()),
                Header::Authority(authority.clone()),
                Header::Path(path.clone()),
                Header::Status(status),
                Header::Field {
                    name: Some(name.clone()),
                    value: value.clone(),
                },
                Header::Field {
                    name: Some(auth.clone()),
                    value: secret.clone(),
                },
            ];
            let expected = encode(&mut owned, hdrs);

            let mut dst = BytesMut::new();
            {
                let mut w = dst.spare_writer(0);
                borrowed.encode_size_updates(&mut w);
                borrowed.encode_ref(HeaderRef::Method(&Method::GET), &mut w);
                borrowed.encode_ref(HeaderRef::Scheme(&scheme), &mut w);
                borrowed.encode_ref(HeaderRef::Authority(&authority), &mut w);
                borrowed.encode_ref(HeaderRef::Path(&path), &mut w);
                borrowed.encode_ref(HeaderRef::Status(&status), &mut w);
                borrowed.encode_ref(
                    HeaderRef::Field {
                        name: &name,
                        value: &value,
                    },
                    &mut w,
                );
                borrowed.encode_ref(
                    HeaderRef::Field {
                        name: &auth,
                        value: &secret,
                    },
                    &mut w,
                );
            }

            assert_eq!(expected, dst, "round={round}");
        }
        assert_eq!(owned.table.size(), borrowed.table.size());
    }

    /// STATEMENT: A nameless value after a non-indexed header reuses that header's literal
    /// name.
    ///
    /// HOW:
    /// - Use a 64-byte table, encode a field whose entry does not fit, then a nameless value.
    /// - Decode the block and check both fields carry the first name with their own values.
    /// - Check that nothing was inserted into the encoder table.
    #[test]
    fn test_nameless_header_after_not_indexed() {
        let mut encoder = Encoder::default();
        encoder.update_max_size(64);
        let long = "v".repeat(64);

        let mut res = encode(
            &mut encoder,
            vec![
                header("x-big", &long),
                Header::Field {
                    name: None,
                    value: HeaderValue::from_static("small"),
                },
            ],
        )
        .freeze();
        assert_eq!(encoder.table.size(), 0);

        let mut decoder = crate::hpack::Decoder::new(64);
        let mut out = vec![];
        decoder.decode(&mut res, |h| out.push(h)).unwrap();

        let fields: Vec<_> = out
            .iter()
            .map(|h| match h {
                Header::Field { name, value } => (name.as_str(), value.to_str().unwrap()),
                _ => panic!("unexpected header {h:?}"),
            })
            .collect();
        assert_eq!(fields, vec![("x-big", long.as_str()), ("x-big", "small")]);
    }

    /// STATEMENT: Field values are encoded without leading and trailing SP and HTAB, and the
    /// dynamic table holds the trimmed values, so it stays in sync with the peer's table.
    ///
    /// HOW:
    /// - Encode `x: " \ta\t "`, a nameless `" c "`, `y: "  "`, a sensitive `z: "s "` and a
    ///   nameless `" b"`, so both nameless values follow an indexed and a literal name. Decode
    ///   the block with a `Decoder` and check the values are `a`, `c`, empty, `s` and `b`.
    /// - Check the table size is that of `x: a` and `y: ""`, so the sensitive value is still not
    ///   indexed.
    /// - Encode `x: "a"` and `x: "a "`, check both are the dynamic index of `x: a` and decode
    ///   to `a`.
    #[test]
    fn test_values_are_trimmed() {
        let field = |name, value| (HeaderName::from_static(name), HeaderValue::from_static(value));
        let mut decoder = crate::hpack::Decoder::new(4096);
        let mut decode = |mut src: Bytes| {
            let mut out = vec![];
            decoder
                .decode(&mut src, |h| match h {
                    Header::Field { name, value } => out.push((name, value)),
                    _ => panic!("unexpected header {h:?}"),
                })
                .unwrap();
            out
        };

        let mut encoder = Encoder::default();
        let mut sensitive = HeaderValue::from_static("s ");
        sensitive.set_sensitive(true);
        let res = encode(
            &mut encoder,
            vec![
                header("x", " \ta\t "),
                Header::Field {
                    name: None,
                    value: HeaderValue::from_static(" c "),
                },
                header("y", "  "),
                Header::Field {
                    name: Some(HeaderName::from_static("z")),
                    value: sensitive,
                },
                Header::Field {
                    name: None,
                    value: HeaderValue::from_static(" b"),
                },
            ],
        );
        assert_eq!(
            decode(res.freeze()),
            vec![
                field("x", "a"),
                field("x", "c"),
                field("y", ""),
                field("z", "s"),
                field("z", "b")
            ]
        );
        assert_eq!(encoder.table.size(), (32 + 2) + (32 + 1));

        for value in ["a", "a "] {
            let res = encode(&mut encoder, vec![header("x", value)]);
            assert_eq!(*res, [0x80 | 63]);
            assert_eq!(decode(res.freeze()), vec![field("x", "a")]);
        }
    }

    /// STATEMENT: The block of a shared map is copied while the dynamic table is unchanged, and
    /// encoded again after an insertion or a size update.
    ///
    /// HOW:
    /// - Encode a `:status 200` and `content-type: application/grpc` block from one `Rc`, the
    ///   first encoding inserts the field and is not cached, the second is cached.
    /// - Check the third copy matches the cached bytes without calling the encode closure.
    /// - Insert another header, check the block is encoded again with `content-type` moved to
    ///   index 63, then copied.
    /// - Queue a size update, check the block is encoded again after the update, then copied.
    #[test]
    fn test_shared_block_reused_until_table_changes() {
        let mut encoder = Encoder::default();
        let calls = Cell::new(0);
        let grpc = Rc::new(header_map(&[("content-type", "application/grpc")]));
        let ok = Some(StatusCode::OK);

        shared(&mut encoder, &grpc, ok, &calls);
        assert_eq!(*shared(&mut encoder, &grpc, ok, &calls), [0x80 | 8, 0x80 | 62]);
        assert_eq!(calls.get(), 2);
        assert_eq!(*shared(&mut encoder, &grpc, ok, &calls), [0x80 | 8, 0x80 | 62]);
        assert_eq!(calls.get(), 2);

        encode(&mut encoder, vec![header("foo", "bar")]);
        assert_eq!(*shared(&mut encoder, &grpc, ok, &calls), [0x80 | 8, 0x80 | 63]);
        assert_eq!(calls.get(), 3);
        assert_eq!(*shared(&mut encoder, &grpc, ok, &calls), [0x80 | 8, 0x80 | 63]);
        assert_eq!(calls.get(), 3);

        encoder.update_max_size(2048);
        let res = shared(&mut encoder, &grpc, ok, &calls);
        assert_eq!(res[0] & 0b1110_0000, 0b0010_0000, "size update");
        assert!(res.ends_with(&[0x80 | 8, 0x80 | 63]) && res.len() > 2);
        assert_eq!(calls.get(), 4);
        assert_eq!(*shared(&mut encoder, &grpc, ok, &calls), [0x80 | 8, 0x80 | 63]);
        assert_eq!(calls.get(), 4);
    }

    /// STATEMENT: Cached blocks are keyed by the `Rc` and the status, two are kept and a hit
    /// protects a block from replacement.
    ///
    /// HOW:
    /// - Cache the `grpc-status: 0` block of map `a`, then encode an equal map `b` from another
    ///   `Rc` and check it is encoded, not copied.
    /// - Hit `a`, encode `a` with `:status 200` and check it replaces `b`, not `a`.
    /// - Check `a` without status and with `:status 200` are copied, and `b` is encoded again.
    #[test]
    fn test_shared_block_key() {
        let mut encoder = Encoder::default();
        let calls = Cell::new(0);
        let a = Rc::new(header_map(&[("grpc-status", "0")]));
        let b = Rc::new((*a).clone());
        let ok = Some(StatusCode::OK);

        shared(&mut encoder, &a, None, &calls);
        shared(&mut encoder, &a, None, &calls);
        assert_eq!(calls.get(), 2);
        shared(&mut encoder, &b, None, &calls);
        assert_eq!(calls.get(), 3);

        shared(&mut encoder, &a, None, &calls);
        assert_eq!(calls.get(), 3);
        shared(&mut encoder, &a, ok, &calls);
        assert_eq!(calls.get(), 4);

        assert_eq!(*shared(&mut encoder, &a, None, &calls), [0x80 | 62]);
        assert_eq!(*shared(&mut encoder, &a, ok, &calls), [0x80 | 8, 0x80 | 62]);
        assert_eq!(calls.get(), 4);
        assert_eq!(*shared(&mut encoder, &b, None, &calls), [0x80 | 62]);
        assert_eq!(calls.get(), 5);
    }

    /// STATEMENT: A block larger than `CACHED_BLOCK_MAX` is encoded every time.
    ///
    /// HOW:
    /// - Encode a map with a sensitive 64-byte value, it is never indexed so the table does not
    ///   change.
    /// - Check the block exceeds `CACHED_BLOCK_MAX` and each of three encodings calls the encode
    ///   closure with the same output.
    #[test]
    fn test_large_shared_block_is_not_cached() {
        let mut encoder = Encoder::default();
        let calls = Cell::new(0);
        let mut value = HeaderValue::from_str(&"s".repeat(64)).unwrap();
        value.set_sensitive(true);
        let mut map = HeaderMap::new();
        map.insert(HeaderName::from_static("x-token"), value);
        let map = Rc::new(map);

        let first = shared(&mut encoder, &map, None, &calls);
        assert!(first.len() > CACHED_BLOCK_MAX);
        for n in 2..=3 {
            assert_eq!(shared(&mut encoder, &map, None, &calls), first);
            assert_eq!(calls.get(), n);
        }
    }

    /// STATEMENT: `encode_str` handles empty strings, the `SHORT_STR_MAX` worst-case Huffman
    /// expansion, and multi-byte length prefixes at and above 127 encoded bytes.
    ///
    /// HOW:
    /// - Encode an empty slice, 33 worst-case 30-bit bytes (124-byte output), 34 bytes with
    ///   exact 127-byte output, 34 worst-case bytes (128-byte output), 34 ASCII bytes
    ///   (single-byte length on the long path), and 300 ASCII bytes.
    /// - Check each encoded length prefix (one-byte vs two-byte varint) and verify
    ///   `huffman::decode` recovers every original payload byte for byte.
    #[test]
    fn test_encode_str_huffman_boundaries() {
        let mut exact_127 = vec![0x0au8; 33];
        exact_127.push(0x09); // 33 * 30 + 24 = 1014 bits -> 127 bytes

        let cases: &[(&[u8], &[u8])] = &[
            (b"", &[0x00]),
            (&[0x0au8; 33], &[0x80 | 124]),
            (&exact_127, &[0xff, 0x00]),
            (&[0x0au8; 34], &[0xff, 0x01]),
            (&[b'a'; 34], &[0x80 | 22]),
            (&[b'a'; 300], &[0xff, 188 - 127]),
        ];

        for (input, expected_prefix) in cases {
            let mut dst = BytesMut::new();
            encode_str(input, &mut dst.spare_writer(0));
            assert_eq!(
                &dst[..expected_prefix.len()],
                *expected_prefix,
                "len={}",
                input.len()
            );
            if input.is_empty() {
                assert_eq!(dst.len(), 1);
            } else {
                let decoded = huff_decode(&dst[expected_prefix.len()..]);
                assert_eq!(&decoded[..], *input, "len={}", input.len());
            }
        }
    }

    /// Encodes a shared block like `encode_block`, counting encodings in `calls`.
    fn shared(
        e: &mut Encoder,
        fields: &Rc<HeaderMap>,
        status: Option<StatusCode>,
        calls: &Cell<usize>,
    ) -> BytesMut {
        let mut dst = BytesMut::with_capacity(1024);
        e.encode_size_updates(&mut dst.spare_writer(0));
        e.encode_shared(fields, status, &mut dst, |e, dst| {
            calls.set(calls.get() + 1);
            if let Some(ref status) = status {
                e.encode_ref(HeaderRef::Status(status), dst);
            }
            for (name, value) in &**fields {
                e.encode_ref(HeaderRef::Field { name, value }, dst);
            }
        });
        dst
    }

    fn header_map(fields: &[(&str, &str)]) -> HeaderMap {
        let mut map = HeaderMap::new();
        for (name, value) in fields {
            map.append(
                HeaderName::from_bytes(name.as_bytes()).unwrap(),
                HeaderValue::from_str(value).unwrap(),
            );
        }
        map
    }

    /// STATEMENT: Every `:status` in the static table is encoded as its static index and
    /// decodes back to the same status.
    ///
    /// HOW:
    /// - Encode statuses 200, 204, 206, 304, 400, 404 and 500 with the default `Encoder`.
    /// - Check each is the single byte for static index 8 to 14 and the dynamic table stays
    ///   empty.
    /// - Decode each block with a `Decoder` and check it gives the original status.
    #[test]
    fn test_static_statuses_round_trip() {
        let mut encoder = Encoder::default();
        let mut decoder = crate::hpack::Decoder::default();
        let statuses = [200, 204, 206, 304, 400, 404, 500];

        for (index, code) in (8..).zip(statuses) {
            let status = StatusCode::from_u16(code).unwrap();
            let res = encode(&mut encoder, vec![Header::Status(status)]);
            assert_eq!(*res, [0x80 | index], "{code}");
            assert_eq!(encoder.table.len(), 0);

            let mut out = vec![];
            decoder.decode(&mut res.freeze(), |h| out.push(h)).unwrap();
            assert_eq!(out, [Header::Status(status)], "{code}");
        }
    }

    /// STATEMENT: `encode` panics when the first header has no name to repeat.
    ///
    /// HOW:
    /// - Encode a block whose only header is a `Header::Field` with a `None` name.
    /// - Expect a panic with the missing previous index message.
    #[test]
    #[should_panic(expected = "encoding header without name, but no previous index to use for name")]
    fn test_nameless_first_header_panics() {
        let header = Header::Field {
            name: None,
            value: HeaderValue::from_static("a"),
        };
        encode(&mut Encoder::default(), vec![header]);
    }

    fn encode(e: &mut Encoder, hdrs: Vec<Header<Option<HeaderName>>>) -> BytesMut {
        let mut dst = BytesMut::with_capacity(1024);
        e.encode(hdrs, &mut dst);
        dst
    }

    fn method(s: &str) -> Header<Option<HeaderName>> {
        Header::Method(Method::from_bytes(s.as_bytes()).unwrap())
    }

    fn header(name: &str, val: &str) -> Header<Option<HeaderName>> {
        let name = HeaderName::from_bytes(name.as_bytes()).unwrap();
        let value = HeaderValue::from_bytes(val.as_bytes()).unwrap();

        Header::Field {
            name: Some(name),
            value,
        }
    }

    fn huff_decode(src: &[u8]) -> Bytes {
        let mut buf = BytesMut::new();
        huffman::decode(src, &mut buf).unwrap()
    }
}
