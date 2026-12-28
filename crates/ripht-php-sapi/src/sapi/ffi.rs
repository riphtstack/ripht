//! Low-level C FFI bindings to PHP's embed SAPI and Ripht's C shims.
//!
//! This module mirrors C structs, constants, and `extern "C"` declarations from
//! PHP's headers and Ripht's bundled C shims. Application code should use
//! [`Engine`](crate::Engine), [`WebRequest`](crate::WebRequest),
//! [`CliRequest`](crate::CliRequest), and [`native`](crate::native) instead of
//! calling these bindings directly.

#![allow(non_camel_case_types)]
#![allow(non_snake_case)]

use std::os::raw::{c_char, c_double, c_int, c_uchar, c_uint, c_void};

#[doc(hidden)]
pub const SUCCESS: c_int = 0;
#[doc(hidden)]
pub const FAILURE: c_int = -1;
#[doc(hidden)]
pub const SAPI_HEADER_SENT_SUCCESSFULLY: c_int = 1;
#[doc(hidden)]
pub const SAPI_HEADER_SEND_FAILED: c_int = 3;
#[doc(hidden)]
pub const SAPI_HEADER_ADD: c_int = 1;
#[doc(hidden)]
pub const ZEND_HANDLE_FILENAME: u8 = 0;
#[doc(hidden)]
pub const ZEND_INI_USER: c_int = 1;
#[doc(hidden)]
pub const ZEND_INI_SYSTEM: c_int = 4;
#[doc(hidden)]
pub const ZEND_INI_STAGE_RUNTIME: c_int = 16;

#[doc(hidden)]
pub const IS_UNDEF: u32 = 0;
#[doc(hidden)]
pub const IS_NULL: u32 = 1;
#[doc(hidden)]
pub const IS_FALSE: u32 = 2;
#[doc(hidden)]
pub const IS_TRUE: u32 = 3;
#[doc(hidden)]
pub const IS_LONG: u32 = 4;
#[doc(hidden)]
pub const IS_DOUBLE: u32 = 5;
#[doc(hidden)]
pub const IS_STRING: u32 = 6;
#[doc(hidden)]
pub const IS_STRING_EX: u32 = 6 | (1 << 2);
#[doc(hidden)]
pub const IS_ARRAY: u32 = 7;
#[doc(hidden)]
pub const IS_OBJECT: u32 = 8;
#[doc(hidden)]
pub const IS_RESOURCE: u32 = 9;
#[doc(hidden)]
pub const IS_REFERENCE: u32 = 10;

#[doc(hidden)]
#[cfg(unix)]
pub type uid_t = libc::uid_t;
#[doc(hidden)]
#[cfg(not(unix))]
pub type uid_t = u32;

#[doc(hidden)]
#[cfg(unix)]
pub type gid_t = libc::gid_t;
#[doc(hidden)]
#[cfg(not(unix))]
pub type gid_t = u32;

#[doc(hidden)]
#[cfg(unix)]
pub type zend_stat_t = libc::stat;

/// PHP's Win64 `php_win32_ioutil_stat_t` (win32/ioutil.h), which
/// Zend/zend_stream.h names `zend_stat_t` under `ZEND_WIN32`. It is PHP's own
/// struct, not the CRT's `struct _stat64`. `repr(C)` inserts the same 4 bytes
/// of padding after `st_gid` that MSVC does, so `st_rdev` starts at 32.
#[doc(hidden)]
#[cfg(all(windows, target_pointer_width = "64"))]
#[repr(C)]
pub struct zend_stat_t {
    pub st_dev: u64,
    pub st_ino: u64,
    pub st_mode: u32,
    pub st_nlink: u32,
    pub st_uid: u16,
    pub st_gid: u16,
    pub st_rdev: u64,
    pub st_size: i64,
    pub st_atime: i64,
    pub st_mtime: i64,
    pub st_ctime: i64,
}

// `sapi_globals_struct` embeds this struct, so a wrong size or alignment
// shifts every `SG()` field after `global_stat`. The C-side proof is the
// `sapi_globals_layout_matches_c` test.
#[cfg(all(windows, target_pointer_width = "64"))]
const _: () = assert!(
    std::mem::size_of::<zend_stat_t>() == 72
        && std::mem::align_of::<zend_stat_t>() == 8
        && std::mem::offset_of!(zend_stat_t, st_rdev) == 32
        && std::mem::offset_of!(zend_stat_t, st_ctime) == 64
);

#[cfg(not(any(unix, all(windows, target_pointer_width = "64"))))]
compile_error!(
    "ripht-php-sapi mirrors PHP's zend_stat_t only for Unix and 64-bit Windows"
);

/// Payload union stored inside a PHP [`zval`].
///
/// The active field is determined by the enclosing [`zval::type_info`] tag.
/// Native functions normally read and write PHP values through
/// [`native::PhpValue`](crate::native::PhpValue) and
/// [`native::invoke`](crate::native::invoke) rather than touching this union
/// directly.
#[repr(C)]
pub union zend_value {
    /// Signed 64-bit integer value (`int` in PHP).
    pub lval: i64,
    /// Double-precision floating-point value (`float` in PHP).
    pub dval: f64,
    /// Pointer to a PHP [`zend_string`] (`string` in PHP).
    pub str: *mut zend_string,
    /// Generic pointer used for arrays, objects, resources, and other complex
    /// PHP values.
    pub ptr: *mut c_void,
}

/// Raw PHP value container (`zval`), re-exported as
/// [`native::ReturnValue`](crate::native::ReturnValue) for native PHP
/// function handlers.
///
/// Most native handlers should populate return values safely with
/// [`native::invoke`](crate::native::invoke) and
/// [`native::PhpValue`](crate::native::PhpValue) instead of manipulating raw
/// `zval` fields directly.
#[repr(C)]
pub struct zval {
    /// Active value payload selected by [`Self::type_info`].
    pub value: zend_value,
    /// Packed Zend type tag and flags (the low byte holds the PHP value type).
    pub type_info: u32,
    /// Auxiliary Zend metadata slot (`u2` in PHP's `zval` layout).
    pub _u2: u32,
}

impl zval {
    /// Writes a PHP `int` into this `zval` slot.
    ///
    /// # Safety
    ///
    /// `self` must be an uninitialized or already-released `zval` slot; this
    /// overwrites `value` and `type_info` without decrementing any prior
    /// refcounted value.
    pub unsafe fn set_long(&mut self, val: i64) {
        self.value.lval = val;
        self.type_info = IS_LONG;
    }

    /// Writes a PHP `bool` into this `zval` slot.
    ///
    /// # Safety
    ///
    /// `self` must be an uninitialized or already-released `zval` slot; this
    /// overwrites `type_info` without decrementing any prior refcounted value.
    pub unsafe fn set_bool(&mut self, val: bool) {
        self.type_info = if val { IS_TRUE } else { IS_FALSE };
    }

    /// Writes a PHP `string` pointer into this `zval` slot, transferring
    /// ownership of one reference count on `s` to the `zval`.
    ///
    /// # Safety
    ///
    /// `s` must point to a valid PHP [`zend_string`] allocated by PHP's
    /// allocator, and `self` must not hold a live refcounted value that would
    /// leak when overwritten.
    pub unsafe fn set_string(&mut self, s: *mut zend_string) {
        self.value.str = s;
        self.type_info = IS_STRING_EX;
    }

    /// Writes PHP `null` into this `zval` slot.
    ///
    /// # Safety
    ///
    /// `self` must be an uninitialized or already-released `zval` slot; this
    /// overwrites `type_info` without decrementing any prior refcounted value.
    pub unsafe fn set_null(&mut self) {
        self.type_info = IS_NULL;
    }

    /// Returns the low-byte Zend type tag (`Z_TYPE_P`) for this value.
    pub fn ztype(&self) -> u32 {
        self.type_info & 0xFF
    }

    /// Returns the integer value if this `zval` holds a PHP `int`, or `None`
    /// for any other type.
    ///
    /// # Safety
    ///
    /// `self` must be a properly initialized PHP `zval` whose `type_info`
    /// matches the active field of `self.value`.
    pub unsafe fn as_long(&self) -> Option<i64> {
        // SAFETY: The type-tag check proves the active union field is `lval`.
        unsafe {
            if self.ztype() == IS_LONG {
                Some(self.value.lval)
            } else {
                None
            }
        }
    }

