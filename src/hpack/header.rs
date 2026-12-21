use ntex_bytes::{ByteString, Bytes};
use ntex_http::{HeaderName, HeaderValue, Method, StatusCode};

use super::{DecoderError, NeedMore};

/// Header field represented for HPACK encoding or decoding.
///
/// `T` is the type of a regular field name. The encoder takes `Header<Option<HeaderName>>`,
/// where a `None` name repeats the name of the previous header.
#[derive(Debug, Clone, Eq, PartialEq)]
pub enum Header<T = HeaderName> {
    /// Regular header field.
    Field {
        /// Header name.
        name: T,
        /// Header value.
        value: HeaderValue,
    },
    /// `:authority` pseudo-header.
    Authority(ByteString),
    /// `:method` pseudo-header.
    Method(Method),
    /// `:scheme` pseudo-header.
    Scheme(ByteString),
    /// `:path` pseudo-header.
    Path(ByteString),
    /// `:protocol` pseudo-header.
    Protocol(ByteString),
    /// `:status` pseudo-header.
    Status(StatusCode),
}

/// Header or pseudo-header name.
#[derive(Debug, Clone, Eq, PartialEq, Hash)]
pub enum Name<'a> {
    /// Regular header name.
    Field(&'a HeaderName),
    /// `:authority`.
    Authority,
    /// `:method`.
    Method,
    /// `:scheme`.
    Scheme,
    /// `:path`.
    Path,
    /// `:protocol`.
    Protocol,
    /// `:status`.
    Status,
}

/// Returns the size of a regular field entry (RFC 7541 §4.1).
// Called for every decoded header; LLVM does not inline it with `#[inline]`
#[allow(clippy::inline_always)]
#[inline(always)]
pub(super) fn len(name: &HeaderName, value: &HeaderValue) -> usize {
    // `as_shared().len()` avoids building a slice, which costs a second vtable call
    // for external storage
    32 + name.as_str().len() + value.as_shared().len()
}

impl Header<Option<HeaderName>> {
    /// Converts into a header with a name.
    ///
    /// Returns the value as the error if the name is `None`.
    pub fn reify(self) -> Result<Header, HeaderValue> {
        Ok(match self {
            Header::Field { name: Some(n), value } => Header::Field { name: n, value },
            Header::Field { name: None, value } => return Err(value),
            Header::Authority(v) => Header::Authority(v),
            Header::Method(v) => Header::Method(v),
            Header::Scheme(v) => Header::Scheme(v),
            Header::Path(v) => Header::Path(v),
            Header::Protocol(v) => Header::Protocol(v),
            Header::Status(v) => Header::Status(v),
        })
    }
}

impl Header {
    /// Compacts the header data so it does not retain a larger source buffer.
    pub(super) fn detach(self) -> Header {
        match self {
            Header::Field { name, value } => {
                let mut bytes = value.as_shared().clone();
                bytes.trimdown();
                if bytes.as_ptr() == value.as_bytes().as_ptr() {
                    Header::Field { name, value }
                } else {
                    let sensitive = value.is_sensitive();
                    // The value is already valid, so the conversion cannot fail
                    let mut value = HeaderValue::from_shared(bytes).unwrap_or(value);
                    value.set_sensitive(sensitive);
                    Header::Field { name, value }
                }
            }
            Header::Authority(mut v) => {
                v.trimdown();
                Header::Authority(v)
            }
            Header::Scheme(mut v) => {
                v.trimdown();
                Header::Scheme(v)
            }
            Header::Path(mut v) => {
                v.trimdown();
                Header::Path(v)
            }
            Header::Protocol(mut v) => {
                v.trimdown();
                Header::Protocol(v)
            }
            h @ (Header::Method(_) | Header::Status(_)) => h,
        }
    }

    /// Parses a header from a name and a value.
    ///
    /// A name starting with `:` must be a known pseudo-header; other names must be
    /// lowercase.
    pub fn new(name: &Bytes, value: Bytes) -> Result<Header, DecoderError> {
        Header::decode(name, value, &mut false)
    }

    /// Parses a header from a name and a value.
    ///
    /// Sets `invalid` if a `:authority`, `:scheme`, `:path` or `:protocol` value has a
    /// control character, space or DEL.
    pub(crate) fn decode(name: &Bytes, value: Bytes, invalid: &mut bool) -> Result<Header, DecoderError> {
        if name.is_empty() {
            return Err(DecoderError::NeedMore(NeedMore::UnexpectedEndOfStream));
        }
        if name[0] == b':' {
            match &name[1..] {
                b"authority" => Ok(Header::Authority(pseudo_value(value, invalid)?)),
                b"method" => Ok(Header::Method(Method::from_bytes(&value)?)),
                b"scheme" => Ok(Header::Scheme(pseudo_value(value, invalid)?)),
                b"path" => Ok(Header::Path(pseudo_value(value, invalid)?)),
                b"protocol" => Ok(Header::Protocol(pseudo_value(value, invalid)?)),
                b"status" => Ok(Header::Status(StatusCode::from_bytes(&value)?)),
                _ => Err(DecoderError::InvalidPseudoheader),
            }
        } else {
            // HTTP/2 requires lower case header names
            let name = HeaderName::from_lowercase(name)?;
            let value = HeaderValue::from_shared(value)?;

            Ok(Header::Field { name, value })
        }
    }

