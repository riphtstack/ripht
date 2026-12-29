//! Reading how this process answers a signal.

use std::io;

/// The action this process takes on `signal`.
///
/// # Errors
///
/// The OS error for a `signal` that does not exist.
#[doc(hidden)]
pub fn signal_action(signal: libc::c_int) -> io::Result<libc::sigaction> {
    // SAFETY: zeroes are a valid action, and without a new one `sigaction` only
    // writes the current one there.
    unsafe {
        let mut current: libc::sigaction = std::mem::zeroed();
        if libc::sigaction(signal, std::ptr::null(), &raw mut current) != 0 {
            return Err(io::Error::last_os_error());
        }

        Ok(current)
    }
}
