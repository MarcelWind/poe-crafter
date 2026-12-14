use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use thiserror::Error;

use crate::currency::Currency;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowInfo {
    pub title: String,
    pub client_width: i32,
    pub client_height: i32,
    pub foreground: bool,
}

#[derive(Debug, Error)]
pub enum IoError {
    #[error("game window not found")]
    WindowNotFound,
    #[error("game window is not foreground")]
    NotForeground,
    #[error("calibration is missing target `{0}`")]
    MissingCalibration(String),
    #[error("clipboard error: {0}")]
    Clipboard(String),
    #[error("input error: {0}")]
    Input(String),
    #[error("timed out reading {0}")]
    Timeout(String),
    #[error("unsupported game state: {0}")]
    Unsupported(String),
    #[error("preflight failed: {0}")]
    Preflight(String),
    #[error("cancelled")]
    Cancelled,
}

pub trait GameIo {
    fn window_info(&mut self) -> Result<WindowInfo, IoError>;
    fn is_foreground(&mut self) -> Result<bool, IoError>;
    fn emergency_stop(&mut self) -> bool;

    /// Optional safety checks that must pass before any client action. This is
    /// passive: implementations must not click or switch stash tabs here.
    fn preflight(&mut self) -> Result<(), IoError> {
        Ok(())
    }

    /// Make sure the currency source is reachable before reading or picking it
    /// up. Implementations may switch stash tabs here, but only when nothing is
    /// held on the cursor.
    fn prepare_source(&mut self, _currency: Currency) -> Result<(), IoError> {
        Ok(())
    }

    /// Read the item under the calibrated item slot using advanced copy.
    fn read_item(&mut self) -> Result<String, IoError>;

    /// Read the stack size of a calibrated currency slot.
    fn read_currency(&mut self, currency: Currency) -> Result<u32, IoError>;

    /// Apply one currency from its calibrated slot to the calibrated item slot.
    /// Implementations must return the remaining stack to its slot.
    fn apply_currency(&mut self, currency: Currency) -> Result<(), IoError>;

    /// Pick up a currency and hold Shift so the same stack stays available for
    /// subsequent `use_currency` calls.
    fn begin_currency(&mut self, currency: Currency) -> Result<(), IoError>;

    /// Left-click the item once while a currency is held.
    fn use_currency(&mut self) -> Result<(), IoError>;

    /// Release Shift so the remaining held currency returns to its slot.
    fn end_currency(&mut self) -> Result<(), IoError>;

    /// Best-effort cleanup after a successful session. Implementations may
    /// restore UI state such as leaving the cursor on the crafted item.
    fn finish_success(&mut self) {}

    /// Share the UI's stop latch with the input layer so a manual stop can
    /// interrupt actions immediately, not only at the next session gate.
    fn set_cancel_flag(&mut self, _flag: Arc<AtomicBool>) {}

    fn sleep(&mut self, millis: u64);
}