    /// Borrows the raw bytes of a PHP `string` value, or returns `None` if
    /// this `zval` does not hold a non-null string.
    ///
    /// # Safety
    ///
    /// `self` must be a valid PHP `zval` whose `zend_string` remains live and
    /// unmodified for the lifetime of the returned slice.
    pub unsafe fn as_str(&self) -> Option<&[u8]> {
        // SAFETY: The type-tag and null checks prove the active union field is
        // a live zend_string whose buffer remains tied to this zval borrow.
        unsafe {
            if self.ztype() != 6 {
                return None;
            }

            let s = self.value.str;

            if s.is_null() {
                return None;
            }

            let len = (*s).len;
            let ptr = (*s).val.as_ptr().cast::<u8>();

            Some(std::slice::from_raw_parts(ptr, len))
        }
    }
}

#[doc(hidden)]
pub unsafe fn call_num_args(execute_data: *mut c_void) -> u32 {
    // SAFETY: The caller supplies a live PHP call frame with the Zend layout
    // encoded below, so the computed `This.u2.num_args` field is readable.
    unsafe {
        // num_args is in the This.u2 field of zend_execute_data.
        // This is a zval at offset 32 bytes (4 pointers) into the struct.
        // u2 is at offset 12 within the zval (after 8-byte value + 4-byte type_info).
        let ptr = (execute_data as *const u8).add(32 + 12) as *const u32;

        *ptr
    }
}

#[doc(hidden)]
pub unsafe fn call_arg_unchecked(
    execute_data: *mut c_void,
    n: usize,
) -> *mut zval {
    // SAFETY: The caller supplies a live PHP call frame and guarantees `n` is
    // within its reported argument count.
    unsafe {
        // ZEND_CALL_FRAME_SLOT = (sizeof(zend_execute_data) + 15) / 16 = 5
        // Args start at ((zval*)execute_data) + FRAME_SLOT + (n-1)
        let base = execute_data as *mut zval;

        base.add(5 + n - 1)
    }
}

#[doc(hidden)]
pub type ripht_array_visit_func = Option<
    unsafe extern "C" fn(
        key_kind: c_uchar,
        key: *const c_char,
        key_len: usize,
        index: u64,
        value: *const zval,
        ctx: *mut c_void,
    ) -> c_int,
>;

#[doc(hidden)]
pub type ripht_data_map_visit_func = Option<
    unsafe extern "C" fn(
        key: *const c_char,
        key_len: usize,
        value: *const zval,
        ctx: *mut c_void,
    ) -> c_int,
>;

#[doc(hidden)]
#[repr(C)]
pub struct HashTable {
    _opaque: [u8; 56],
}

#[doc(hidden)]
#[repr(C)]
pub struct zend_fcall_info_cache {
    _opaque: [u8; 40],
}

#[doc(hidden)]
#[repr(C)]
pub struct sapi_request_parse_body_options_cache_entry {
    pub set: bool,
    pub value: i64,
}

#[doc(hidden)]
#[repr(C)]
pub struct sapi_request_parse_body_context {
    pub throw_exceptions: bool,
    pub options_cache: [sapi_request_parse_body_options_cache_entry; 5],
}

#[doc(hidden)]
#[repr(C)]
pub struct zend_llist_element {
    pub next: *mut zend_llist_element,
    pub prev: *mut zend_llist_element,
    pub data: [c_char; 1],
}

#[doc(hidden)]
pub type llist_dtor_func_t = Option<unsafe extern "C" fn(*mut c_void)>;

#[doc(hidden)]
#[repr(C)]
pub struct zend_llist {
    pub head: *mut zend_llist_element,
    pub tail: *mut zend_llist_element,
    pub count: usize,
    pub size: usize,
    pub dtor: llist_dtor_func_t,
    pub persistent: u8,
    pub traverse_ptr: *mut zend_llist_element,
}

impl Default for zend_llist {
    fn default() -> Self {
        Self {
            head: std::ptr::null_mut(),
            tail: std::ptr::null_mut(),
            count: 0,
            size: 0,
            dtor: None,
            persistent: 0,
            traverse_ptr: std::ptr::null_mut(),
        }
    }
}

#[doc(hidden)]
pub type zif_handler = Option<
    unsafe extern "C" fn(execute_data: *mut c_void, return_value: *mut zval),
>;

#[doc(hidden)]
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct zend_function_entry {
    pub fname: *const c_char,
    pub handler: zif_handler,
    pub arg_info: *const c_void,
    pub num_args: u32,
    // `uint64_t` since PHP 8.6 (Zend/zend_API.h), which also widens the entry
    // stride from 48 to 56 bytes on 64-bit targets.
    #[cfg(not(php_8_6))]
    pub flags: u32,
    #[cfg(php_8_6)]
    pub flags: u64,
    pub frameless_function_infos: *const c_void,
    pub doc_comment: *const c_char,
}

// SAFETY: zend_function_entry is a read-only static table registered once at MINIT.
// The raw pointers within point to static data (function names, handler fns).
unsafe impl Sync for zend_function_entry {}
unsafe impl Send for zend_function_entry {}

#[doc(hidden)]
impl zend_function_entry {
    pub const fn end() -> Self {
        Self {
            fname: std::ptr::null(),
            handler: None,
            arg_info: std::ptr::null(),
            num_args: 0,
            flags: 0,
            frameless_function_infos: std::ptr::null(),
            doc_comment: std::ptr::null(),
        }
    }
}

/// One observed call, mirroring `ripht_trace_node` in `csrc/ripht_tracer.h`.
///
/// Unlike `zend_module_entry`, this layout is ours — declared in our own header
/// with no upstream drift — so mirroring it in Rust is safe. `ripht_tracer_node_size`
/// exists so a unit test can prove the two agree without booting PHP.
#[doc(hidden)]
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct ripht_trace_node {
    pub parent: i32,
    pub name: i32,
    pub started_ns: u64,
    pub elapsed_ns: u64,
    pub depth: u32,
    pub fiber: u32,
}

/// A name's extent within the contiguous byte arena.
#[doc(hidden)]
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct ripht_trace_name {
    pub offset: u32,
    pub len: u32,
}

/// PHP's module entry, kept deliberately opaque.
///
/// Rust never models this layout and never dereferences it. `STANDARD_MODULE_HEADER`
/// expands to compile-time macros, and a shifted field would not fail safely —
/// `zend_register_module_ex` validates only dependencies and duplicate names, so a
/// wrong layout is accepted and then called through. The entry is built in
/// `csrc/ripht_module.c` and reaches this crate only as a pointer.
#[doc(hidden)]
#[repr(C)]
pub struct zend_module_entry {
    _private: [u8; 0],
}

#[doc(hidden)]
#[repr(C)]
pub struct sapi_header_struct {
    pub header: *mut c_char,
    pub header_len: usize,
}

impl Default for sapi_header_struct {
    fn default() -> Self {
        Self {
            header: std::ptr::null_mut(),
            header_len: 0,
        }
    }
}

#[doc(hidden)]
#[repr(C)]
pub struct sapi_headers_struct {
    pub headers: zend_llist,
    pub http_response_code: c_int,
    pub send_default_content_type: u8,
    pub mimetype: *mut c_char,
    pub http_status_line: *mut c_char,
}

impl Default for sapi_headers_struct {
    fn default() -> Self {
        Self {
            headers: zend_llist::default(),
            http_response_code: 200,
            send_default_content_type: 0,
            mimetype: std::ptr::null_mut(),
            http_status_line: std::ptr::null_mut(),
        }
    }
}

#[doc(hidden)]
#[repr(C)]
pub struct sapi_request_info {
    pub request_method: *const c_char,
    pub query_string: *mut c_char,
    pub cookie_data: *mut c_char,
    pub content_length: i64,
    pub path_translated: *mut c_char,
    pub request_uri: *mut c_char,
    pub request_body: *mut c_void,
    pub content_type: *const c_char,
    pub headers_only: bool,
    pub no_headers: bool,
    pub headers_read: bool,
    pub post_entry: *mut c_void,
    pub content_type_dup: *mut c_char,
    pub auth_user: *mut c_char,
    pub auth_password: *mut c_char,
    pub auth_digest: *mut c_char,
    pub argv0: *mut c_char,
    #[cfg(not(php_8_6))]
    pub current_user: *mut c_char,
    #[cfg(not(php_8_6))]
    pub current_user_length: c_int,
    // A `zend_string` carrying its own length since PHP 8.6 (main/SAPI.h).
    #[cfg(php_8_6)]
    pub current_user: *mut zend_string,
    pub argc: c_int,
    pub argv: *mut *mut c_char,
    pub proto_num: c_int,
}

