//! Windows child spawning (`CreateProcessW`) and inherited socket validation
//! for `ripht_process_run`.
//!
//! ```text
//! parent  lock_spawns()
//!         -> mark socket, NUL stdin, stdout, stderr inheritable
//!         -> CreateProcessW with PROC_THREAD_ATTRIBUTE_HANDLE_LIST = [those 4]
//!            and PROC_THREAD_ATTRIBUTE_JOB_LIST = [the children's job]
//!         -> clear inheritable flag on all 4 handles
//!         -> return (pid, OwnedHandle)
//! child   verify SO_TYPE == SOCK_STREAM and loopback peer
//!         -> mark socket non-inheritable
//!         -> read preamble under SO_RCVTIMEO
//! ```
//!
//! `PROC_THREAD_ATTRIBUTE_HANDLE_LIST` limits what the child inherits to the
//! listed handles. Each of them must itself be inheritable while
//! `CreateProcessW` runs, and a handle inheritable at that moment is visible to
//! any list-less spawn running at the same time.
//! `ripht_host::process::lock_spawns` serializes every Ripht spawn that lists
//! handles.

use std::ffi::{OsStr, OsString, c_void};
use std::io::{self, Read};
use std::mem::size_of;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::io::{
    AsRawHandle, AsRawSocket, FromRawHandle, FromRawSocket, OwnedHandle, OwnedSocket, RawHandle,
};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Instant;

