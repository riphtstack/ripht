#[cfg(unix)]
pub(crate) mod unix;

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub(crate) use windows::{WindowsInputMode, standard_output_is_console};