/// The pre-8.6 layout (main/SAPI.h).
#[doc(hidden)]
#[cfg(not(php_8_6))]
#[repr(C)]
pub struct sapi_globals_struct {
    pub server_context: *mut c_void,
    pub request_info: sapi_request_info,
    pub sapi_headers: sapi_headers_struct,
    pub read_post_bytes: i64,
    pub post_read: u8,
    pub headers_sent: u8,
    pub global_stat: zend_stat_t,
    pub default_mimetype: *mut c_char,
    pub default_charset: *mut c_char,
    pub rfc1867_uploaded_files: *mut HashTable,
    pub post_max_size: i64,
    pub options: c_int,
    pub sapi_started: bool,
    pub global_request_time: c_double,
    pub known_post_content_types: HashTable,
    pub callback_func: zval,
    pub fci_cache: zend_fcall_info_cache,
    pub request_parse_body_context: sapi_request_parse_body_context,
}

/// The PHP 8.6 layout (main/SAPI.h): the flag fields sit beside
/// `read_post_bytes`, and the header callback is a single
/// `zend_fcall_info_cache`.
#[doc(hidden)]
#[cfg(php_8_6)]
#[repr(C)]
pub struct sapi_globals_struct {
    pub server_context: *mut c_void,
    pub request_info: sapi_request_info,
    pub sapi_headers: sapi_headers_struct,
    pub read_post_bytes: i64,
    // C `bool` in the header; `u8` has the same size and ABI, so callers read
    // both layouts alike.
    pub post_read: u8,
    pub headers_sent: u8,
    pub sapi_started: bool,
    pub options: c_int,
    pub global_stat: zend_stat_t,
    pub default_mimetype: *mut c_char,
    pub default_charset: *mut c_char,
    pub rfc1867_uploaded_files: *mut HashTable,
    pub post_max_size: i64,
    pub global_request_time: c_double,
    pub known_post_content_types: HashTable,
    pub send_header_fcc: zend_fcall_info_cache,
    pub request_parse_body_context: sapi_request_parse_body_context,
}

#[doc(hidden)]
#[repr(C)]
pub struct sapi_module_struct {
    pub name: *mut c_char,
    pub pretty_name: *mut c_char,
    pub startup: Option<unsafe extern "C" fn(*mut sapi_module_struct) -> c_int>,
    pub shutdown:
        Option<unsafe extern "C" fn(*mut sapi_module_struct) -> c_int>,
    pub activate: Option<unsafe extern "C" fn() -> c_int>,
    pub deactivate: Option<unsafe extern "C" fn() -> c_int>,
    pub ub_write: Option<unsafe extern "C" fn(*const c_char, usize) -> usize>,
    pub flush: Option<unsafe extern "C" fn(*mut c_void)>,
    pub get_stat: Option<unsafe extern "C" fn() -> *mut zend_stat_t>,
    pub getenv:
        Option<unsafe extern "C" fn(*const c_char, usize) -> *mut c_char>,
    pub sapi_error: Option<unsafe extern "C" fn(c_int, *const c_char, ...)>,
    pub header_handler: Option<
        unsafe extern "C" fn(
            *mut sapi_header_struct,
            c_int,
            *mut sapi_headers_struct,
        ) -> c_int,
    >,
    pub send_headers:
        Option<unsafe extern "C" fn(*mut sapi_headers_struct) -> c_int>,
    pub send_header:
        Option<unsafe extern "C" fn(*mut sapi_header_struct, *mut c_void)>,
    pub read_post: Option<unsafe extern "C" fn(*mut c_char, usize) -> usize>,
    pub read_cookies: Option<unsafe extern "C" fn() -> *mut c_char>,
    pub register_server_variables: Option<unsafe extern "C" fn(*mut zval)>,
    pub log_message: Option<unsafe extern "C" fn(*const c_char, c_int)>,
    pub get_request_time: Option<unsafe extern "C" fn(*mut c_double) -> c_int>,
    pub terminate_process: Option<unsafe extern "C" fn()>,
    pub php_ini_path_override: *mut c_char,
    pub default_post_reader: Option<unsafe extern "C" fn()>,
    pub treat_data: Option<unsafe extern "C" fn(c_int, *mut c_char, *mut zval)>,
    pub executable_location: *mut c_char,
    pub php_ini_ignore: c_int,
    pub php_ini_ignore_cwd: c_int,
    pub get_fd: Option<unsafe extern "C" fn(*mut c_int) -> c_int>,
    pub force_http_10: Option<unsafe extern "C" fn() -> c_int>,
    pub get_target_uid: Option<unsafe extern "C" fn(*mut uid_t) -> c_int>,
    pub get_target_gid: Option<unsafe extern "C" fn(*mut gid_t) -> c_int>,
    pub input_filter: Option<
        unsafe extern "C" fn(
            c_int,
            *const c_char,
            *mut *mut c_char,
            usize,
            *mut usize,
        ) -> c_uint,
    >,
    pub ini_defaults: Option<unsafe extern "C" fn(*mut HashTable)>,
    pub phpinfo_as_text: c_int,
    pub ini_entries: *const c_char,
    pub additional_functions: *const zend_function_entry,
    pub input_filter_init: Option<unsafe extern "C" fn() -> c_uint>,
    #[cfg(php_8_5)]
    pub pre_request_init: Option<unsafe extern "C" fn() -> c_int>,
}

impl Default for sapi_module_struct {
    fn default() -> Self {
        Self {
            name: std::ptr::null_mut(),
            pretty_name: std::ptr::null_mut(),
            startup: None,
            shutdown: None,
            activate: None,
            deactivate: None,
            ub_write: None,
            flush: None,
            get_stat: None,
            getenv: None,
            sapi_error: None,
            header_handler: None,
            send_headers: None,
            send_header: None,
            read_post: None,
            read_cookies: None,
            register_server_variables: None,
            log_message: None,
            get_request_time: None,
            terminate_process: None,
            php_ini_path_override: std::ptr::null_mut(),
            default_post_reader: None,
            treat_data: None,
            executable_location: std::ptr::null_mut(),
            php_ini_ignore: 0,
            php_ini_ignore_cwd: 0,
            get_fd: None,
            force_http_10: None,
            get_target_uid: None,
            get_target_gid: None,
            input_filter: None,
            ini_defaults: None,
            phpinfo_as_text: 0,
            ini_entries: std::ptr::null(),
            additional_functions: std::ptr::null(),
            input_filter_init: None,
            #[cfg(php_8_5)]
            pre_request_init: None,
        }
    }
}

#[doc(hidden)]
#[repr(C)]
#[derive(Copy, Clone)]
pub struct zend_stream {
    pub handle: *mut c_void,
    pub isatty: c_int,
    pub reader: *mut c_void,
    pub fsizer: *mut c_void,
    pub closer: *mut c_void,
}

#[doc(hidden)]
#[repr(C)]
#[derive(Copy, Clone)]
pub union zend_file_handle_union {
    pub fp: *mut c_void,
    pub stream: zend_stream,
}

#[doc(hidden)]
#[repr(C)]
pub struct zend_file_handle {
    pub handle: zend_file_handle_union,
    pub filename: *mut c_void,
    pub opened_path: *mut c_void,
    pub handle_type: u8,
    pub primary_script: u8,
    pub in_list: u8,
    _padding: [u8; 5],
    pub buf: *mut c_char,
    pub len: usize,
}

impl Default for zend_file_handle {
    fn default() -> Self {
        Self {
            handle: zend_file_handle_union {
                fp: std::ptr::null_mut(),
            },
            filename: std::ptr::null_mut(),
            opened_path: std::ptr::null_mut(),
            handle_type: ZEND_HANDLE_FILENAME,
            primary_script: 0,
            in_list: 0,
            _padding: [0; 5],
            buf: std::ptr::null_mut(),
            len: 0,
        }
    }
}

/// Reference-count and type-flags header shared by heap-allocated Zend values
/// such as [`zend_string`].
#[repr(C)]
pub struct zend_refcounted_h {
    /// Current Zend reference count for this allocation.
    pub refcount: u32,
    /// Packed Zend GC type tag and flags.
    pub type_info: u32,
}

/// PHP's variable-length binary-safe string allocation (`zend_string`),
/// returned as a raw pointer by [`native::zend_string`](crate::native::zend_string).
///
/// PHP strings store their byte length explicitly alongside a trailing NUL
/// terminator, so they may contain embedded NUL bytes.
#[repr(C)]
pub struct zend_string {
    /// Zend reference-count header.
    pub gc: zend_refcounted_h,
    /// Cached hash value (`0` until computed by PHP).
    pub h: u64,
    /// Length of the string in bytes, excluding the trailing NUL byte.
    pub len: usize,
    /// Flexible trailing byte buffer (`len + 1` bytes, NUL-terminated).
    pub val: [c_char; 1],
}