use socket2::{SockRef, Type};
use windows_sys::Win32::Foundation::{
    DUPLICATE_SAME_ACCESS, DuplicateHandle, GENERIC_READ, GENERIC_WRITE, HANDLE,
    HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE, SetHandleInformation,
};
use windows_sys::Win32::Networking::WinSock::{
    SO_TYPE, SOCKET, SOCKET_ERROR, SOL_SOCKET, WSADATA, WSAGetLastError, WSAStartup, getsockopt,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows_sys::Win32::System::Console::{GetStdHandle, STD_ERROR_HANDLE, STD_OUTPUT_HANDLE};
use windows_sys::Win32::System::JobObjects::{
    CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOB_OBJECT_LIMIT_SILENT_BREAKAWAY_OK,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
    SetInformationJobObject,
};
use windows_sys::Win32::System::Threading::{
    CREATE_UNICODE_ENVIRONMENT, CreateProcessW, DeleteProcThreadAttributeList,
    EXTENDED_STARTUPINFO_PRESENT, GetCurrentProcess, InitializeProcThreadAttributeList,
    LPPROC_THREAD_ATTRIBUTE_LIST, PROC_THREAD_ATTRIBUTE_HANDLE_LIST,
    PROC_THREAD_ATTRIBUTE_JOB_LIST, PROCESS_INFORMATION, PROCESS_NAME_WIN32,
    QueryFullProcessImageNameW, STARTF_USESTDHANDLES, STARTUPINFOEXW, UpdateProcThreadAttribute,
};

use super::{
    CHILD_SOCKET_ENV, ChildBootError, Environment, PREAMBLE_TIMEOUT, Preamble, read_preamble,
};

/// The program this process runs. Windows lets nothing replace its file, only rename it.
#[derive(Clone)]
pub(super) struct OwnProgram;

impl OwnProgram {
    pub(super) fn of_this_process() -> Self {
        Self
    }

    /// The path that starts the program, by its file's current name:
    /// `std::env::current_exe` keeps the one it started with, which another program can
    /// have by now.
    pub(super) fn path(&self) -> Result<PathBuf, String> {
        /// The most UTF-16 units a Windows path has.
        const LONGEST_PATH: u32 = 32_768;

        let mut path = vec![0; LONGEST_PATH as usize];
        let mut length = LONGEST_PATH;

        // SAFETY: the pseudo-handle names this process, and `path` has room for the
        // `length` units the call is told of, which it replaces with the units it wrote.
        let named = unsafe {
            QueryFullProcessImageNameW(
                GetCurrentProcess(),
                PROCESS_NAME_WIN32,
                path.as_mut_ptr(),
                &raw mut length,
            )
        };
        if named == 0 {
            return Err(format!(
                "current executable path: {}",
                io::Error::last_os_error()
            ));
        }

        Ok(OsString::from_wide(&path[..length as usize]).into())
    }
}

/// Spawns `program` with `args` in `directory` (the parent's own when `None`), with
/// the environment `inherited` plus `env` and [`CHILD_SOCKET_ENV`] naming
/// `child_end`'s `SOCKET` value, and returns its pid and process handle.
///
/// The child inherits exactly four handles: stdin on `NUL`, duplicates of the
/// parent's stdout and stderr (`NUL` for a stream the parent does not have), and
/// `child_end`, which keeps its value in the child. Every listed handle is
/// non-inheritable again in this process when this returns. The child is in
/// [`children_job`] from its first instruction, so it never outlives this process.
///
/// # Errors
///
/// Returns the error a handle, job or spawn call reported, or `InvalidInput` for an
/// argument holding a quote; nothing was started then.
pub(super) fn spawn(
    program: &Path,
    args: &[&OsStr],
    directory: Option<&Path>,
    inherited: &Environment,
    env: &[(&str, &str)],
    child_end: &OwnedSocket,
) -> io::Result<(u32, OwnedHandle)> {
    let application = wide(program.as_os_str());
    let mut command_line = command_line(program.as_os_str(), args)?;
    let socket = child_end.as_raw_socket().to_string();
    let environment = environment(inherited, env, &socket);
    let directory =
        directory.map(|directory| wide(ripht_php_sapi::php_path(directory).as_os_str()));

    let stdin = open_nul()?;
    let stdout = duplicate_std(STD_OUTPUT_HANDLE)?;
    let stderr = duplicate_std(STD_ERROR_HANDLE)?;
    let inherited: [HANDLE; 4] = [
        child_end.as_raw_socket() as usize as HANDLE,
        stdin.as_raw_handle(),
        stdout.as_raw_handle(),
        stderr.as_raw_handle(),
    ];

    let jobs = [children_job()?];

    let mut attributes = AttributeList::new(&inherited, &jobs)?;
    // SAFETY: an all-zero `STARTUPINFOEXW` is a valid value; every field the call
    // reads is set below.
    let mut startup: STARTUPINFOEXW = unsafe { std::mem::zeroed() };

    startup.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
    startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
    startup.StartupInfo.hStdInput = inherited[1];
    startup.StartupInfo.hStdOutput = inherited[2];
    startup.StartupInfo.hStdError = inherited[3];
    startup.lpAttributeList = attributes.as_mut_ptr();

    // SAFETY: an all-zero `PROCESS_INFORMATION` is a valid out value.
    let mut information: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };

    let created = {
        let _serialized = ripht_host::process::lock_spawns();

        if let Err(error) = set_inheritable(&inherited) {
            clear_inheritable(&inherited);

            return Err(error);
        }

        // SAFETY: every pointer is valid for the call: `application`, `directory`
        // and `environment` are NUL-terminated and outlive it, `command_line` is a
        // writable NUL-terminated buffer, `startup` names an initialized attribute
        // list whose arrays (`inherited`, `jobs`) outlive the call, and
        // `information` is a valid out pointer.
        let created = unsafe {
            CreateProcessW(
                application.as_ptr(),
                command_line.as_mut_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                1,
                CREATE_UNICODE_ENVIRONMENT | EXTENDED_STARTUPINFO_PRESENT,
                environment.as_ptr().cast::<c_void>(),
                directory
                    .as_deref()
                    .map_or(std::ptr::null(), <[u16]>::as_ptr),
                &raw const startup.StartupInfo,
                &raw mut information,
            )
        };
        let error = io::Error::last_os_error();

        clear_inheritable(&inherited);

        if created == 0 { Err(error) } else { Ok(()) }
    };

    drop(attributes);
    created?;

    // SAFETY: `CreateProcessW` succeeded, so both handles are open and owned by
    // this process alone from here on.
    let (process, thread) = unsafe {
        (
            OwnedHandle::from_raw_handle(information.hProcess as RawHandle),
            OwnedHandle::from_raw_handle(information.hThread as RawHandle),
        )
    };

    drop(thread);

    Ok((information.dwProcessId, process))
}

/// The job every child of this process is in. It mirrors the operating system's one
/// handle table per process: Windows closes this handle, the job's only one, when the
/// process ends for any reason, and that ends the children.
static CHILDREN_JOB: OnceLock<OwnedHandle> = OnceLock::new();

/// Returns [`CHILDREN_JOB`], created on the first call.
fn children_job() -> io::Result<HANDLE> {
    if let Some(job) = CHILDREN_JOB.get() {
        return Ok(job.as_raw_handle());
    }

    let job = kill_on_close_job()?;

    Ok(CHILDREN_JOB.get_or_init(|| job).as_raw_handle())
}