    /// Returns whether a `:authority`, `:scheme`, `:path` or `:protocol` value has
    /// a control character, space or DEL. A block with such a value is malformed.
    #[inline]
    pub(crate) fn has_invalid_value(&self) -> bool {
        match self {
            Header::Authority(v) | Header::Scheme(v) | Header::Path(v) | Header::Protocol(v) => {
                !is_valid_pseudo_value(v.as_bytes())
            }
            Header::Field { .. } | Header::Method(_) | Header::Status(_) => false,
        }
    }

    /// Returns the size of this header as a dynamic table entry.
    ///
    /// The size is the length of the name and the value plus 32 (RFC 7541 §4.1).
    // Called for every decoded header; LLVM does not inline it with `#[inline]`
    #[inline(always)]
    #[allow(clippy::len_without_is_empty, clippy::inline_always)]
    pub fn len(&self) -> usize {
        match self {
            Header::Field { name, value } => len(name, value),
            Header::Authority(v) => 32 + 10 + v.as_bytes().len(),
            Header::Method(v) => 32 + 7 + v.as_str().len(),
            Header::Scheme(v) => 32 + 7 + v.as_bytes().len(),
            Header::Path(v) => 32 + 5 + v.as_bytes().len(),
            Header::Protocol(v) => 32 + 9 + v.as_bytes().len(),
            Header::Status(_) => 32 + 7 + 3,
        }
    }

    /// Returns the header name.
    #[inline]
    pub fn name(&self) -> Name<'_> {
        self.as_ref().name()
    }

    /// Returns the header value as bytes.
    #[inline]
    pub fn value_slice(&self) -> &[u8] {
        self.as_ref().value_slice()
    }

    /// Returns whether both headers have the same kind and value.
    ///
    /// The names of regular fields are not compared.
    #[inline]
    pub fn value_eq(&self, other: &Header) -> bool {
        self.as_ref().value_eq(other)
    }

    /// Returns whether the header value is marked sensitive.
    ///
    /// Pseudo-headers are never sensitive.
    pub fn is_sensitive(&self) -> bool {
        self.as_ref().is_sensitive()
    }

    /// Returns whether the encoder keeps this header out of the dynamic table.
    ///
    /// Applies to `:path` and to fields whose values vary per message or are sensitive,
    /// such as `content-length`, `etag`, `authorization` and `cookie`.
    pub fn skip_value_index(&self) -> bool {
        self.as_ref().skip_value_index()
    }

    /// Borrows the header.
    #[inline]
    pub(crate) fn as_ref(&self) -> HeaderRef<'_> {
        match self {
            Header::Field { name, value } => HeaderRef::Field { name, value },
            Header::Authority(v) => HeaderRef::Authority(v),
            Header::Method(v) => HeaderRef::Method(v),
            Header::Scheme(v) => HeaderRef::Scheme(v),
            Header::Path(v) => HeaderRef::Path(v),
            Header::Protocol(v) => HeaderRef::Protocol(v),
            Header::Status(v) => HeaderRef::Status(v),
        }
    }
}