// SAFETY: zend_string is variable-length (val extends past the struct).
// Allocate with emalloc(_ZSTR_STRUCT_SIZE(len)), then memcpy.
#[doc(hidden)]
pub const GC_STRING: u32 = 6;

#[doc(hidden)]
pub unsafe fn zend_string_init_rust(s: &[u8]) -> *mut zend_string {
    // SAFETY: The caller guarantees PHP's allocator is initialized. `emalloc`
    // returns storage for the computed variable-length string, and the source
    // slice remains live through the non-overlapping copy.
    unsafe {
        let struct_size = std::mem::size_of::<zend_string>() - 1 + s.len() + 1;
        let aligned = (struct_size + 7) & !7;
        let ptr = ripht_sapi_emalloc(aligned) as *mut zend_string;

        (*ptr).gc.refcount = 1;
        (*ptr).gc.type_info = GC_STRING | (1 << 8);
        (*ptr).h = 0;
        (*ptr).len = s.len();

        std::ptr::copy_nonoverlapping(
            s.as_ptr(),
            (*ptr).val.as_mut_ptr().cast(),
            s.len(),
        );
        *((*ptr)
            .val
            .as_mut_ptr()
            .add(s.len())) = 0;

        ptr
    }
}

/// Pattern registration outcomes, mirroring `csrc/ripht_tracer.h`. Any other
/// value, `RIPHT_TRACE_PATTERN_MALFORMED` (0) among them, is a malformed
/// pattern.
///
/// Malformed and full are distinct because they are different problems with
/// different fixes: one names a pattern the author must correct, the other
/// names a ceiling the author must work within. The pattern was accepted.
#[doc(hidden)]
pub const RIPHT_TRACE_PATTERN_ADDED: c_int = 1;
/// Mirrors `RIPHT_TRACE_TYPE_ARGUMENTS` in `ripht_tracer.h`.
#[doc(hidden)]
pub const RIPHT_TRACE_TYPE_ARGUMENTS: usize = 8;
/// Mirrors `RIPHT_TRACE_TYPE_CLASSES` in `ripht_tracer.h`.
#[doc(hidden)]
pub const RIPHT_TRACE_TYPE_CLASSES: usize = 4;
/// Mirrors `RIPHT_TRACE_TYPE_OVERFLOWED` in `ripht_tracer.h`.
#[doc(hidden)]
pub const RIPHT_TRACE_TYPE_OVERFLOWED: u16 = 0x8000;
/// The list already holds [`crate::MAX_TRACE_PATTERNS`].
#[doc(hidden)]
pub const RIPHT_TRACE_PATTERN_FULL: c_int = 2;

/// `ripht_sapi_execution_time_remaining` found no timeout set.
#[doc(hidden)]
pub const RIPHT_EXECUTION_TIME_UNLIMITED: c_int = 0;
/// `ripht_sapi_execution_time_remaining` wrote a reading, which is zero when
/// the timeout has expired or its state cannot be read.
#[doc(hidden)]
pub const RIPHT_EXECUTION_TIME_LIMITED: c_int = 1;

/// `ripht_throw_*` statuses, mirroring the `RIPHT_THROW_*` defines in
/// `csrc/ripht_throw.c`. Any other value, `RIPHT_THROW_NOT_RAISED` (0) among
/// them, means nothing was thrown. The requested exception was thrown.
#[doc(hidden)]
pub const RIPHT_THROW_RAISED: c_int = 1;
/// The named class is not an instantiable `Throwable`; `Error` was thrown.
#[doc(hidden)]
pub const RIPHT_THROW_NOT_THROWABLE: c_int = 2;
/// The named class's constructor cannot take `(string, int)`; `Error` was
/// thrown.
#[doc(hidden)]
pub const RIPHT_THROW_CONSTRUCTOR_INCOMPATIBLE: c_int = 3;
/// The named class's constructor threw; its exception was thrown instead.
#[doc(hidden)]
pub const RIPHT_THROW_CONSTRUCTOR_THREW: c_int = 4;
/// The named class's constructor is not public; `Error` was thrown.
#[doc(hidden)]
pub const RIPHT_THROW_CONSTRUCTOR_NOT_PUBLIC: c_int = 5;

/// `ripht_sapi_layout` selectors, mirroring the `RIPHT_LAYOUT_*` defines in
/// `csrc/ripht_sapi_shim.c`.
#[doc(hidden)]
#[cfg(test)]
pub const RIPHT_LAYOUT_SAPI_GLOBALS_SIZE: c_int = 0;
#[doc(hidden)]
#[cfg(test)]
pub const RIPHT_LAYOUT_GLOBAL_STAT_OFFSET: c_int = 1;
#[doc(hidden)]
#[cfg(test)]
pub const RIPHT_LAYOUT_DEFAULT_MIMETYPE_OFFSET: c_int = 2;
#[doc(hidden)]
#[cfg(test)]
pub const RIPHT_LAYOUT_STAT_SIZE: c_int = 3;
#[doc(hidden)]
#[cfg(test)]
pub const RIPHT_LAYOUT_STAT_ALIGN: c_int = 4;
#[doc(hidden)]
#[cfg(test)]
pub const RIPHT_LAYOUT_FUNCTION_ENTRY_SIZE: c_int = 5;
#[doc(hidden)]
#[cfg(test)]
pub const RIPHT_LAYOUT_FUNCTION_ENTRY_HANDLER_OFFSET: c_int = 6;
#[doc(hidden)]
#[cfg(test)]
pub const RIPHT_LAYOUT_FUNCTION_ENTRY_ARG_INFO_OFFSET: c_int = 7;
#[doc(hidden)]
#[cfg(test)]
pub const RIPHT_LAYOUT_FUNCTION_ENTRY_NUM_ARGS_OFFSET: c_int = 8;
#[doc(hidden)]
#[cfg(test)]
pub const RIPHT_LAYOUT_FUNCTION_ENTRY_FLAGS_OFFSET: c_int = 9;
#[doc(hidden)]
#[cfg(test)]
pub const RIPHT_LAYOUT_FUNCTION_ENTRY_FRAMELESS_OFFSET: c_int = 10;
#[doc(hidden)]
#[cfg(test)]
pub const RIPHT_LAYOUT_FUNCTION_ENTRY_DOC_COMMENT_OFFSET: c_int = 11;

