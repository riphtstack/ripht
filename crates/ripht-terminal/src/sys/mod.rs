//! Platform-specific terminal input helpers for Unix and Windows.
//!
//! On Unix, [`unix::UnixInputModes`] toggles optional escape-sequence reporting
//! modes (mouse, focus, bracketed paste, and progressive keyboard flags). On
//! Windows, `WindowsInputMode` preserves and restores the exact Win32 console
//! input-mode `DWORD` and adjusts buffer-relative mouse/resize coordinates to
//! the visible console window.

#[cfg(unix)]
pub(crate) mod unix;

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub(crate) use windows::{WindowsInputMode, is_standard_output_console};