/// Borrowed header field, encoded without cloning the name or value.
#[derive(Debug, Clone, Copy)]
pub(crate) enum HeaderRef<'a> {
    Field {
        name: &'a HeaderName,
        value: &'a HeaderValue,
    },
    Authority(&'a ByteString),
    Method(&'a Method),
    Scheme(&'a ByteString),
    Path(&'a ByteString),
    Protocol(&'a ByteString),
    Status(&'a StatusCode),
}

impl<'a> HeaderRef<'a> {
    /// Returns the size of this header as a dynamic table entry (RFC 7541 §4.1).
    #[inline]
    pub(crate) fn len(self) -> usize {
        match self {
            HeaderRef::Field { name, value } => len(name, value),
            HeaderRef::Authority(v) => 32 + 10 + v.as_bytes().len(),
            HeaderRef::Method(v) => 32 + 7 + v.as_str().len(),
            HeaderRef::Scheme(v) => 32 + 7 + v.as_bytes().len(),
            HeaderRef::Path(v) => 32 + 5 + v.as_bytes().len(),
            HeaderRef::Protocol(v) => 32 + 9 + v.as_bytes().len(),
            HeaderRef::Status(_) => 32 + 7 + 3,
        }
    }

    /// Returns the header name.
    #[inline]
    pub(crate) fn name(self) -> Name<'a> {
        match self {
            HeaderRef::Field { name, .. } => Name::Field(name),
            HeaderRef::Authority(..) => Name::Authority,
            HeaderRef::Method(..) => Name::Method,
            HeaderRef::Scheme(..) => Name::Scheme,
            HeaderRef::Path(..) => Name::Path,
            HeaderRef::Protocol(..) => Name::Protocol,
            HeaderRef::Status(..) => Name::Status,
        }
    }

    /// Returns the header value as bytes.
    #[inline]
    pub(crate) fn value_slice(self) -> &'a [u8] {
        match self {
            HeaderRef::Field { value, .. } => value.as_ref(),
            HeaderRef::Authority(v)
            | HeaderRef::Scheme(v)
            | HeaderRef::Path(v)
            | HeaderRef::Protocol(v) => v.as_bytes(),
            HeaderRef::Method(v) => v.as_str().as_bytes(),
            HeaderRef::Status(v) => v.as_str().as_bytes(),
        }
    }

    /// Returns whether both headers have the same kind and value.
    ///
    /// The names of regular fields are not compared.
    #[inline]
    pub(crate) fn value_eq(self, other: &Header) -> bool {
        match (self, other) {
            (HeaderRef::Field { value: a, .. }, Header::Field { value: b, .. }) => a == b,
            (HeaderRef::Authority(a), Header::Authority(b))
            | (HeaderRef::Scheme(a), Header::Scheme(b))
            | (HeaderRef::Path(a), Header::Path(b))
            | (HeaderRef::Protocol(a), Header::Protocol(b)) => a == b,
            (HeaderRef::Method(a), Header::Method(b)) => a == b,
            (HeaderRef::Status(a), Header::Status(b)) => a == b,
            _ => false,
        }
    }

    /// Returns whether the header value is marked sensitive.
    #[inline]
    pub(crate) fn is_sensitive(self) -> bool {
        if let HeaderRef::Field { value, .. } = self {
            value.is_sensitive()
        } else {
            // TODO: Technically these other header values can be sensitive too.
            false
        }
    }

    /// Returns whether the encoder keeps this header out of the dynamic table.
    pub(crate) fn skip_value_index(self) -> bool {
        use ntex_http::header;

        match self {
            HeaderRef::Field { name, .. } => matches!(
                *name,
                header::AGE
                    | header::AUTHORIZATION
                    | header::CONTENT_LENGTH
                    | header::ETAG
                    | header::IF_MODIFIED_SINCE
                    | header::IF_NONE_MATCH
                    | header::LOCATION
                    | header::COOKIE
                    | header::SET_COOKIE
            ),
            HeaderRef::Path(..) => true,
            _ => false,
        }
    }

    /// Clones the borrowed header.
    pub(crate) fn to_owned(self) -> Header {
        match self {
            HeaderRef::Field { name, value } => Header::Field {
                name: name.clone(),
                value: value.clone(),
            },
            HeaderRef::Authority(v) => Header::Authority(v.clone()),
            HeaderRef::Method(v) => Header::Method(v.clone()),
            HeaderRef::Scheme(v) => Header::Scheme(v.clone()),
            HeaderRef::Path(v) => Header::Path(v.clone()),
            HeaderRef::Protocol(v) => Header::Protocol(v.clone()),
            HeaderRef::Status(v) => Header::Status(*v),
        }
    }
}

// Mostly for tests
impl From<Header> for Header<Option<HeaderName>> {
    fn from(src: Header) -> Self {
        match src {
            Header::Field { name, value } => Header::Field {
                value,
                name: Some(name),
            },
            Header::Authority(v) => Header::Authority(v),
            Header::Method(v) => Header::Method(v),
            Header::Scheme(v) => Header::Scheme(v),
            Header::Path(v) => Header::Path(v),
            Header::Protocol(v) => Header::Protocol(v),
            Header::Status(v) => Header::Status(v),
        }
    }
}

impl Name<'_> {
    /// Combines this name with a decoded value.
    pub fn into_entry(self, value: Bytes) -> Result<Header, DecoderError> {
        self.decode_entry(value, &mut false)
    }

    /// Combines this name with a decoded value.
    ///
    /// Sets `invalid` if a `:authority`, `:scheme`, `:path` or `:protocol` value has a
    /// control character, space or DEL.
    pub(crate) fn decode_entry(self, value: Bytes, invalid: &mut bool) -> Result<Header, DecoderError> {
        match self {
            Name::Field(name) => Ok(Header::Field {
                name: name.clone(),
                value: HeaderValue::from_shared(value)?,
            }),
            Name::Authority => Ok(Header::Authority(pseudo_value(value, invalid)?)),
            Name::Method => Ok(Header::Method(Method::from_bytes(&value)?)),
            Name::Scheme => Ok(Header::Scheme(pseudo_value(value, invalid)?)),
            Name::Path => Ok(Header::Path(pseudo_value(value, invalid)?)),
            Name::Protocol => Ok(Header::Protocol(pseudo_value(value, invalid)?)),
            Name::Status => {
                match StatusCode::from_bytes(&value) {
                    Ok(status) => Ok(Header::Status(status)),
                    // TODO: better error handling
                    Err(_) => Err(DecoderError::InvalidStatusCode),
                }
            }
        }
    }

    /// Returns the header name as bytes, with a leading `:` for pseudo-headers.
    pub fn as_slice(&self) -> &[u8] {
        match *self {
            Name::Field(ref name) => name.as_ref(),
            Name::Authority => b":authority",
            Name::Method => b":method",
            Name::Scheme => b":scheme",
            Name::Path => b":path",
            Name::Protocol => b":protocol",
            Name::Status => b":status",
        }
    }
}

/// Returns whether a field value starts or ends with SP or HTAB, which RFC 9113 §8.2.1
/// forbids.
#[inline]
pub(crate) fn has_edge_whitespace(value: &[u8]) -> bool {
    matches!(value, [b' ' | b'\t', ..] | [.., b' ' | b'\t'])
}

/// Converts a decoded `:authority`, `:scheme`, `:path` or `:protocol` value to a string.
///
/// Fails if the value is not valid UTF-8. Sets `invalid` if the value has a control
/// character, space or DEL. RFC 9113 §8.2.1 forbids NUL, CR, LF and surrounding
/// whitespace in field values, and none of these pseudo-headers allows a space.
#[inline]
pub(crate) fn pseudo_value(value: Bytes, invalid: &mut bool) -> Result<ByteString, DecoderError> {
    // Visible ASCII is valid UTF-8 and needs no other check
    if is_visible_ascii(&value) {
        // SAFETY: bytes 0x21..=0x7e are valid UTF-8
        Ok(unsafe { ByteString::from_bytes_unchecked(value) })
    } else {
        let value = ByteString::try_from(value)?;
        *invalid |= !is_valid_pseudo_value(value.as_bytes());
        Ok(value)
    }
}

const LO: u64 = u64::from_ne_bytes([0x01; 8]);
const HI: u64 = u64::from_ne_bytes([0x80; 8]);

/// Returns whether a pseudo-header value has no control character, space or DEL.
pub(crate) fn is_valid_pseudo_value(value: &[u8]) -> bool {
    // A high bit is set if a byte is below 0x21 or is 0x7f. Bytes from 0x80 are allowed.
    all_words(value, |x| {
        let del = x ^ (LO * 0x7f);
        ((x.wrapping_sub(LO * 0x21) & !x) | (del.wrapping_sub(LO) & !del)) & HI
    })
}

/// Returns whether all bytes are in 0x21..=0x7e.
fn is_visible_ascii(value: &[u8]) -> bool {
    // The subtraction sets a high bit for a byte below 0x21 or above 0xa0, the
    // addition for 0x7f..=0xfe
    all_words(value, |x| (x.wrapping_sub(LO * 0x21) | x.wrapping_add(LO)) & HI)
}

/// Returns whether `bad` returns zero for every word of `value`.
///
/// `bad` must return zero for a word of `a` bytes, used to pad values shorter than 4 bytes.
/// The value is checked 8 bytes at a time; values are mostly too short for a vectorized
/// loop.
#[inline(always)]
#[allow(clippy::inline_always)]
fn all_words(value: &[u8], bad: impl Fn(u64) -> u64) -> bool {
    #[inline(always)]
    fn word(b: &[u8]) -> u64 {
        u64::from_ne_bytes(b[..8].try_into().unwrap())
    }
    #[inline(always)]
    fn half(b: &[u8]) -> u64 {
        u64::from(u32::from_ne_bytes(b[..4].try_into().unwrap()))
    }

    let len = value.len();
    if len >= 8 {
        // The last word overlaps the previous one, so there is no byte-wise tail
        let mut acc = bad(word(&value[len - 8..]));
        for chunk in value[..len - 1].as_chunks::<8>().0 {
            acc |= bad(u64::from_ne_bytes(*chunk));
        }
        acc == 0
    } else if len >= 4 {
        bad(half(value) | (half(&value[len - 4..]) << 32)) == 0
    } else if len > 0 {
        // The first, middle and last bytes cover a value shorter than 4 bytes.
        // The rest of the word is filled with a valid byte.
        let x = u64::from(value[0])
            | (u64::from(value[len / 2]) << 8)
            | (u64::from(value[len - 1]) << 16)
            | ((LO * u64::from(b'a')) << 24);
        bad(x) == 0
    } else {
        true
    }
}