// SAFETY: These declarations match the linked PHP and Ripht C shim headers;
// callers uphold each function's pointer and engine-lifecycle contracts.
unsafe extern "C" {
    /// Ripht's module entry, for `php_module_startup`'s `additional_module`.
    ///
    /// Points at a file-scope `static` in `csrc/ripht_module.c` with process
    /// lifetime. PHP stores this pointer in the module registry and writes
    /// `module_started`, `module_number` and `type` back through it, so it must
    /// be neither const nor a temporary.
    #[doc(hidden)]
    pub fn ripht_sapi_module_entry() -> *mut zend_module_entry;

    /// How many times the module's MINIT has run. Zero before boot, one after.
    #[doc(hidden)]
    pub fn ripht_sapi_minit_calls() -> c_int;

    /// The 1-based position, in the configured class table, of the class MINIT
    /// refused because its name was already declared, or 0 when every class
    /// registered.
    #[doc(hidden)]
    pub fn ripht_native_class_refused() -> usize;

    /// Whether the compiler's class table holds a class named `name` (`len`
    /// bytes, ASCII case-insensitive, no leading `\`). Valid from module
    /// startup on; must run inside a startup hook or an engine entry.
    #[doc(hidden)]
    pub fn ripht_class_declared(name: *const c_char, len: usize) -> c_int;

    /// The handler of the internal PHP function registered under `name`, or
    /// `None` when no internal function has that name.
    ///
    /// `name` need not be nul-terminated: `len` bytes are read. The lookup is
    /// ASCII case-insensitive and reads `CG(function_table)`, so it is valid
    /// from module startup onward, before any request exists. Must run inside
    /// an engine entry.
    #[doc(hidden)]
    pub fn ripht_sapi_function_handler(
        name: *const c_char,
        len: usize,
    ) -> zif_handler;

    /// Asks MINIT to take a reserved function slot for owned natives. Must be
    /// called before `php_module_startup`.
    #[doc(hidden)]
    pub fn ripht_native_slot_request(wanted: c_int);

    /// The reserved function slot MINIT took, or -1 when none was requested
    /// or `zend_get_resource_handle` had none left.
    #[doc(hidden)]
    pub fn ripht_native_slot_index() -> c_int;

    /// The `zif_handler` every owned native registers with. The C selector is
    /// required because Zend uses `__vectorcall` for the handler on MSVC,
    /// which Rust cannot name directly.
    #[doc(hidden)]
    pub fn ripht_owned_trampoline_handler() -> zif_handler;

    /// Writes `closure` into the reserved slot of the owned native named
    /// `name` (`len` bytes, ASCII case-insensitive), a method of the class
    /// `class_name` (`class_len` bytes) when that is not null. Returns 1 when
    /// written, 0 when no function or class has that name, and -1 when no
    /// slot was taken or the name belongs to a function with another handler.
    /// Valid once `additional_functions` are registered: Ripht calls it from
    /// the post-startup callback its MINIT chains.
    #[doc(hidden)]
    pub fn ripht_bind_owned_function(
        class_name: *const c_char,
        class_len: usize,
        name: *const c_char,
        len: usize,
        closure: *const c_void,
    ) -> c_int;

    /// The `zif_handler` every raw native registers with: it calls the Rust
    /// handler in the function's reserved slot, then re-raises a fatal error
    /// the handler latched.
    #[doc(hidden)]
    pub fn ripht_raw_trampoline_handler() -> zif_handler;

    /// Writes `handler` into the reserved slot of the raw native named `name`
    /// (`len` bytes, ASCII case-insensitive), a static method of the class
    /// `class_name` when that is not null, with the answers of
    /// [`ripht_bind_owned_function`].
    #[doc(hidden)]
    pub fn ripht_bind_raw_function(
        class_name: *const c_char,
        class_len: usize,
        name: *const c_char,
        len: usize,
        handler: crate::sapi::native::Handler,
    ) -> c_int;

    /// The state slot of `$this` in the call `execute_data`, or null when
    /// `$this` is not an object of an instantiable owned class. The slot lives
    /// as long as the object, which the call frame holds.
    #[doc(hidden)]
    pub fn ripht_native_this_state(
        execute_data: *mut c_void,
    ) -> *mut *mut c_void;

    /// The name of the class declaring the active method (`len` bytes), or
    /// null for a function. Must run inside the call `execute_data`.
    #[doc(hidden)]
    pub fn ripht_call_scope_name(
        execute_data: *mut c_void,
        len: *mut usize,
    ) -> *const c_char;

    /// Records on Windows that PHP is about to arm its timeout, which
    /// [`ripht_sapi_execution_time_remaining`] counts from. Must run on the
    /// engine's thread.
    #[doc(hidden)]
    pub fn ripht_sapi_timeout_arming();

    /// [`ripht_sapi_timeout_arming`] for the script about to run, when
    /// `max_input_time` makes PHP arm the timeout for it. Must run inside an
    /// engine entry.
    #[doc(hidden)]
    pub fn ripht_sapi_script_arming();

    /// What remains of the timeout timer PHP armed for `max_execution_time`.
    ///
    /// Writes microseconds through `microseconds` and returns
    /// [`RIPHT_EXECUTION_TIME_LIMITED`], or returns
    /// [`RIPHT_EXECUTION_TIME_UNLIMITED`] when no timeout is set. The reading
    /// is zero when the timeout has expired and also when the build's timer
    /// configuration is not one the shim can read, so callers bounding a wait
    /// by it fail closed. `microseconds` must be valid for one `u64` write.
    /// Must run inside an engine entry.
    #[doc(hidden)]
    pub fn ripht_sapi_execution_time_remaining(microseconds: *mut u64)
    -> c_int;

    #[doc(hidden)]
    pub(super) fn ripht_parse_native_arguments(
        execute_data: *mut c_void,
        parameters: *const super::native::ArgInfo,
        count: u32,
    ) -> bool;

    /// Throws `TypeError` for argument `arg_num` of the active native:
    /// `…(): Argument #n ($name) must be of type <expected>, <given> given`.
    ///
    /// `arg` must point at that argument's zval in the active frame. Every
    /// `ripht_throw_*` function must run inside a native callback's engine
    /// entry, with the native's own frame current, and returns one of the
    /// `RIPHT_THROW_*` statuses below. A pending exception becomes the new
    /// one's `previous`; a pending exit makes it throw nothing.
    #[doc(hidden)]
    pub fn ripht_throw_argument_type_error(
        arg_num: u32,
        expected: *const c_char,
        expected_len: usize,
        arg: *const zval,
        code: i64,
    ) -> c_int;

    /// Throws `ValueError`: `…(): Argument #n ($name) <message>`.
    #[doc(hidden)]
    pub fn ripht_throw_argument_value_error(
        arg_num: u32,
        message: *const c_char,
        len: usize,
        code: i64,
    ) -> c_int;

    /// Throws `ArgumentCountError` for exactly `expected` arguments.
    #[doc(hidden)]
    pub fn ripht_throw_argument_count_error(expected: u32, code: i64) -> c_int;

    /// Throws for argument `arg_num`, read but not passed: a count error when
    /// fewer than the required arguments were passed, otherwise
    /// `…(): Argument #n ($name) not passed`.
    #[doc(hidden)]
    pub fn ripht_throw_missing_argument(arg_num: u32, code: i64) -> c_int;

    /// Throws `TypeError`, `ValueError`, or `Error` (`kind` 0, 1, 2) with
    /// `message`.
    #[doc(hidden)]
    pub fn ripht_throw_message(
        kind: c_int,
        message: *const c_char,
        len: usize,
        code: i64,
    ) -> c_int;

    /// Throws an instance of the class named by `class_name`, looked up
    /// without autoloading and constructed with `(message, code)`, or `Error`
    /// when that is impossible.
    #[doc(hidden)]
    pub fn ripht_throw_named(
        class_name: *const c_char,
        class_len: usize,
        message: *const c_char,
        len: usize,
        code: i64,
    ) -> c_int;

    /// Asks MINIT to register the function tracer.
    ///
    /// Must be called before `php_module_startup`, because MINIT runs inside it
    /// and `zend_observer_fcall_register` is legal nowhere else. A process that
    /// starts without the capability cannot gain it later.
    #[doc(hidden)]
    pub fn ripht_tracer_set_capability(enabled: c_int);

    /// Replaces nothing; parses and stores one pattern. Returns 0 if refused.
    /// Returns one of the `RIPHT_TRACE_PATTERN_*` outcomes below.
    #[doc(hidden)]
    pub fn ripht_tracer_add_pattern(kind: c_int, text: *const c_char) -> c_int;

    /// Empties both pattern lists.
    #[doc(hidden)]
    pub fn ripht_tracer_clear_patterns();

    /// Arms or disarms recording. Read in the init handler, never in `begin`.
    #[doc(hidden)]
    pub fn ripht_tracer_set_enabled(enabled: c_int);

    /// The matcher, with `zend_string` deliberately absent so the selection
    /// contract is testable without booting PHP. `scope` may be null.
    ///
    /// Reached only from unit tests: the engine calls the C-side matcher
    /// directly from its init handler, which is the whole point of splitting it
    /// out. Exposed here so the contract can be asserted without an engine.
    #[doc(hidden)]
    #[cfg(test)]
    pub fn ripht_tracer_selects(
        scope: *const c_char,
        scope_len: usize,
        method: *const c_char,
        method_len: usize,
    ) -> c_int;

    /// Starts a trace session whose storage cannot exceed `max_nodes`.
    #[doc(hidden)]
    pub fn ripht_tracer_session_begin_limited(max_nodes: u32) -> u64;

    /// Closes and detaches one session. Non-zero only on the first finish.
    #[doc(hidden)]
    pub fn ripht_tracer_session_finish(id: u64) -> c_int;

    /// Releases one session after its data has been copied. Non-zero only
    /// when the opaque token named a live session.
    #[doc(hidden)]
    pub fn ripht_tracer_session_release(id: u64) -> c_int;

    /// Borrows a completed session's nodes until release.
    #[doc(hidden)]
    pub fn ripht_tracer_session_nodes(
        id: u64,
        out: *mut *const ripht_trace_node,
    ) -> i32;

    /// Borrows a completed session's name storage until release.
    #[doc(hidden)]
    pub fn ripht_tracer_session_names(
        id: u64,
        arena: *mut *const c_char,
        table: *mut *const ripht_trace_name,
    ) -> i32;

    #[doc(hidden)]
    pub fn ripht_tracer_session_dropped(id: u64) -> u64;
    #[doc(hidden)]
    pub fn ripht_tracer_session_calls(id: u64) -> u64;
    #[doc(hidden)]
    pub fn ripht_tracer_session_unbalanced(id: u64) -> u64;
    #[doc(hidden)]
    pub fn ripht_tracer_session_started_unix_ns(id: u64) -> u64;
    #[doc(hidden)]
    pub fn ripht_tracer_set_capture_types(enabled: c_int);
    #[doc(hidden)]
    pub fn ripht_tracer_session_types(
        id: u64,
        kinds: *mut *const u16,
        classes: *mut *const u16,
    ) -> i32;
    #[doc(hidden)]
    pub fn ripht_tracer_session_classes(
        id: u64,
        arena: *mut *const c_char,
        table: *mut *const ripht_trace_name,
    ) -> i32;

    #[doc(hidden)]
    pub fn ripht_tracer_active_session() -> u64;
    #[doc(hidden)]
    pub fn ripht_tracer_active_fiber() -> u32;

    /// Releases every live trace session. Recovery-only: normal execution
    /// releases one completed session at its request boundary.
    #[doc(hidden)]
    pub fn ripht_tracer_reset();
    #[doc(hidden)]
    pub fn ripht_tracer_forget_request_fibers();

    /// Lowers the ceiling on interned names in test-hook builds.
    #[doc(hidden)]
    #[cfg(feature = "tracer-test-hooks")]
    pub fn ripht_tracer_set_name_limit(limit: u32);

    /// The pattern ceiling the matcher enforces, for the Rust mirror to
    /// assert against.
    #[doc(hidden)]
    #[cfg(test)]
    pub fn ripht_tracer_max_patterns() -> u32;

    /// The bytes available to one parsed pattern segment, including its
    /// terminator, for the Rust mirror to assert against.
    #[doc(hidden)]
    #[cfg(test)]
    pub fn ripht_tracer_pattern_segment_capacity() -> u32;

    /// Layout self-checks, so the Rust mirrors can be asserted without PHP.
    /// Test-only by design; nothing in the hot path consults them.
    #[doc(hidden)]
    #[cfg(test)]
    pub fn ripht_tracer_node_size() -> usize;
    /// See [`ripht_tracer_node_size`].
    #[doc(hidden)]
    #[cfg(test)]
    pub fn ripht_tracer_name_size() -> usize;

    /// The C compiler's `sizeof`/`offsetof`/`_Alignof` for one
    /// `RIPHT_LAYOUT_*` selector, or 0 for an unknown one. Test-only, like the
    /// tracer checks above: it proves the `sapi_globals_struct`,
    /// `zend_stat_t`, and `zend_function_entry` mirrors on a host where
    /// bindgen cannot run or cannot lay a structure out.
    #[doc(hidden)]
    #[cfg(test)]
    pub fn ripht_sapi_layout(which: c_int) -> usize;

    /// Non-zero once the tracer's observer is registered.
    ///
    /// Compared against the requested capability after startup: a module can be
    /// refused without `php_module_startup` failing, and the only symptom would
    /// otherwise be a tracer that silently never records.
    #[doc(hidden)]
    pub fn ripht_tracer_registered() -> c_int;

    #[doc(hidden)]
    pub fn sapi_startup(sapi_module: *mut sapi_module_struct);
    #[doc(hidden)]
    pub fn sapi_shutdown();
    #[doc(hidden)]
    pub fn php_module_startup(
        sapi_module: *mut sapi_module_struct,
        additional_module: *mut zend_module_entry,
    ) -> c_int;
    #[doc(hidden)]
    pub fn php_module_shutdown();
    #[doc(hidden)]
    pub fn php_request_startup() -> c_int;
    #[doc(hidden)]
    pub fn php_request_shutdown(dummy: *mut c_void);
    #[doc(hidden)]
    pub fn php_execute_script(primary_file: *mut zend_file_handle) -> bool;
    #[doc(hidden)]
    pub fn ripht_sapi_execute_inline(
        source: *const c_char,
        length: usize,
    ) -> c_int;
    #[doc(hidden)]
    pub fn ripht_sapi_execute_stdin() -> c_int;
    #[doc(hidden)]
    pub fn ripht_sapi_lint_file(path: *const c_char) -> c_int;
    #[doc(hidden)]
    pub fn ripht_sapi_lint_stdin() -> c_int;
    /// php -w on `path`, or on stdin when null.
    #[doc(hidden)]
    pub fn ripht_sapi_strip(path: *const c_char) -> c_int;
    /// php -s on `path`, or on stdin when null.
    #[doc(hidden)]
    pub fn ripht_sapi_highlight(path: *const c_char) -> c_int;
    /// php -B/-R/-F/-E; absent parts are null.
    #[doc(hidden)]
    pub fn ripht_sapi_process_stdin(
        begin: *const c_char,
        begin_len: usize,
        run: *const c_char,
        run_len: usize,
        file: *const c_char,
        end: *const c_char,
        end_len: usize,
    ) -> c_int;
    /// php -S's router as the primary script; true when it returned false.
    #[doc(hidden)]
    pub fn ripht_sapi_execute_router(router: *const c_char) -> bool;
    /// php -a in the current request; -5 without a shell.
    #[doc(hidden)]
    pub fn ripht_sapi_interactive() -> c_int;
    /// Whether readline installed php's interactive shell.
    #[doc(hidden)]
    pub fn ripht_sapi_has_interactive_shell() -> bool;
    /// php -e: extended statement information from here on.
    #[doc(hidden)]
    pub fn ripht_sapi_extended_info();
    #[doc(hidden)]
    pub fn ripht_sapi_print_info() -> c_int;
    #[doc(hidden)]
    pub fn ripht_sapi_ini_default(
        configuration_hash: *mut c_void,
        key: *const c_char,
        key_len: usize,
        value: *const c_char,
        value_len: usize,
    );
    #[doc(hidden)]
    pub fn ripht_sapi_print_version() -> c_int;
    #[doc(hidden)]
    pub fn ripht_sapi_print_ini_config() -> c_int;
    #[doc(hidden)]
    pub fn ripht_sapi_print_ini_diff() -> c_int;
    #[doc(hidden)]
    pub fn ripht_sapi_print_modules() -> c_int;
    #[doc(hidden)]
    pub fn ripht_sapi_print_module_info(
        name: *const c_char,
        length: usize,
    ) -> c_int;
    #[doc(hidden)]
    pub fn ripht_php_sapi_exit_status() -> c_int;
    #[doc(hidden)]
    pub fn ripht_sapi_shutdown_failed_request();
    /// Whether a fatal error raised under a guarded call is waiting to be
    /// re-raised (`csrc/ripht_bailout.h`).
    #[doc(hidden)]
    pub fn ripht_bailout_latched() -> bool;
    #[doc(hidden)]
    pub fn ripht_bailout_clear();
    /// `php_register_variable_safe` with a fatal error latched, not raised.
    #[doc(hidden)]
    pub fn ripht_sapi_register_variable(
        name: *const c_char,
        value: *const c_char,
        value_len: usize,
        track_vars_array: *mut zval,
    );
    /// `php_output_end_all` and `sapi_send_headers` with a fatal error
    /// latched; `false` when one is.
    #[doc(hidden)]
    pub fn ripht_sapi_finish_output() -> bool;
    /// `zend_alter_ini_entry_chars` at runtime, for user and system settings,
    /// with a fatal error latched, not raised, and fiber switches blocked.
    #[doc(hidden)]
    pub fn ripht_sapi_change_ini_entry(
        name: *mut zend_string,
        value: *const c_char,
        value_len: usize,
    ) -> c_int;
    #[doc(hidden)]
    pub fn ripht_sapi_ub_write_entry(str: *const c_char, len: usize) -> usize;
    /// Sets up how the next request registers `$argv` and `$_SERVER`: as
    /// php-cli does when `cli` is nonzero, as a web SAPI does otherwise.
    #[doc(hidden)]
    pub fn ripht_sapi_prepare_request_globals(cli: c_int);
    /// `php_import_environment_variables` into `$_SERVER`, with a fatal error
    /// latched, not raised.
    #[doc(hidden)]
    pub fn ripht_sapi_import_environment(track_vars_array: *mut zval);
    #[doc(hidden)]
    pub fn ripht_sapi_flush_entry(server_context: *mut c_void);
    #[doc(hidden)]
    pub fn ripht_sapi_register_server_variables_entry(
        track_vars_array: *mut zval,
    );
    /// The functions Ripht registers itself, ending in `ZEND_FE_END`.
    #[doc(hidden)]
    pub fn ripht_builtin_function_entries() -> *const zend_function_entry;
    /// php-cli's `dl` and process-title functions, ending in `ZEND_FE_END`.
    #[doc(hidden)]
    pub fn ripht_cli_function_entries() -> *const zend_function_entry;
    /// The path `PHP_BINARY` reads as given, published from MINIT; set before
    /// module startup, with process lifetime.
    #[doc(hidden)]
    pub fn ripht_sapi_set_php_binary(path: *const c_char);
    /// Whether each request defines `PHP_CLI_PROCESS_TITLE`.
    #[doc(hidden)]
    pub fn ripht_cli_request_constants(enabled: c_int);
    /// Hands php-src's ps_title.c the process's argv once; whether the process
    /// title can be set.
    #[doc(hidden)]
    pub fn ripht_sapi_capture_process_title() -> bool;
    #[doc(hidden)]
    pub fn ripht_sapi_signal_startup();
    /// Whether `session.upload_progress.enabled` is on; false without the
    /// session extension. Call once PHP has started.
    #[doc(hidden)]
    pub fn ripht_sapi_session_upload_progress_enabled() -> bool;
    /// Whether PHP reads `line`, one `name=value` startup entry of `length`
    /// bytes, and then the entry after it; call once PHP has started.
    #[doc(hidden)]
    pub fn ripht_sapi_reads_ini_entry(
        line: *const c_char,
        length: usize,
    ) -> bool;

    /// Sets `name` to `value`, or removes it when `value` is null, in the C
    /// runtime's environment and the process environment. Both strings are
    /// nul-terminated UTF-16.
    #[doc(hidden)]
    #[cfg(windows)]
    pub fn ripht_sapi_crt_setenv(name: *const u16, value: *const u16) -> c_int;
    #[doc(hidden)]
    pub fn ripht_php_sapi_reset_exit_status();
    #[doc(hidden)]
    pub fn ripht_sapi_error_shim(
        error_type: c_int,
        error_msg: *const c_char,
        ...
    );
    /// The SAPI's INI defaults, installed as `sapi_module.ini_defaults`.
    ///
    /// PHP calls it once, from `php_init_config`, with the persistent
    /// configuration hash before php.ini and `sapi_module.ini_entries` are
    /// parsed into that hash, so both override what it stores. Pure C.
    #[doc(hidden)]
    pub fn ripht_sapi_ini_defaults(configuration_hash: *mut HashTable);
    #[doc(hidden)]
    pub fn ripht_sapi_register_cli_file_handles();
    #[doc(hidden)]
    pub fn ripht_sapi_set_skip_shebang(skip: u8);
    #[doc(hidden)]
    pub fn ripht_sapi_disable_script_chdir();
    #[doc(hidden)]
    pub fn ripht_sapi_refresh_stack_limits();
    #[doc(hidden)]
    pub fn ripht_zval_type(value: *const zval) -> u32;
    #[doc(hidden)]
    pub fn ripht_zval_long(value: *const zval) -> i64;
    #[doc(hidden)]
    pub fn ripht_zval_double(value: *const zval) -> f64;
    #[doc(hidden)]
    pub fn ripht_zval_string_ptr(value: *const zval) -> *const c_char;
    #[doc(hidden)]
    pub fn ripht_zval_string_len(value: *const zval) -> usize;
    #[doc(hidden)]
    pub fn ripht_array_len(value: *const zval) -> u32;
    #[doc(hidden)]
    pub fn ripht_array_is_list(value: *const zval) -> c_int;
    #[doc(hidden)]
    pub fn ripht_array_visit(
        value: *const zval,
        visit: ripht_array_visit_func,
        ctx: *mut c_void,
    ) -> c_int;
    #[doc(hidden)]
    pub fn ripht_data_map_is_exact(value: *const zval) -> c_int;
    #[doc(hidden)]
    pub fn ripht_data_map_len(value: *const zval) -> u32;
    #[doc(hidden)]
    pub fn ripht_data_map_visit(
        value: *const zval,
        visit: ripht_data_map_visit_func,
        ctx: *mut c_void,
    ) -> c_int;
    #[doc(hidden)]
    pub fn ripht_array_init(value: *mut zval, capacity: u32) -> c_int;
    #[doc(hidden)]
    pub fn ripht_data_map_init(value: *mut zval, capacity: u32) -> c_int;
    #[doc(hidden)]
    pub fn ripht_zval_set_null(value: *mut zval);
    #[doc(hidden)]
    pub fn ripht_zval_set_bool(value: *mut zval, enabled: u8);
    #[doc(hidden)]
    pub fn ripht_zval_set_long(value: *mut zval, number: i64);
    #[doc(hidden)]
    pub fn ripht_zval_set_double(value: *mut zval, number: f64);
    #[doc(hidden)]
    pub fn ripht_zval_set_stringl(
        value: *mut zval,
        bytes: *const c_char,
        len: usize,
    );
    #[doc(hidden)]
    pub fn ripht_array_add_next_zval(
        array: *mut zval,
        value: *mut zval,
    ) -> c_int;
    #[doc(hidden)]
    pub fn ripht_array_add_index_zval(
        array: *mut zval,
        index: u64,
        value: *mut zval,
    ) -> c_int;
    #[doc(hidden)]
    pub fn ripht_array_add_assoc_zval(
        array: *mut zval,
        key: *const c_char,
        key_len: usize,
        value: *mut zval,
    ) -> c_int;
    #[doc(hidden)]
    pub fn ripht_data_map_add_zval(
        map: *mut zval,
        key: *const c_char,
        key_len: usize,
        value: *mut zval,
    ) -> c_int;
    #[doc(hidden)]
    pub fn zend_stream_init_filename(
        handle: *mut zend_file_handle,
        filename: *const c_char,
    );
    #[doc(hidden)]
    pub fn zend_destroy_file_handle(handle: *mut zend_file_handle);
    #[doc(hidden)]
    pub fn zend_alter_ini_entry_chars(
        name: *mut zend_string,
        value: *const c_char,
        value_length: usize,
        modify_type: c_int,
        stage: c_int,
    ) -> c_int;
    #[doc(hidden)]
    pub fn zend_ini_string(
        name: *const c_char,
        name_length: usize,
        orig: c_int,
    ) -> *mut c_char;
    /// `emalloc`, called from C. The engine's `_emalloc` is ZEND_FASTCALL,
    /// which `extern "C"` cannot call under MSVC. Must run while the engine's
    /// allocator is initialized.
    #[doc(hidden)]
    pub fn ripht_sapi_emalloc(size: usize) -> *mut c_void;

    /// Calls the engine's `zend_string_init_interned` function pointer from C,
    /// for the same ZEND_FASTCALL reason as [`ripht_sapi_emalloc`]. Must run
    /// after module startup, which installs the pointer.
    #[doc(hidden)]
    pub fn ripht_sapi_string_init_interned(
        str: *const c_char,
        size: usize,
        permanent: bool,
    ) -> *mut zend_string;

    #[doc(hidden)]
    pub static mut sapi_module: sapi_module_struct;
    #[doc(hidden)]
    pub static mut sapi_globals: sapi_globals_struct;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sapi_header_send_failed_matches_php_header_value() {
        assert_eq!(SAPI_HEADER_SEND_FAILED, 3);
    }

    /// Every `SG()` field after `global_stat` is read at an offset that
    /// depends on the `zend_stat_t` mirror, so the mirror and the struct are
    /// checked against the C compiler that built the shim. Runs without
    /// libclang, which makes it the layout proof on Windows.
    #[test]
    fn sapi_globals_layout_matches_c() {
        let c_layout = |which| {
            // SAFETY: the probe reads a compile-time constant.
            unsafe { ripht_sapi_layout(which) }
        };

        assert_eq!(
            c_layout(RIPHT_LAYOUT_STAT_SIZE),
            std::mem::size_of::<zend_stat_t>(),
            "zend_stat_t size"
        );
        assert_eq!(
            c_layout(RIPHT_LAYOUT_STAT_ALIGN),
            std::mem::align_of::<zend_stat_t>(),
            "zend_stat_t alignment"
        );
        assert_eq!(
            c_layout(RIPHT_LAYOUT_GLOBAL_STAT_OFFSET),
            std::mem::offset_of!(sapi_globals_struct, global_stat),
            "global_stat offset"
        );
        assert_eq!(
            c_layout(RIPHT_LAYOUT_DEFAULT_MIMETYPE_OFFSET),
            std::mem::offset_of!(sapi_globals_struct, default_mimetype),
            "default_mimetype offset"
        );
        assert_eq!(
            c_layout(RIPHT_LAYOUT_SAPI_GLOBALS_SIZE),
            std::mem::size_of::<sapi_globals_struct>(),
            "sapi_globals_struct size"
        );
    }

    /// `zend_function_entry` tables are read by PHP at MINIT with the stride
    /// the C compiler chose, so every offset and the size are checked against
    /// it. On MSVC `handler` is a `__vectorcall` function pointer that bindgen
    /// does not lay out, which leaves this the only layout proof there.
    #[test]
    fn function_entry_layout_matches_c() {
        use std::mem::offset_of;

        let c_layout = |which| {
            // SAFETY: the probe reads a compile-time constant.
            unsafe { ripht_sapi_layout(which) }
        };

        assert_eq!(
            c_layout(RIPHT_LAYOUT_FUNCTION_ENTRY_HANDLER_OFFSET),
            offset_of!(zend_function_entry, handler),
            "handler offset"
        );
        assert_eq!(
            c_layout(RIPHT_LAYOUT_FUNCTION_ENTRY_ARG_INFO_OFFSET),
            offset_of!(zend_function_entry, arg_info),
            "arg_info offset"
        );
        assert_eq!(
            c_layout(RIPHT_LAYOUT_FUNCTION_ENTRY_NUM_ARGS_OFFSET),
            offset_of!(zend_function_entry, num_args),
            "num_args offset"
        );
        assert_eq!(
            c_layout(RIPHT_LAYOUT_FUNCTION_ENTRY_FLAGS_OFFSET),
            offset_of!(zend_function_entry, flags),
            "flags offset"
        );
        assert_eq!(
            c_layout(RIPHT_LAYOUT_FUNCTION_ENTRY_FRAMELESS_OFFSET),
            offset_of!(zend_function_entry, frameless_function_infos),
            "frameless_function_infos offset"
        );
        assert_eq!(
            c_layout(RIPHT_LAYOUT_FUNCTION_ENTRY_DOC_COMMENT_OFFSET),
            offset_of!(zend_function_entry, doc_comment),
            "doc_comment offset"
        );
        assert_eq!(
            c_layout(RIPHT_LAYOUT_FUNCTION_ENTRY_SIZE),
            std::mem::size_of::<zend_function_entry>(),
            "zend_function_entry size"
        );
    }
}