/// A job object whose last handle closing ends every process in it.
///
/// What a process in it starts is not in it, so a program a child starts can outlive
/// the child. A job this process is in keeps that program, unless it allows breakaway
/// too.
fn kill_on_close_job() -> io::Result<OwnedHandle> {
    // SAFETY: null attributes and name create an unnamed, non-inheritable job.
    let handle = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };

    if handle.is_null() {
        return Err(io::Error::last_os_error());
    }

    // SAFETY: `CreateJobObjectW` succeeded, so `handle` is open and owned here.
    let job = unsafe { OwnedHandle::from_raw_handle(handle as RawHandle) };
    // SAFETY: an all-zero limit structure is a valid value.
    let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };

    limits.BasicLimitInformation.LimitFlags =
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_SILENT_BREAKAWAY_OK;

    // SAFETY: `job` is open and `limits` is the structure this class reads.
    let set = unsafe {
        SetInformationJobObject(
            job.as_raw_handle(),
            JobObjectExtendedLimitInformation,
            (&raw const limits).cast::<c_void>(),
            size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        )
    };

    if set == 0 {
        return Err(io::Error::last_os_error());
    }

    Ok(job)
}

/// Sets `HANDLE_FLAG_INHERIT` on every handle in `handles`, stopping at the first
/// failure.
fn set_inheritable(handles: &[HANDLE]) -> io::Result<()> {
    for &handle in handles {
        // SAFETY: each handle is open for the call and owned by the caller;
        // `SetHandleInformation` only sets its inherit flag.
        if unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT) } == 0 {
            return Err(io::Error::last_os_error());
        }
    }

    Ok(())
}

/// Clears `HANDLE_FLAG_INHERIT` on every handle in `handles`, whatever happened
/// before. A handle whose flag cannot be cleared is closed moments later by its
/// owner, so a failure here never decides the spawn's outcome: a child already
/// started must still be recorded and reaped.
fn clear_inheritable(handles: &[HANDLE]) {
    for &handle in handles {
        // SAFETY: each handle is open for the call and owned by the caller;
        // `SetHandleInformation` only clears its inherit flag.
        unsafe {
            SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0);
        }
    }
}

/// A `PROC_THREAD_ATTRIBUTE_LIST` holding a `HANDLE_LIST` and a `JOB_LIST`, deleted on
/// drop. The arrays it points at must outlive every use of the list.
struct AttributeList {
    storage: Vec<usize>,
}

impl AttributeList {
    fn new(handles: &[HANDLE], jobs: &[HANDLE]) -> io::Result<Self> {
        let mut size = 0_usize;

        // SAFETY: a null list with a size out pointer only reports the size needed;
        // the call fails with `ERROR_INSUFFICIENT_BUFFER` by design.
        unsafe {
            InitializeProcThreadAttributeList(std::ptr::null_mut(), 2, 0, &raw mut size);
        }

        let mut list = Self {
            storage: vec![0; size.div_ceil(size_of::<usize>())],
        };

        // SAFETY: `storage` is a writable, pointer-aligned buffer of at least
        // `size` bytes, as the sizing call asked.
        if unsafe { InitializeProcThreadAttributeList(list.as_mut_ptr(), 2, 0, &raw mut size) } == 0
        {
            // Nothing was initialized, so `Drop` must not delete the list.
            list.storage = Vec::new();

            return Err(io::Error::last_os_error());
        }

        list.update(PROC_THREAD_ATTRIBUTE_HANDLE_LIST, handles)?;
        list.update(PROC_THREAD_ATTRIBUTE_JOB_LIST, jobs)?;

        Ok(list)
    }

    fn update(&mut self, attribute: u32, values: &[HANDLE]) -> io::Result<()> {
        // SAFETY: the list is initialized; `values` is valid for
        // `size_of_val(values)` bytes and the caller keeps it alive while the list
        // is used.
        let updated = unsafe {
            UpdateProcThreadAttribute(
                self.as_mut_ptr(),
                0,
                attribute as usize,
                values.as_ptr().cast::<c_void>(),
                size_of_val(values),
                std::ptr::null_mut(),
                std::ptr::null(),
            )
        };

        if updated == 0 {
            return Err(io::Error::last_os_error());
        }

        Ok(())
    }

    fn as_mut_ptr(&mut self) -> LPPROC_THREAD_ATTRIBUTE_LIST {
        self.storage.as_mut_ptr().cast()
    }
}

