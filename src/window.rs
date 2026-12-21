#![allow(clippy::cast_possible_wrap, clippy::cast_sign_loss)]
use crate::frame::WindowSize;

/// Flow-control window of a stream or connection, for either direction.
#[derive(Copy, Clone, Debug)]
pub(super) struct Window {
    /// Window size as both endpoints account for it.
    ///
    /// It goes negative when a lower `SETTINGS_INITIAL_WINDOW_SIZE` takes effect
    /// after part of the window is used (RFC 9113 §6.9.2).
    ///
    /// For example, the peer sends a request and uses 32 KiB of the window. We
    /// then send a `SETTINGS_INITIAL_WINDOW_SIZE` of 16 KiB. The window becomes:
    ///
    /// ```notrust
    /// default (64 KiB) - used (32 KiB) - settings_diff (64 KiB - 16 KiB): -16 KiB
    /// ```
    pub(crate) window_size: i32,
}

impl Window {
    pub(super) const fn new(sz: i32) -> Window {
        Window { window_size: sz }
    }

    #[allow(clippy::cast_sign_loss)]
    /// Returns the window size, or `0` if the window is negative.
    pub(super) const fn window_size(self) -> WindowSize {
        if self.window_size < 0 {
            0
        } else {
            self.window_size as WindowSize
        }
    }

    /// Raises a receive window to `max_size` minus `cap`, the received data not
    /// consumed yet, and returns the increment to send in a `WINDOW_UPDATE`.
    ///
    /// Returns `None` and leaves the window unchanged if the increment is not
    /// positive or is below `threshold_size`.
    pub(super) fn update(
        &mut self,
        cap: WindowSize,
        max_size: i32,
        threshold_size: WindowSize,
    ) -> Option<WindowSize> {
        if self.window_size >= max_size {
            return None;
        }

        // a zero threshold must not produce a zero increment (RFC 9113 §6.9)
        let available = max_size - self.window_size - (cap as i32);
        if available <= 0 || available < threshold_size.cast_signed() {
            None
        } else {
            self.window_size += available;
            Some(available as WindowSize)
        }
    }

    /// Increases the window size.
    ///
    /// Used for a received `WINDOW_UPDATE` and for a higher initial window size.
    /// Fails if the size overflows `i32`.
    pub(super) fn inc(self, sz: i32) -> Result<Self, ()> {
        let (val, overflow) = self.window_size.overflowing_add(sz);

        if overflow {
            return Err(());
        }

        log::trace!("inc_window; sz={}; old={}; new={}", sz, self.window_size, val);

        Ok(Self::new(val))
    }

    /// Decreases the window size.
    ///
    /// Used for sent or received data and for a lower initial window size. The
    /// result can be negative.
    pub(super) fn dec(self, sz: WindowSize) -> Self {
        log::trace!("dec_window; sz={}; window={}", sz, self.window_size);
        Self::new(self.window_size - sz.cast_signed())
    }
}