#[cfg(all(test, bindgen_available))]
mod bindgen_tests {
    #![allow(unused)]
    #![allow(dead_code)]
    #![allow(clippy::all)]
    #![allow(non_snake_case)]
    #![allow(improper_ctypes)]
    #![allow(non_camel_case_types)]
    #![allow(non_upper_case_globals)]
    // The generated module redeclares engine functions over its own
    // struct types so their signatures can be compared with the manual ones.
    #![allow(clashing_extern_declarations)]

    mod bindgen_validation {
        include!(concat!(env!("OUT_DIR"), "/bindgen_validation.rs"));
    }

    use super::*;

    macro_rules! bindgen_offset_test {
        ($test_name:ident, $manual_type:ty, $bindgen_type:ty, $field:ident) => {
            #[test]
            fn $test_name() {
                let manual = std::mem::offset_of!($manual_type, $field);
                let bindgen = std::mem::offset_of!($bindgen_type, $field);
                assert_eq!(
                    manual,
                    bindgen,
                    "{} offset mismatch: manual={} bindgen={}",
                    stringify!($field),
                    manual,
                    bindgen
                );
            }
        };
    }

    bindgen_offset_test!(
        test_sapi_globals_server_context,
        sapi_globals_struct,
        bindgen_validation::_sapi_globals_struct,
        server_context
    );