impl Drop for AttributeList {
    fn drop(&mut self) {
        if self.storage.is_empty() {
            return;
        }

        // SAFETY: the list was initialized by `InitializeProcThreadAttributeList`
        // and is deleted once.
        unsafe { DeleteProcThreadAttributeList(self.as_mut_ptr()) }
    }
}

/// Opens the `NUL` device for reading and writing, non-inheritable.
fn open_nul() -> io::Result<OwnedHandle> {
    let name = wide(OsStr::new("NUL"));

    // SAFETY: `name` is NUL-terminated and outlives the call; a null security
    // descriptor makes the handle non-inheritable.
    let handle = unsafe {
        CreateFileW(
            name.as_ptr(),
            GENERIC_READ | GENERIC_WRITE,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            std::ptr::null(),
            OPEN_EXISTING,
            0,
            std::ptr::null_mut(),
        )
    };

    if handle == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }

    // SAFETY: `CreateFileW` succeeded, so `handle` is open and owned here alone.
    Ok(unsafe { OwnedHandle::from_raw_handle(handle as RawHandle) })
}

/// A non-inheritable duplicate of this process's standard handle `which`, or the
/// `NUL` device when the process has none.
fn duplicate_std(which: u32) -> io::Result<OwnedHandle> {
    // SAFETY: `GetStdHandle` only reads the process's standard-handle table.
    let source = unsafe { GetStdHandle(which) };

    if source.is_null() || source == INVALID_HANDLE_VALUE {
        return open_nul();
    }

    let mut duplicate: HANDLE = std::ptr::null_mut();

    // SAFETY: `source` is this process's standard handle, `duplicate` is a valid
    // out pointer, and the pseudo-handle names this process on both sides.
    let duplicated = unsafe {
        DuplicateHandle(
            GetCurrentProcess(),
            source,
            GetCurrentProcess(),
            &raw mut duplicate,
            0,
            0,
            DUPLICATE_SAME_ACCESS,
        )
    };

    if duplicated == 0 {
        // A standard handle that cannot be duplicated (a closed console, for
        // one) is replaced by `NUL` rather than failing the spawn.
        return open_nul();
    }

    // SAFETY: `DuplicateHandle` succeeded, so `duplicate` is open and owned here.
    Ok(unsafe { OwnedHandle::from_raw_handle(duplicate as RawHandle) })
}

/// `"program" arg ...` as a NUL-terminated UTF-16 command line: the program is
/// always quoted, an argument only when it is empty or holds whitespace.
///
/// # Errors
///
/// `InvalidInput` for a program or argument holding `"`, which this quoting does
/// not escape.
fn command_line(program: &OsStr, args: &[&OsStr]) -> io::Result<Vec<u16>> {
    let mut line = Vec::new();

    for (index, part) in std::iter::once(program)
        .chain(args.iter().copied())
        .enumerate()
    {
        if part.encode_wide().any(|unit| unit == u16::from(b'"')) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "a spawn argument holds a quote",
            ));
        }

        if index > 0 {
            line.push(u16::from(b' '));
        }

        let quoted = index == 0
            || part.is_empty()
            || part
                .encode_wide()
                .any(|unit| unit == u16::from(b' ') || unit == u16::from(b'\t'));

        if quoted {
            line.push(u16::from(b'"'));
        }

        line.extend(part.encode_wide());

        if quoted {
            line.push(u16::from(b'"'));
        }
    }

    line.push(0);

    Ok(line)
}

/// The parent's environment with `overrides` and `CHILD_SOCKET_ENV=<socket>` set, as
/// a sorted, double-NUL-terminated UTF-16 block. Names compare case-insensitively,
/// as Windows compares them.
fn environment(inherited: &Environment, overrides: &[(&str, &str)], socket: &str) -> Vec<u16> {
    let overrides: Vec<(OsString, OsString)> = overrides
        .iter()
        .copied()
        .chain(std::iter::once((CHILD_SOCKET_ENV, socket)))
        .map(|(key, value)| (OsString::from(key), OsString::from(value)))
        .collect();
    let folded = |key: &OsStr| key.to_string_lossy().to_uppercase();
    let mut variables: Vec<(OsString, OsString)> = inherited
        .iter()
        .filter(|(key, _)| {
            !overrides
                .iter()
                .any(|(name, _)| folded(name) == folded(key))
        })
        .cloned()
        .chain(overrides.iter().cloned())
        .collect();

    variables.sort_by_cached_key(|(key, _)| folded(key));

    let mut block = Vec::new();

    for (key, value) in &variables {
        block.extend(key.encode_wide());
        block.push(u16::from(b'='));
        block.extend(value.encode_wide());
        block.push(0);
    }

    block.push(0);

    block
}

