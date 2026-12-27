use ntex_bytes::Bytes;
use std::fmt;

use super::FrameError;

/// Strips the pad length field and the padding from the payload of a padded frame.
///
/// Returns the padding length. The padding content is not checked. Fails with
/// [`FrameError::BadFrameSize`] if the payload is empty (RFC 9113 §4.2) and with
/// [`FrameError::TooMuchPadding`] if the padding is not shorter than the payload (§6.1).
pub(super) fn strip_padding(payload: &mut Bytes) -> Result<u8, FrameError> {
    let payload_len = payload.len();
    if payload_len == 0 {
        // No pad length field
        return Err(FrameError::BadFrameSize);
    }

    let pad_len = payload[0] as usize;

    if pad_len >= payload_len {
        return Err(FrameError::TooMuchPadding);
    }

    payload.advance_to(1);
    let _ = payload.split_off(payload_len - pad_len - 1);

    Ok(pad_len as u8)
}

/// Starts formatting flag bits as `(0x5: NAME | NAME)`.
pub(super) fn debug_flags<'a, 'f: 'a>(fmt: &'a mut fmt::Formatter<'f>, bits: u8) -> DebugFlags<'a, 'f> {
    let result = write!(fmt, "({bits:#x}");
    DebugFlags {
        fmt,
        result,
        started: false,
    }
}

pub(super) struct DebugFlags<'a, 'f> {
    fmt: &'a mut fmt::Formatter<'f>,
    result: fmt::Result,
    started: bool,
}

impl<'a, 'f: 'a> DebugFlags<'a, 'f> {
    pub(super) fn flag_if(&mut self, enabled: bool, name: &str) -> &mut Self {
        if enabled {
            self.result = self.result.and_then(|()| {
                let prefix = if self.started {
                    " | "
                } else {
                    self.started = true;
                    ": "
                };

                write!(self.fmt, "{prefix}{name}")
            });
        }
        self
    }

    pub(super) fn finish(&mut self) -> fmt::Result {
        self.result.and_then(|()| write!(self.fmt, ")"))
    }
}