    bindgen_offset_test!(
        test_sapi_globals_request_info,
        sapi_globals_struct,
        bindgen_validation::_sapi_globals_struct,
        request_info
    );

    bindgen_offset_test!(
        test_sapi_globals_sapi_headers,
        sapi_globals_struct,
        bindgen_validation::_sapi_globals_struct,
        sapi_headers
    );

    // Every field whose position differs between the pre-8.6 and 8.6 layouts,
    // plus the whole-struct sizes, so each `php_8_6` arm is proven against the
    // headers of the prefix being linked.
    bindgen_offset_test!(
        test_sapi_globals_read_post_bytes,
        sapi_globals_struct,
        bindgen_validation::_sapi_globals_struct,
        read_post_bytes
    );

    bindgen_offset_test!(
        test_sapi_globals_post_read,
        sapi_globals_struct,
        bindgen_validation::_sapi_globals_struct,
        post_read
    );

    bindgen_offset_test!(
        test_sapi_globals_headers_sent,
        sapi_globals_struct,
        bindgen_validation::_sapi_globals_struct,
        headers_sent
    );

    bindgen_offset_test!(
        test_sapi_globals_sapi_started,
        sapi_globals_struct,
        bindgen_validation::_sapi_globals_struct,
        sapi_started
    );

    bindgen_offset_test!(
        test_sapi_globals_options,
        sapi_globals_struct,
        bindgen_validation::_sapi_globals_struct,
        options
    );

