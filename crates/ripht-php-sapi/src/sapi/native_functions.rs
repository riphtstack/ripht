use super::ffi::{self, zend_function_entry};

/// The functions Ripht registers itself, ending in the table's terminator.
///
/// The table and its handlers live in C (`csrc/ripht_bailout.c`): a handler
/// that ends output buffers runs user PHP, and its fatal errors must not cross
/// a Rust frame.
pub fn entries() -> &'static [zend_function_entry] {
    // SAFETY: the C table is a process-lifetime static array that ends with
    // `ZEND_FE_END`.
    unsafe { terminated(ffi::ripht_builtin_function_entries()) }
}

/// php-cli's own functions, `dl`, `cli_set_process_title` and
/// `cli_get_process_title`, ending in the table's terminator. The table lives
/// in C (`csrc/ripht_cli.c`), beside php-src's ps_title.c.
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

#[cfg(test)]
mod tests {
    use std::ffi::CStr;

    use super::*;

    #[test]
    fn builtin_entries_name_fastcgi_finish_request_without_arguments() {
        let entries = entries();
        assert_eq!(entries.len(), 2);
        assert!(entries[1].fname.is_null());

        let entry = &entries[0];
        // SAFETY: the name is a nul-terminated C literal.
        let name = unsafe { CStr::from_ptr(entry.fname) };
        assert_eq!(name, c"fastcgi_finish_request");
        assert_eq!(entry.num_args, 0);
        assert!(!entry.arg_info.is_null());
        assert!(entry.handler.is_some());
    }

    #[test]
    fn cli_entries_name_php_clis_functions_with_their_arguments() {
        let entries = cli_entries();
        assert_eq!(entries.len(), 4);
        assert!(entries[3].fname.is_null());

        let named = entries[..3]
            .iter()
            .map(|entry| {
                // SAFETY: each name is a nul-terminated C literal.
                let name = unsafe { CStr::from_ptr(entry.fname) };
                assert!(!entry.arg_info.is_null());
                assert!(entry.handler.is_some());
                (
                    name.to_str()
                        .expect("ASCII name"),
                    entry.num_args,
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(
            named,
            [
                ("dl", 1),
                ("cli_set_process_title", 1),
                ("cli_get_process_title", 0)
            ]
        );
    }
}