/// `value` as a NUL-terminated UTF-16 string.
fn wide(value: &OsStr) -> Vec<u16> {
    value.encode_wide().chain(std::iter::once(0)).collect()
}

/// Takes ownership of the socket the parent named, after checking it is a stream
/// socket connected to a loopback peer, and makes it non-inheritable so nothing
/// this child spawns receives it.
pub(super) fn inherited_socket(named: Option<&OsStr>) -> Result<OwnedSocket, ChildBootError> {
    let raw = named
        .and_then(|value| value.to_str())
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|value| *value != 0)
        .ok_or_else(|| ChildBootError::Descriptor(format!("{CHILD_SOCKET_ENV} is not a socket")))?;

    start_winsock().map_err(|error| ChildBootError::Descriptor(error.to_string()))?;

    let kind = stream_type(raw as SOCKET).map_err(ChildBootError::Descriptor)?;

    if kind != i32::from(Type::STREAM) {
        return Err(ChildBootError::Descriptor(
            "not a stream socket".to_string(),
        ));
    }

    // SAFETY: `raw` is an open socket (`getsockopt` above succeeded on it), the one
    // the parent listed for this process; nothing else here has claimed it, so this
    // is its only owner.
    let socket = unsafe { OwnedSocket::from_raw_socket(raw) };
    let peer = SockRef::from(&socket)
        .peer_addr()
        .map_err(|error| ChildBootError::Descriptor(format!("peer: {error}")))?;

    if !peer
        .as_socket()
        .as_ref()
        .is_some_and(|address| address.ip().is_loopback())
    {
        return Err(ChildBootError::Descriptor(
            "peer is not loopback".to_string(),
        ));
    }

    SockRef::from(&socket)
        .set_no_inherit(true)
        .map_err(|error| ChildBootError::Descriptor(format!("inherit: {error}")))?;

    Ok(socket)
}

/// Starts Winsock for this process. Nothing has made a socket call yet in a child
/// at this point, and `getsockopt` refuses until Winsock is started.
fn start_winsock() -> io::Result<()> {
    // SAFETY: an all-zero `WSADATA` is a valid value for `WSAStartup` to fill.
    let mut data: WSADATA = unsafe { std::mem::zeroed() };

    // SAFETY: `data` is a valid out pointer. Winsock counts starts, so the later
    // starts `std` and `socket2` make are balanced independently.
    match unsafe { WSAStartup(0x202, &raw mut data) } {
        0 => Ok(()),
        error => Err(io::Error::from_raw_os_error(error)),
    }
}

/// The `SO_TYPE` of `socket`, or why it could not be read: a value that is not a
/// socket fails here.
fn stream_type(socket: SOCKET) -> Result<i32, String> {
    let mut kind = 0_i32;
    let mut length = size_of::<i32>() as i32;

    // SAFETY: `kind` and `length` are valid out pointers sized for an `i32`;
    // `getsockopt` on a value that is not a socket fails without side effects.
    let read = unsafe {
        getsockopt(
            socket,
            SOL_SOCKET,
            SO_TYPE,
            (&raw mut kind).cast(),
            &raw mut length,
        )
    };

    if read == SOCKET_ERROR {
        // SAFETY: `WSAGetLastError` reads this thread's last Winsock error.
        let error = unsafe { WSAGetLastError() };

        return Err(io::Error::from_raw_os_error(error).to_string());
    }

    Ok(kind)
}

/// Reads the preamble off `socket` within [`PREAMBLE_TIMEOUT`], each read bounded
/// by the time left, then clears the receive timeout for PHP.
pub(super) fn consume_preamble(
    socket: OwnedSocket,
) -> Result<(OwnedSocket, Preamble), ChildBootError> {
    let mut reader = DeadlineReader {
        socket: &socket,
        deadline: Instant::now() + PREAMBLE_TIMEOUT,
    };
    let preamble = read_preamble(&mut reader).map_err(ChildBootError::Preamble)?;

    SockRef::from(&socket)
        .set_read_timeout(None)
        .map_err(|error| ChildBootError::Descriptor(format!("read timeout: {error}")))?;

    Ok((socket, preamble))
}

