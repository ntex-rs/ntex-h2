use std::fmt;

use ntex_bytes::{BytePages, PageWriter};

use crate::frame::{Frame, FrameError, FrameSize, Head, Kind, StreamId, util};

/// A `SETTINGS` frame (RFC 9113 §6.5).
///
/// Each setting is optional; an unset setting is not sent. When a received frame repeats a
/// setting, its getter returns the last value.
#[derive(Copy, Clone, Default, Eq, PartialEq)]
pub struct Settings {
    flags: SettingsFlags,
    header_table_size: Option<u32>,
    enable_push: Option<u32>,
    max_concurrent_streams: Option<u32>,
    initial_window_size: Option<u32>,
    max_frame_size: Option<u32>,
    max_header_list_size: Option<u32>,
    enable_connect_protocol: Option<u32>,
    // Earlier values of a repeated setting that still take effect, because values apply in
    // order (RFC 9113 §6.5.3). Set only when they differ from the last value.
    min_header_table_size: Option<u32>,
    max_initial_window_size: Option<u32>,
    replaced_enable_push: bool,
}

/// A supported setting and its 32-bit value (RFC 9113 §6.5.1).
#[derive(Copy, Clone, Debug)]
pub(super) enum Setting {
    HeaderTableSize(u32),
    EnablePush(u32),
    MaxConcurrentStreams(u32),
    InitialWindowSize(u32),
    MaxFrameSize(u32),
    MaxHeaderListSize(u32),
    EnableConnectProtocol(u32),
}

/// Flags carried by a `SETTINGS` frame.
#[derive(Copy, Clone, Eq, PartialEq, Default)]
pub struct SettingsFlags(u8);

const ACK: u8 = 0x1;
const ALL: u8 = ACK;

/// Default `SETTINGS_HEADER_TABLE_SIZE`.
pub const DEFAULT_SETTINGS_HEADER_TABLE_SIZE: usize = 4_096;

/// Default `SETTINGS_INITIAL_WINDOW_SIZE`.
pub const DEFAULT_INITIAL_WINDOW_SIZE: i32 = 65_535;

/// Default `SETTINGS_MAX_FRAME_SIZE`, also its smallest allowed value.
pub const DEFAULT_MAX_FRAME_SIZE: FrameSize = 16_384;

/// Largest allowed `SETTINGS_INITIAL_WINDOW_SIZE`, 2^31 - 1.
pub const MAX_INITIAL_WINDOW_SIZE: usize = (1 << 31) - 1;

/// Largest allowed `SETTINGS_MAX_FRAME_SIZE`, 2^24 - 1.
pub const MAX_MAX_FRAME_SIZE: FrameSize = (1 << 24) - 1;

// ===== impl Settings =====

impl Settings {
    /// Creates a `SETTINGS` acknowledgment.
    pub fn ack() -> Settings {
        Settings {
            flags: SettingsFlags::ack(),
            ..Settings::default()
        }
    }

    /// Returns `true` if this is a `SETTINGS` acknowledgment.
    pub fn is_ack(&self) -> bool {
        self.flags.is_ack()
    }

    /// Returns `SETTINGS_INITIAL_WINDOW_SIZE`, the initial stream window size.
    #[allow(clippy::cast_possible_wrap)]
    pub fn initial_window_size(&self) -> Option<i32> {
        self.initial_window_size.map(|v| v as i32)
    }

    /// Sets `SETTINGS_INITIAL_WINDOW_SIZE`.
    ///
    /// Values above [`MAX_INITIAL_WINDOW_SIZE`] are not checked; the peer rejects them.
    pub fn set_initial_window_size(&mut self, size: Option<u32>) {
        self.initial_window_size = size;
    }

    /// Returns `SETTINGS_MAX_CONCURRENT_STREAMS`.
    pub fn max_concurrent_streams(&self) -> Option<u32> {
        self.max_concurrent_streams
    }

    /// Sets `SETTINGS_MAX_CONCURRENT_STREAMS`.
    pub fn set_max_concurrent_streams(&mut self, max: Option<u32>) {
        self.max_concurrent_streams = max;
    }

