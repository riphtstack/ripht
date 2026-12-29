use super::ffi::{self, zend_function_entry};

/// Built-in PHP functions Ripht registers by default (`fastcgi_finish_request`),
/// terminated by a null-named entry.
///
/// The C table lives in `csrc/ripht_bailout.c` so output-buffer teardown runs
/// inside C and PHP fatal errors cannot unwind through Rust frames.
pub fn entries() -> &'static [zend_function_entry] {
    // SAFETY: the C table is a process-lifetime static array that ends with
    // `ZEND_FE_END`.
    unsafe { terminated(ffi::ripht_builtin_function_entries()) }
}

/// Optional `php-cli` functions (`dl`, `cli_set_process_title`,
/// `cli_get_process_title`) enabled by
/// [`SapiConfig::cli_functions`](crate::SapiConfig::cli_functions), terminated
/// by a null-named entry.
pub fn cli_entries() -> &'static [zend_function_entry] {
    // SAFETY: the C table is a process-lifetime static array that ends with
    // `ZEND_FE_END`.
    unsafe { terminated(ffi::ripht_cli_function_entries()) }
}

/// The entries from `first` through the terminator, whose name is null.
///
/// # Safety
///
/// `first` starts a process-lifetime array that ends with `ZEND_FE_END`.
unsafe fn terminated(
    first: *const zend_function_entry,
) -> &'static [zend_function_entry] {
    // SAFETY: the caller guarantees the array and its terminator.
    unsafe {
        let mut len = 0;
        while !(*first.add(len))
            .fname
            .is_null()
        {
            len += 1;
        }
        std::slice::from_raw_parts(first, len + 1)
    }
}