/// Reads from a socket, failing with `TimedOut` once `deadline` passes.
struct DeadlineReader<'socket> {
    socket: &'socket OwnedSocket,
    deadline: Instant,
}

impl Read for DeadlineReader<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let remaining = self.deadline.saturating_duration_since(Instant::now());

        if remaining.is_zero() {
            return Err(io::ErrorKind::TimedOut.into());
        }

        let socket = SockRef::from(self.socket);

        socket.set_read_timeout(Some(remaining))?;

        (&*socket).read(buffer)
    }
}

#[cfg(test)]
mod tests {
    use std::os::windows::io::AsRawSocket;

    use windows_sys::Win32::Foundation::{GetHandleInformation, WAIT_OBJECT_0};
    use windows_sys::Win32::System::Threading::{
        GetExitCodeProcess, INFINITE, WaitForSingleObject,
    };

    use super::*;
    use crate::extension::floor::sys;

    fn inheritable(handle: HANDLE) -> bool {
        let mut flags = 0_u32;

        // SAFETY: `handle` is open for the call; the flags land in `flags`.
        assert_ne!(unsafe { GetHandleInformation(handle, &raw mut flags) }, 0);

        flags & HANDLE_FLAG_INHERIT != 0
    }

    /// The child runs in the named directory and is reaped through its handle. Nothing
    /// else this process starts inherits the child's socket or the children's job.
    #[test]
    fn a_spawned_child_is_reaped_through_its_handle() {
        let directory = tempfile::tempdir().expect("directory");
        std::fs::write(directory.path().join("marker"), "").expect("marker");
        let (_parent_end, child_end) = sys::pair("spawn_socketpair", false).expect("pair");
        let comspec = std::env::var_os("ComSpec").expect("ComSpec");
        let (pid, process) = spawn(
            Path::new(&comspec),
            &[OsStr::new("/c"), OsStr::new("if exist marker exit 5")],
            Some(&directory.path().canonicalize().expect("a verbatim path")),
            &std::env::vars_os().collect(),
            &[],
            &child_end,
        )
        .expect("spawn");

        assert_ne!(pid, 0);
        assert!(!inheritable(child_end.as_raw_socket() as usize as HANDLE));
        assert!(!inheritable(children_job().expect("job")));

        // SAFETY: `process` is an open process handle for both calls, and `code` is a
        // valid out pointer.
        unsafe {
            assert_eq!(
                WaitForSingleObject(process.as_raw_handle(), INFINITE),
                WAIT_OBJECT_0
            );

            let mut code = 0_u32;

            assert_ne!(
                GetExitCodeProcess(process.as_raw_handle(), &raw mut code),
                0
            );
            assert_eq!(code, 5);
        }
    }

    #[test]
    fn the_environment_block_is_sorted_and_overridden() {
        let block = environment(
            &std::env::vars_os().collect(),
            &[("RIPHT_CHILD_PROCESS", "1")],
            "1234",
        );
        let text = String::from_utf16(&block).expect("utf-16");
        let entries: Vec<&str> = text.trim_end_matches('\0').split('\0').collect();
        let keys: Vec<String> = entries
            .iter()
            .map(|entry| {
                entry[..entry[1..].find('=').map_or(entry.len(), |at| at + 1)].to_uppercase()
            })
            .collect();
        let mut sorted = keys.clone();

        sorted.sort();

        assert_eq!(keys, sorted);
        assert!(block.ends_with(&[0, 0]));
        assert_eq!(
            entries
                .iter()
                .filter(|entry| entry.starts_with("RIPHT_CHILD_FD="))
                .count(),
            1
        );
        assert!(entries.contains(&"RIPHT_CHILD_FD=1234"));
        assert!(entries.contains(&"RIPHT_CHILD_PROCESS=1"));
    }

    #[test]
    fn the_command_line_quotes_what_needs_it_and_refuses_a_quote() {
        let line = command_line(
            OsStr::new(r"C:\a b\ripht.exe"),
            &[OsStr::new("/c"), OsStr::new("exit 5")],
        )
        .expect("no quotes");

        assert_eq!(
            String::from_utf16(&line).expect("utf-16"),
            "\"C:\\a b\\ripht.exe\" /c \"exit 5\"\0"
        );
        assert!(command_line(OsStr::new("a\"b"), &[]).is_err());
    }
}