    /// Returns `SETTINGS_MAX_FRAME_SIZE`.
    pub fn max_frame_size(&self) -> Option<u32> {
        self.max_frame_size
    }

    /// Sets `SETTINGS_MAX_FRAME_SIZE`.
    ///
    /// # Panics
    ///
    /// Panics unless `size` is between 16,384 and 16,777,215.
    pub fn set_max_frame_size(&mut self, size: u32) {
        assert!((DEFAULT_MAX_FRAME_SIZE..=MAX_MAX_FRAME_SIZE).contains(&size));
        self.max_frame_size = Some(size);
    }

    /// Returns `SETTINGS_MAX_HEADER_LIST_SIZE`.
    pub fn max_header_list_size(&self) -> Option<u32> {
        self.max_header_list_size
    }

    /// Sets `SETTINGS_MAX_HEADER_LIST_SIZE`.
    pub fn set_max_header_list_size(&mut self, size: Option<u32>) {
        self.max_header_list_size = size;
    }

    /// Returns whether `SETTINGS_ENABLE_PUSH` enables server push, if set.
    pub fn is_push_enabled(&self) -> Option<bool> {
        self.enable_push.map(|val| val != 0)
    }

    /// Sets `SETTINGS_ENABLE_PUSH`.
    pub fn set_enable_push(&mut self, enable: bool) {
        self.enable_push = Some(u32::from(enable));
    }

    /// Returns whether `SETTINGS_ENABLE_CONNECT_PROTOCOL` enables extended CONNECT
    /// (RFC 8441), if set.
    pub fn is_extended_connect_protocol_enabled(&self) -> Option<bool> {
        self.enable_connect_protocol.map(|val| val != 0)
    }

    /// Sets `SETTINGS_ENABLE_CONNECT_PROTOCOL` (RFC 8441).
    ///
    /// Only 0 and 1 are valid; other values are not checked.
    pub fn set_enable_connect_protocol(&mut self, val: Option<u32>) {
        self.enable_connect_protocol = val;
    }

    /// Returns `SETTINGS_HEADER_TABLE_SIZE`, the HPACK dynamic table size.
    pub fn header_table_size(&self) -> Option<u32> {
        self.header_table_size
    }

    /// Returns the smallest `SETTINGS_HEADER_TABLE_SIZE` of the frame, if smaller than the
    /// last value.
    pub(crate) fn min_header_table_size(&self) -> Option<u32> {
        self.min_header_table_size
    }

    /// Returns the largest `SETTINGS_INITIAL_WINDOW_SIZE` of the frame, if larger than the
    /// last value.
    #[allow(clippy::cast_possible_wrap)]
    pub(crate) fn max_initial_window_size(&self) -> Option<i32> {
        self.max_initial_window_size.map(|v| v as i32)
    }

    /// Returns `true` if any `SETTINGS_ENABLE_PUSH` value of the frame enables push.
    pub(crate) fn has_enable_push(&self) -> bool {
        self.enable_push == Some(1) || self.replaced_enable_push
    }

    /*
    pub fn set_header_table_size(&mut self, size: Option<u32>) {
        self.header_table_size = size;
    }
    */

