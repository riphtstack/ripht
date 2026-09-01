use std::os::raw::{c_char, c_void};

use super::ffi::{zend_function_entry, zval};
use super::native::{self, PhpValue};

unsafe extern "C" fn zif_fastcgi_finish_request(
    execute_data: *mut c_void,
    return_value: *mut zval,
) {
    // SAFETY: PHP supplies both pointers for this active native invocation;
    // `invoke` validates them and contains all Rust panics.
    let _ = unsafe {
        native::invoke(
            execute_data,
            return_value,
            PhpValue::Bool(false),
            |call| {
                call.expect_argc(0)?;

                Ok(PhpValue::Bool(call.finish_current_request()))
            },
        )
    };
}

#[repr(C)]
struct ArgInfoHeader {
    name: *const c_char,
    type_info: [u8; 16],
    default_value: *const c_char,
}

unsafe impl Sync for ArgInfoHeader {}

static ARGINFO_0: [ArgInfoHeader; 1] = [ArgInfoHeader {
    name: std::ptr::null(),
    type_info: [0; 16],
    default_value: std::ptr::null(),
}];

macro_rules! func_entry {
    ($name:expr, $handler:expr, $arginfo:expr) => {
        zend_function_entry {
            fname: $name.as_ptr() as *const c_char,
            handler: Some($handler),
            arg_info: $arginfo.as_ptr() as *const c_void,
            num_args: ($arginfo.len() - 1) as u32,
            flags: 0,
            frameless_function_infos: std::ptr::null(),
            doc_comment: std::ptr::null(),
        }
    };
}

pub fn entries() -> &'static [zend_function_entry] {
    static ENTRIES: [zend_function_entry; 2] = [
        func_entry!(
            b"fastcgi_finish_request\0",
            zif_fastcgi_finish_request,
            ARGINFO_0
        ),
        zend_function_entry::end(),
    ];

    &ENTRIES
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_function_entries_derive_num_args_from_arginfo() {
        for entry in entries()
            .iter()
            .take_while(|entry| !entry.fname.is_null())
        {
            assert_eq!(entry.num_args, 0);
            assert!(!entry.arg_info.is_null());
        }
    }

    #[test]
    fn fastcgi_finish_request_handler_tolerates_null_return_value() {
        unsafe {
            zif_fastcgi_finish_request(
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            );
        }
    }
}
