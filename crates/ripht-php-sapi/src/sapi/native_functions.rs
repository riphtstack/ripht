use super::ffi::{self, zend_function_entry};

/// The functions Ripht registers itself, ending in the table's terminator.
///
/// The table and its handlers live in C (`csrc/ripht_bailout.c`): a handler
/// that ends output buffers runs user PHP, and its fatal errors must not cross
/// a Rust frame.
pub fn entries() -> &'static [zend_function_entry] {
    // SAFETY: the C table is a process-lifetime static array that ends with
    // `ZEND_FE_END`, whose name is null.
    unsafe {
        let first = ffi::ripht_builtin_function_entries();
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
}