    /// Parses a `SETTINGS` frame payload.
    ///
    /// Unknown settings are ignored (RFC 9113 §6.5.2). Fails with:
    /// - [`FrameError::InvalidStreamId`] if the stream ID is not zero;
    /// - [`FrameError::InvalidPayloadAckSettings`] if an acknowledgment has a payload;
    /// - [`FrameError::InvalidPayloadLength`] if the length is not a multiple of 6;
    /// - [`FrameError::InvalidSettingValue`] if `SETTINGS_ENABLE_PUSH` or
    ///   `SETTINGS_ENABLE_CONNECT_PROTOCOL` is not 0 or 1, or `SETTINGS_MAX_FRAME_SIZE` is out
    ///   of range;
    /// - [`FrameError::InvalidInitialWindowSize`] if `SETTINGS_INITIAL_WINDOW_SIZE` is above
    ///   [`MAX_INITIAL_WINDOW_SIZE`].
    pub fn load(head: Head, payload: &[u8]) -> Result<Settings, FrameError> {
        debug_assert_eq!(head.kind(), crate::frame::Kind::Settings);

        if !head.stream_id().is_zero() {
            return Err(FrameError::InvalidStreamId);
        }

        let flag = SettingsFlags::load(head.flag());

        if flag.is_ack() {
            if !payload.is_empty() {
                return Err(FrameError::InvalidPayloadAckSettings);
            }
            return Ok(Settings::ack());
        }

        // Each setting is 6 bytes
        if !payload.len().is_multiple_of(6) {
            log::debug!("invalid settings payload length; len={:?}", payload.len());
            return Err(FrameError::InvalidPayloadLength);
        }

        let mut settings = Settings::default();
        debug_assert!(!settings.flags.is_ack());

        // A setting can repeat; its values apply in order (RFC 9113 §6.5.3)
        let mut min_table_size = u32::MAX;
        let mut max_window_size = 0;
        let mut push = false;

        for raw in payload.chunks(6) {
            match Setting::load(raw) {
                Some(Setting::HeaderTableSize(val)) => {
                    settings.header_table_size = Some(val);
                    min_table_size = min_table_size.min(val);
                }
                Some(Setting::EnablePush(val)) => match val {
                    0 | 1 => {
                        settings.enable_push = Some(val);
                        push |= val == 1;
                    }
                    _ => {
                        return Err(FrameError::InvalidSettingValue);
                    }
                },
                Some(Setting::MaxConcurrentStreams(val)) => {
                    settings.max_concurrent_streams = Some(val);
                }
                Some(Setting::InitialWindowSize(val)) => {
                    if val as usize > MAX_INITIAL_WINDOW_SIZE {
                        return Err(FrameError::InvalidInitialWindowSize);
                    }
                    settings.initial_window_size = Some(val);
                    max_window_size = max_window_size.max(val);
                }
                Some(Setting::MaxFrameSize(val)) => {
                    if (DEFAULT_MAX_FRAME_SIZE..=MAX_MAX_FRAME_SIZE).contains(&val) {
                        settings.max_frame_size = Some(val);
                    } else {
                        return Err(FrameError::InvalidSettingValue);
                    }
                }
                Some(Setting::MaxHeaderListSize(val)) => {
                    settings.max_header_list_size = Some(val);
                }
                Some(Setting::EnableConnectProtocol(val)) => match val {
                    0 | 1 => {
                        settings.enable_connect_protocol = Some(val);
                    }
                    _ => {
                        return Err(FrameError::InvalidSettingValue);
                    }
                },
                None => {}
            }
        }

        // Set only when needed, so a frame without such repeats equals one built with the
        // setters
        if settings.header_table_size.is_some_and(|v| min_table_size < v) {
            settings.min_header_table_size = Some(min_table_size);
        }
        if settings.initial_window_size.is_some_and(|v| max_window_size > v) {
            settings.max_initial_window_size = Some(max_window_size);
        }
        settings.replaced_enable_push = push && settings.enable_push == Some(0);

        Ok(settings)
    }

    fn payload_len(&self) -> usize {
        let mut len = 0;
        self.for_each(|_| len += 6);
        len
    }

    /// Encodes the frame, including the frame header.
    pub fn encode(self, dst: &mut BytePages) {
        log::trace!("encoding SETTINGS; len={self:?}");

        let head = Head::new(Kind::Settings, self.flags.into(), StreamId::zero());
        let payload_len = self.payload_len();
        let mut writer = dst.writer();
        writer.extend_from_slice(&head.to_bytes(payload_len));

        self.for_each(|setting| {
            log::trace!("encoding setting; val={setting:?}");
            setting.encode(&mut writer);
        });
    }

    fn for_each<F: FnMut(Setting)>(&self, mut f: F) {
        if let Some(v) = self.header_table_size {
            f(Setting::HeaderTableSize(v));
        }

        if let Some(v) = self.enable_push {
            f(Setting::EnablePush(v));
        }

        if let Some(v) = self.max_concurrent_streams {
            f(Setting::MaxConcurrentStreams(v));
        }

        if let Some(v) = self.initial_window_size {
            f(Setting::InitialWindowSize(v));
        }

        if let Some(v) = self.max_frame_size {
            f(Setting::MaxFrameSize(v));
        }

        if let Some(v) = self.max_header_list_size {
            f(Setting::MaxHeaderListSize(v));
        }

        if let Some(v) = self.enable_connect_protocol {
            f(Setting::EnableConnectProtocol(v));
        }
    }
}