    bindgen_offset_test!(
        test_sapi_globals_global_stat,
        sapi_globals_struct,
        bindgen_validation::_sapi_globals_struct,
        global_stat
    );

    bindgen_offset_test!(
        test_sapi_globals_post_max_size,
        sapi_globals_struct,
        bindgen_validation::_sapi_globals_struct,
        post_max_size
    );

    bindgen_offset_test!(
        test_sapi_globals_known_post_content_types,
        sapi_globals_struct,
        bindgen_validation::_sapi_globals_struct,
        known_post_content_types
    );

    bindgen_offset_test!(
        test_sapi_globals_request_parse_body_context,
        sapi_globals_struct,
        bindgen_validation::_sapi_globals_struct,
        request_parse_body_context
    );

    #[test]
    fn test_sapi_globals_size() {
        assert_eq!(
            std::mem::size_of::<sapi_globals_struct>(),
            std::mem::size_of::<bindgen_validation::_sapi_globals_struct>()
        );
    }

    // On MSVC `handler` is a `__vectorcall` function pointer that bindgen
    // does not lay out; `function_entry_layout_matches_c` holds the compiler's
    // own numbers there.
    #[cfg(not(windows))]
    mod function_entry {
        use super::*;

        bindgen_offset_test!(
            test_function_entry_num_args,
            zend_function_entry,
            bindgen_validation::_zend_function_entry,
            num_args
        );

        bindgen_offset_test!(
            test_function_entry_flags,
            zend_function_entry,
            bindgen_validation::_zend_function_entry,
            flags
        );

        bindgen_offset_test!(
            test_function_entry_doc_comment,
            zend_function_entry,
            bindgen_validation::_zend_function_entry,
            doc_comment
        );

        #[test]
        fn test_zend_function_entry_size() {
            assert_eq!(
                std::mem::size_of::<zend_function_entry>(),
                std::mem::size_of::<bindgen_validation::_zend_function_entry>()
            );
        }
    }

    bindgen_offset_test!(
        test_sapi_module_name,
        sapi_module_struct,
        bindgen_validation::_sapi_module_struct,
        name
    );

    bindgen_offset_test!(
        test_sapi_module_startup,
        sapi_module_struct,
        bindgen_validation::_sapi_module_struct,
        startup
    );

    bindgen_offset_test!(
        test_request_info_request_method,
        sapi_request_info,
        bindgen_validation::sapi_request_info,
        request_method
    );

    bindgen_offset_test!(
        test_request_info_content_length,
        sapi_request_info,
        bindgen_validation::sapi_request_info,
        content_length
    );

    bindgen_offset_test!(
        test_request_info_current_user,
        sapi_request_info,
        bindgen_validation::sapi_request_info,
        current_user
    );

    bindgen_offset_test!(
        test_request_info_argc,
        sapi_request_info,
        bindgen_validation::sapi_request_info,
        argc
    );

    bindgen_offset_test!(
        test_request_info_proto_num,
        sapi_request_info,
        bindgen_validation::sapi_request_info,
        proto_num
    );

    #[test]
    fn test_request_info_size() {
        assert_eq!(
            std::mem::size_of::<sapi_request_info>(),
            std::mem::size_of::<bindgen_validation::sapi_request_info>()
        );
    }

    /// Fails to compile when the declared return type of
    /// `php_execute_script` differs from the header's `bool`: a C `bool`
    /// defines only the low byte of the return register, so reading it as
    /// `c_int` reads undefined bits.
    #[test]
    fn php_execute_script_return_type_matches_header() {
        fn same_return<A, B, R>(
            _header: unsafe extern "C" fn(A) -> R,
            _declared: unsafe extern "C" fn(B) -> R,
        ) {
        }

        same_return(bindgen_validation::php_execute_script, php_execute_script);
    }

    #[test]
    fn test_sapi_module_size() {
        assert_eq!(
            std::mem::size_of::<sapi_module_struct>(),
            std::mem::size_of::<bindgen_validation::_sapi_module_struct>()
        );
    }
}