impl From<Settings> for Frame {
    fn from(src: Settings) -> Frame {
        Frame::Settings(src)
    }
}

impl fmt::Debug for Settings {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut builder = f.debug_struct("Settings");
        builder.field("flags", &self.flags);

        self.for_each(|setting| match setting {
            Setting::EnablePush(v) => {
                builder.field("enable_push", &v);
            }
            Setting::HeaderTableSize(v) => {
                builder.field("header_table_size", &v);
            }
            Setting::InitialWindowSize(v) => {
                builder.field("initial_window_size", &v);
            }
            Setting::MaxConcurrentStreams(v) => {
                builder.field("max_concurrent_streams", &v);
            }
            Setting::MaxFrameSize(v) => {
                builder.field("max_frame_size", &v);
            }
            Setting::MaxHeaderListSize(v) => {
                builder.field("max_header_list_size", &v);
            }
            Setting::EnableConnectProtocol(v) => {
                builder.field("enable_connect_protocol", &v);
            }
        });

        builder.finish()
    }
}

// ===== impl Setting =====

impl Setting {
    /// Maps a setting id (RFC 9113 §6.5.2, RFC 8441 §3) to a `Setting`; unknown ids
    /// return `None`.
    pub(super) const fn from_id(id: u16, val: u32) -> Option<Setting> {
        match id {
            1 => Some(Setting::HeaderTableSize(val)),
            2 => Some(Setting::EnablePush(val)),
            3 => Some(Setting::MaxConcurrentStreams(val)),
            4 => Some(Setting::InitialWindowSize(val)),
            5 => Some(Setting::MaxFrameSize(val)),
            6 => Some(Setting::MaxHeaderListSize(val)),
            8 => Some(Setting::EnableConnectProtocol(val)),
            _ => None,
        }
    }

    /// Parses a 6-byte setting (RFC 9113 §6.5.1); unknown ids return `None`.
    ///
    /// # Panics
    ///
    /// Panics if `raw` is shorter than 6 bytes.
    fn load(raw: &[u8]) -> Option<Setting> {
        let id: u16 = (u16::from(raw[0]) << 8) | u16::from(raw[1]);
        let val: u32 = unpack_octets_4!(raw, 2, u32);

        Setting::from_id(id, val)
    }

    fn encode(self, dst: &mut PageWriter<'_>) {
        let (kind, val) = match self {
            Setting::HeaderTableSize(v) => (1u16, v),
            Setting::EnablePush(v) => (2, v),
            Setting::MaxConcurrentStreams(v) => (3, v),
            Setting::InitialWindowSize(v) => (4, v),
            Setting::MaxFrameSize(v) => (5, v),
            Setting::MaxHeaderListSize(v) => (6, v),
            Setting::EnableConnectProtocol(v) => (8, v),
        };
        let k = kind.to_be_bytes();
        let v = val.to_be_bytes();
        dst.extend_from_slice(&[k[0], k[1], v[0], v[1], v[2], v[3]]);
    }
}

// ===== impl SettingsFlags =====

impl SettingsFlags {
    pub fn empty() -> SettingsFlags {
        SettingsFlags(0)
    }

    pub fn load(bits: u8) -> SettingsFlags {
        SettingsFlags(bits & ALL)
    }

    pub fn ack() -> SettingsFlags {
        SettingsFlags(ACK)
    }

    pub fn is_ack(self) -> bool {
        self.0 & ACK == ACK
    }
}

impl From<SettingsFlags> for u8 {
    #[inline]
    fn from(src: SettingsFlags) -> u8 {
        src.0
    }
}

impl fmt::Debug for SettingsFlags {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        util::debug_flags(f, self.0)
            .flag_if(self.is_ack(), "ACK")
            .finish()
    }
}
