//! Windows worker processes: each one starts in its own job object, inherits
//! exactly the handles listed for it, and exchanges frames with the host over
//! two one-way named pipes.
//!
//! ```text
//! host  request pipe (host writes), response pipe (host reads)
//!       -> both client ends opened, not inheritable
//!       -> job with KILL_ON_JOB_CLOSE
//!       -> Ripht's spawn lock, listed handles inheritable
//!       -> CreateProcessW  HANDLE_LIST = NUL, stdout, stderr, both client ends
//!                          JOB_LIST    = the job
//!                          CREATE_NO_WINDOW when the host has no console
//!       -> listed handles non-inheritable again
//!       -> RegisterWaitForSingleObject on the process
//! ```
//!
//! The worker shares the host's console, which is what lets its output reach
//! that console through the host's handles: a worker on a console of its own
//! writes them without error and nothing appears. A host with no console starts
//! it with a hidden console, so no window opens. Closing the job handle,
//! which dropping a [`JobProcess`] does, ends the worker and everything it
//! started.

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString, c_void};
use std::io;
use std::mem::size_of;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle, RawHandle};
use std::os::windows::process::ExitStatusExt;
use std::path::Path;
use std::process::ExitStatus;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use ripht_php_protocol::console_closing_event;
use tokio::net::windows::named_pipe::{NamedPipeServer, PipeMode, ServerOptions};
use tokio::sync::Notify;
use windows_sys::Win32::Foundation::{
    DUPLICATE_SAME_ACCESS, DuplicateHandle, GENERIC_READ, GENERIC_WRITE, HANDLE,
    HANDLE_FLAG_INHERIT, HLOCAL, INVALID_HANDLE_VALUE, LocalFree, SetHandleInformation,
    WAIT_FAILED, WAIT_OBJECT_0,
};
use windows_sys::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows_sys::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows_sys::Win32::System::Console::{
    GetConsoleProcessList, GetStdHandle, STD_ERROR_HANDLE, STD_OUTPUT_HANDLE,
};
use windows_sys::Win32::System::JobObjects::{
    CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JobObjectExtendedLimitInformation, SetInformationJobObject,
};
use windows_sys::Win32::System::Threading::{
    CREATE_NO_WINDOW, CREATE_UNICODE_ENVIRONMENT, CreateEventW, CreateProcessW,
    DeleteProcThreadAttributeList, EXTENDED_STARTUPINFO_PRESENT, GetCurrentProcess,
    GetExitCodeProcess, InitializeProcThreadAttributeList, LPPROC_THREAD_ATTRIBUTE_LIST,
    PROC_THREAD_ATTRIBUTE_HANDLE_LIST, PROC_THREAD_ATTRIBUTE_JOB_LIST, PROCESS_INFORMATION,
    RegisterWaitForSingleObject, STARTF_USESTDHANDLES, STARTUPINFOEXW, TerminateProcess,
    UnregisterWaitEx, UpdateProcThreadAttribute, WT_EXECUTEINWAITTHREAD, WT_EXECUTEONLYONCE,
    WaitForSingleObject,
};

/// Bytes each frame pipe buffers in the kernel, in each direction it carries.
const PIPE_BUFFER: u32 = 64 * 1024;

/// What a worker process starts as. The environment is the whole block the
/// worker sees.
pub(crate) struct WorkerLaunch<'a> {
    pub(crate) program: &'a Path,
    pub(crate) args: &'a [OsString],
    pub(crate) env: &'a BTreeMap<OsString, OsString>,
    pub(crate) current_dir: Option<&'a Path>,
}

/// The host's ends of a worker's frame pipes, and the client ends the worker
/// inherits.
pub(crate) struct FramePipes {
    requests: NamedPipeServer,
    responses: NamedPipeServer,
    requests_client: OwnedHandle,
    responses_client: OwnedHandle,
}

impl FramePipes {
    /// Creates both pipes under fresh names and opens their client ends.
    ///
    /// Only the pipe's owner may open it, each pipe allows one instance, and the
    /// host opens a pipe's client end right after creating it, so no other
    /// process can connect. `first_pipe_instance` fails the creation if another
    /// process already made the name.
    pub(crate) async fn create() -> io::Result<Self> {
        let mut nonce = [0_u8; 8];
        getrandom::fill(&mut nonce).map_err(io::Error::other)?;
        let base = format!(
            r"\\.\pipe\ripht-{}-{:016x}",
            std::process::id(),
            u64::from_ne_bytes(nonce),
        );
        let requests_name = format!("{base}-in");
        let responses_name = format!("{base}-out");

        // `OwnerOnly` holds a raw pointer, so it ends before the first `.await`.
        let (requests, requests_client, responses, responses_client) = {
            let security = OwnerOnly::new()?;
            let mut requests_options = server_options();
            requests_options
                .access_inbound(false)
                .out_buffer_size(PIPE_BUFFER)
                .in_buffer_size(0);
            // SAFETY: `security` holds a valid `SECURITY_ATTRIBUTES` for the call.
            let requests = unsafe {
                requests_options
                    .create_with_security_attributes_raw(&requests_name, security.as_ptr())?
            };
            let requests_client = open_client(&requests_name, GENERIC_READ)?;
            let mut responses_options = server_options();
            responses_options
                .access_outbound(false)
                .in_buffer_size(PIPE_BUFFER)
                .out_buffer_size(0);
            // SAFETY: as above.
            let responses = unsafe {
                responses_options
                    .create_with_security_attributes_raw(&responses_name, security.as_ptr())?
            };
            let responses_client = open_client(&responses_name, GENERIC_WRITE)?;

            (requests, requests_client, responses, responses_client)
        };

        requests.connect().await?;
        responses.connect().await?;

        Ok(Self {
            requests,
            responses,
            requests_client,
            responses_client,
        })
    }

    /// The [`WORKER_CHANNEL_ENV`](ripht_php_protocol::WORKER_CHANNEL_ENV) value
    /// naming the client ends a worker inherits.
    pub(crate) fn channel_value(&self) -> OsString {
        OsString::from(format!(
            "{},{}",
            self.requests_client.as_raw_handle() as usize,
            self.responses_client.as_raw_handle() as usize,
        ))
    }

    /// The client ends, for the worker's handle list.
    pub(crate) fn client_handles(&self) -> [HANDLE; 2] {
        [
            self.requests_client.as_raw_handle(),
            self.responses_client.as_raw_handle(),
        ]
    }

    /// The host's request writer and response reader, closing this process's
    /// copies of the client ends.
    pub(crate) fn into_host_ends(self) -> (NamedPipeServer, NamedPipeServer) {
        (self.requests, self.responses)
    }
}

/// A non-inheritable `SECURITY_ATTRIBUTES` whose descriptor grants the object's
/// owner alone full access (SDDL `D:P(A;;GA;;;OW)`). The default pipe
/// descriptor also lets Everyone and Anonymous read.
struct OwnerOnly {
    attributes: SECURITY_ATTRIBUTES,
}

impl OwnerOnly {
    fn new() -> io::Result<Self> {
        let sddl = wide(OsStr::new("D:P(A;;GA;;;OW)"));
        let mut descriptor: PSECURITY_DESCRIPTOR = std::ptr::null_mut();

        // SAFETY: `sddl` is NUL-terminated and outlives the call; `descriptor`
        // is a valid out pointer, and the size out parameter may be null.
        let converted = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl.as_ptr(),
                SDDL_REVISION_1,
                &raw mut descriptor,
                std::ptr::null_mut(),
            )
        };

        if converted == 0 {
            return Err(io::Error::last_os_error());
        }

        Ok(Self {
            attributes: SECURITY_ATTRIBUTES {
                nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
                lpSecurityDescriptor: descriptor,
                bInheritHandle: 0,
            },
        })
    }

    fn as_ptr(&self) -> *mut c_void {
        (&raw const self.attributes).cast_mut().cast()
    }
}

impl Drop for OwnerOnly {
    fn drop(&mut self) {
        // SAFETY: the descriptor came from
        // `ConvertStringSecurityDescriptorToSecurityDescriptorW`, which allocates
        // it with `LocalAlloc`, and is freed once.
        unsafe {
            LocalFree(self.attributes.lpSecurityDescriptor as HLOCAL);
        }
    }
}

fn server_options() -> ServerOptions {
    let mut options = ServerOptions::new();
    options
        .first_pipe_instance(true)
        .max_instances(1)
        .reject_remote_clients(true)
        .pipe_mode(PipeMode::Byte);
    options
}

/// Opens a pipe's client end for synchronous I/O, not inheritable.
fn open_client(name: &str, access: u32) -> io::Result<OwnedHandle> {
    let name = wide(OsStr::new(name));

    // SAFETY: `name` is NUL-terminated and outlives the call; a null security
    // descriptor makes the handle non-inheritable.
    let handle = unsafe {
        CreateFileW(
            name.as_ptr(),
            access,
            0,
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

/// A worker process in its own job object.
///
/// Fields drop in order: the exit wait is unregistered first, then the job
/// handle closes, which ends the worker and every process it started.
pub(crate) struct JobProcess {
    exit: HandleWait,
    _job: OwnedHandle,
    process: OwnedHandle,
    pid: u32,
}

impl JobProcess {
    /// Starts `launch` with `inherited` as the only handles it receives beyond
    /// its standard streams: stdin on `NUL`, and duplicates of this process's
    /// stdout and stderr (`NUL` for a stream this process does not have).
    ///
    /// # Errors
    ///
    /// Returns the error a handle, job or spawn call reported, or
    /// `InvalidInput` for a batch file as the program (`cmd.exe` would parse its
    /// arguments again), a program path holding a quote, an environment name
    /// that is empty or holds `=` past its first character, or any value
    /// holding a NUL; nothing is left running then.
    pub(crate) fn spawn(launch: &WorkerLaunch<'_>, inherited: &[HANDLE]) -> io::Result<Self> {
        ensure_not_batch_file(launch.program)?;
        let application = wide_checked(launch.program.as_os_str())?;
        let mut command_line = command_line(launch.program.as_os_str(), launch.args)?;
        let environment = environment(launch.env)?;
        let current_dir = launch
            .current_dir
            .map(|directory| wide_checked(directory.as_os_str()))
            .transpose()?;
        let job = kill_on_close_job()?;

        let stdin = open_nul()?;
        let stdout = duplicate_std(STD_OUTPUT_HANDLE)?;
        let stderr = duplicate_std(STD_ERROR_HANDLE)?;
        let mut listed = vec![
            stdin.as_raw_handle(),
            stdout.as_raw_handle(),
            stderr.as_raw_handle(),
        ];
        listed.extend_from_slice(inherited);
        let jobs = [job.as_raw_handle()];
        let window = if has_console() { 0 } else { CREATE_NO_WINDOW };

        let mut attributes = AttributeList::new(&listed, &jobs)?;
        // SAFETY: an all-zero `STARTUPINFOEXW` is a valid value; every field the
        // call reads is set below.
        let mut startup: STARTUPINFOEXW = unsafe { std::mem::zeroed() };

        startup.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
        startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
        startup.StartupInfo.hStdInput = listed[0];
        startup.StartupInfo.hStdOutput = listed[1];
        startup.StartupInfo.hStdError = listed[2];
        startup.lpAttributeList = attributes.as_mut_ptr();

        // SAFETY: an all-zero `PROCESS_INFORMATION` is a valid out value.
        let mut information: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };

        {
            let _serialized = crate::process::lock_spawns();

            if let Err(error) = set_inheritable(&listed) {
                clear_inheritable(&listed);

                return Err(error);
            }

            // SAFETY: every pointer is valid for the call: `application`,
            // `environment` and `current_dir` are NUL-terminated and outlive it,
            // `command_line` is a writable NUL-terminated buffer, `startup` names
            // an initialized attribute list whose arrays (`listed`, `jobs`)
            // outlive the call, and `information` is a valid out pointer.
            let created = unsafe {
                CreateProcessW(
                    application.as_ptr(),
                    command_line.as_mut_ptr(),
                    std::ptr::null(),
                    std::ptr::null(),
                    1,
                    CREATE_UNICODE_ENVIRONMENT | EXTENDED_STARTUPINFO_PRESENT | window,
                    environment.as_ptr().cast::<c_void>(),
                    current_dir
                        .as_ref()
                        .map_or(std::ptr::null(), |directory| directory.as_ptr()),
                    &raw const startup.StartupInfo,
                    &raw mut information,
                )
            };
            let error = io::Error::last_os_error();

            clear_inheritable(&listed);

            if created == 0 {
                return Err(error);
            }
        }

        drop(attributes);

        // SAFETY: `CreateProcessW` succeeded, so both handles are open and owned
        // by this process alone from here on.
        let (process, thread) = unsafe {
            (
                OwnedHandle::from_raw_handle(information.hProcess as RawHandle),
                OwnedHandle::from_raw_handle(information.hThread as RawHandle),
            )
        };

        drop(thread);

        // A failed registration drops `job`, which ends the process just started.
        let exit = HandleWait::register(&process)?;

        Ok(Self {
            exit,
            _job: job,
            process,
            pid: information.dwProcessId,
        })
    }

    pub(crate) fn id(&self) -> u32 {
        self.pid
    }

    pub(crate) fn try_wait(&self) -> io::Result<Option<ExitStatus>> {
        // SAFETY: `process` is an open process handle owned by `self`.
        match unsafe { WaitForSingleObject(self.process.as_raw_handle(), 0) } {
            WAIT_OBJECT_0 => {}
            WAIT_FAILED => return Err(io::Error::last_os_error()),
            _ => return Ok(None),
        }

        let mut code = 0_u32;

        // SAFETY: `process` is open and `code` is a valid out pointer.
        if unsafe { GetExitCodeProcess(self.process.as_raw_handle(), &raw mut code) } == 0 {
            return Err(io::Error::last_os_error());
        }

        Ok(Some(ExitStatus::from_raw(code)))
    }

    /// Ends the worker itself; dropping `self` ends the rest of its job.
    pub(crate) fn kill(&self) -> io::Result<()> {
        if self.try_wait()?.is_some() {
            return Ok(());
        }

        // SAFETY: `process` is an open process handle owned by `self`.
        if unsafe { TerminateProcess(self.process.as_raw_handle(), 1) } == 0 {
            let error = io::Error::last_os_error();

            // The worker exited between the check and the call.
            return match self.try_wait()? {
                Some(_) => Ok(()),
                None => Err(error),
            };
        }

        Ok(())
    }

    pub(crate) async fn wait(&self) -> io::Result<ExitStatus> {
        loop {
            if let Some(status) = self.try_wait()? {
                return Ok(status);
            }

            self.exit.signaled().await;
        }
    }
}

/// Hears from this process's workers that the console they share is closing.
///
/// Windows tells the processes on a console one at a time, so a host that
/// waited for its own turn would hear only once its workers had ended.
#[doc(hidden)]
pub struct ConsoleClosing {
    wait: HandleWait,
    _event: OwnedHandle,
}

impl ConsoleClosing {
    /// Creates the event the workers set. Call before any worker starts.
    ///
    /// # Errors
    ///
    /// The error Windows reported for the event or the wait on it.
    pub fn listen() -> io::Result<Self> {
        let name = wide(OsStr::new(&console_closing_event(std::process::id())));

        // SAFETY: `name` is NUL-terminated and outlives the call; null
        // attributes make the handle non-inheritable.
        let handle = unsafe { CreateEventW(std::ptr::null(), 1, 0, name.as_ptr()) };

        if handle.is_null() {
            return Err(io::Error::last_os_error());
        }

        // SAFETY: `CreateEventW` succeeded, so `handle` is open and owned here.
        let event = unsafe { OwnedHandle::from_raw_handle(handle as RawHandle) };

        Ok(Self {
            wait: HandleWait::register(&event)?,
            _event: event,
        })
    }

    /// Returns once a worker has said the console is closing.
    pub async fn heard(&self) {
        self.wait.signaled().await;
    }
}

struct HandleSignal {
    signaled: AtomicBool,
    notify: Notify,
}

/// A thread-pool wait on a process or event handle.
struct HandleWait {
    wait: usize,
    signal: Arc<HandleSignal>,
}

impl HandleWait {
    fn register(handle: &OwnedHandle) -> io::Result<Self> {
        let signal = Arc::new(HandleSignal {
            signaled: AtomicBool::new(false),
            notify: Notify::new(),
        });
        let mut wait: HANDLE = std::ptr::null_mut();

        // SAFETY: `handle` is open; the context points at `signal`, which
        // `HandleWait` keeps alive until `UnregisterWaitEx` has waited out every
        // callback.
        let registered = unsafe {
            RegisterWaitForSingleObject(
                &raw mut wait,
                handle.as_raw_handle(),
                Some(handle_signaled),
                Arc::as_ptr(&signal).cast::<c_void>(),
                u32::MAX,
                WT_EXECUTEONLYONCE | WT_EXECUTEINWAITTHREAD,
            )
        };

        if registered == 0 {
            return Err(io::Error::last_os_error());
        }

        Ok(Self {
            wait: wait as usize,
            signal,
        })
    }

    async fn signaled(&self) {
        let notified = self.signal.notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();

        if !self.signal.signaled.load(Ordering::Acquire) {
            notified.await;
        }
    }
}

impl Drop for HandleWait {
    fn drop(&mut self) {
        // SAFETY: `wait` came from `RegisterWaitForSingleObject` and is
        // unregistered once. `INVALID_HANDLE_VALUE` makes the call return only
        // after a running callback has finished with `signal`.
        unsafe {
            UnregisterWaitEx(self.wait as HANDLE, INVALID_HANDLE_VALUE);
        }
    }
}

/// Nothing here can panic: an unwind out of an `extern "system"` function aborts.
unsafe extern "system" fn handle_signaled(context: *mut c_void, _timed_out: bool) {
    // SAFETY: the context is the `HandleSignal` its `HandleWait` keeps alive until
    // this callback can no longer run.
    let signal = unsafe { &*context.cast::<HandleSignal>() };

    signal.signaled.store(true, Ordering::Release);
    signal.notify.notify_waiters();
}

/// A job object whose last handle closing ends every process in it.
///
/// It sets neither breakaway limit, so what a process in it starts is in it too.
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

    limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;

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

/// Clears `HANDLE_FLAG_INHERIT` on every handle in `handles`, which must all have
/// started non-inheritable. A handle whose flag cannot be cleared is closed
/// moments later by its owner, so a failure here never decides the spawn's
/// outcome.
fn clear_inheritable(handles: &[HANDLE]) {
    for &handle in handles {
        // SAFETY: each handle is open for the call and owned by the caller;
        // `SetHandleInformation` only clears its inherit flag.
        unsafe {
            SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0);
        }
    }
}

/// A `PROC_THREAD_ATTRIBUTE_LIST` holding a `HANDLE_LIST` and a `JOB_LIST`,
/// deleted on drop. The arrays it points at must outlive every use of the list.
struct AttributeList {
    storage: Vec<usize>,
}

impl AttributeList {
    fn new(handles: &[HANDLE], jobs: &[HANDLE]) -> io::Result<Self> {
        let mut size = 0_usize;

        // SAFETY: a null list with a size out pointer only reports the size
        // needed; the call fails with `ERROR_INSUFFICIENT_BUFFER` by design.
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
        // `size_of_val(values)` bytes and the caller keeps it alive while the
        // list is used.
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

/// A non-inheritable duplicate of this process's standard handle `which`, or
/// the `NUL` device when the process has none or it cannot be duplicated.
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
        return open_nul();
    }

    // SAFETY: `DuplicateHandle` succeeded, so `duplicate` is open and owned here.
    Ok(unsafe { OwnedHandle::from_raw_handle(duplicate as RawHandle) })
}

/// `"program" arg ...` as a NUL-terminated UTF-16 command line, each argument
/// quoted the way `CommandLineToArgvW` and the CRT split it back.
///
/// # Errors
///
/// `InvalidInput` for a program holding `"`, which a program name cannot
/// escape, or any part holding a NUL.
fn command_line(program: &OsStr, args: &[OsString]) -> io::Result<Vec<u16>> {
    let quote = u16::from(b'"');
    let backslash = u16::from(b'\\');
    let mut line = vec![quote];
    let program: Vec<u16> = program.encode_wide().collect();

    if program.contains(&quote) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "a worker program path holds a quote",
        ));
    }

    line.extend(&program);
    line.push(quote);

    for arg in args {
        let arg: Vec<u16> = arg.encode_wide().collect();
        let needs_quotes = arg.is_empty()
            || arg
                .iter()
                .any(|&unit| unit == u16::from(b' ') || unit == u16::from(b'\t') || unit == quote);

        line.push(u16::from(b' '));

        if !needs_quotes {
            line.extend(&arg);
            continue;
        }

        line.push(quote);
        let mut backslashes = 0_usize;

        for &unit in &arg {
            if unit == backslash {
                backslashes += 1;
                continue;
            }
            let escaped = if unit == quote {
                backslashes * 2 + 1
            } else {
                backslashes
            };
            line.extend(std::iter::repeat_n(backslash, escaped));
            line.push(unit);
            backslashes = 0;
        }

        line.extend(std::iter::repeat_n(backslash, backslashes * 2));
        line.push(quote);
    }

    if line.contains(&0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "a worker argument holds a NUL",
        ));
    }

    line.push(0);

    Ok(line)
}

/// `env` as a double-NUL-terminated UTF-16 block, sorted by name as Windows
/// compares names: without regard to case.
fn environment(env: &BTreeMap<OsString, OsString>) -> io::Result<Vec<u16>> {
    let mut variables: Vec<(&OsString, &OsString)> = env.iter().collect();

    variables.sort_by_cached_key(|(name, _)| name.to_string_lossy().to_uppercase());

    let mut block = Vec::new();

    for (name, value) in variables {
        // A leading `=` belongs to the name: Windows keeps each drive's
        // current directory as `=C:` and its like.
        if name.is_empty()
            || name
                .encode_wide()
                .skip(1)
                .any(|unit| unit == u16::from(b'='))
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "a worker environment name is empty or holds '='",
            ));
        }

        let entry_start = block.len();

        block.extend(name.encode_wide());
        block.push(u16::from(b'='));
        block.extend(value.encode_wide());

        if block[entry_start..].contains(&0) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "a worker environment entry holds a NUL",
            ));
        }

        block.push(0);
    }

    if block.is_empty() {
        block.push(0);
    }

    block.push(0);

    Ok(block)
}

/// Whether this process is attached to a console, with or without a window.
fn has_console() -> bool {
    let mut processes = [0_u32; 1];

    // SAFETY: `processes` is a writable array of the length passed.
    unsafe { GetConsoleProcessList(processes.as_mut_ptr(), 1) != 0 }
}

/// Refuses a `.bat` or `.cmd` program: `CreateProcessW` runs it through
/// `cmd.exe`, which parses the arguments again by its own rules.
fn ensure_not_batch_file(program: &Path) -> io::Result<()> {
    let batch = program
        .extension()
        .and_then(OsStr::to_str)
        .is_some_and(|extension| {
            extension.eq_ignore_ascii_case("bat") || extension.eq_ignore_ascii_case("cmd")
        });

    if batch {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "a worker program cannot be a batch file",
        ));
    }

    Ok(())
}

/// `value` as a NUL-terminated UTF-16 string.
fn wide(value: &OsStr) -> Vec<u16> {
    value.encode_wide().chain(std::iter::once(0)).collect()
}

/// [`wide`], refusing a value that already holds a NUL.
fn wide_checked(value: &OsStr) -> io::Result<Vec<u16>> {
    if value.encode_wide().any(|unit| unit == 0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "a worker path holds a NUL",
        ));
    }

    Ok(wide(value))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::ffi::OsString;
    use std::fs::File;
    use std::io::Write;
    use std::mem::ManuallyDrop;
    use std::os::windows::fs::FileExt;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle, RawHandle};
    use std::os::windows::process::CommandExt;
    use std::path::{Path, PathBuf};
    use std::time::{Duration, Instant};

    use windows_sys::Win32::Foundation::{
        ERROR_ACCESS_DENIED, HANDLE_FLAG_INHERIT, SetHandleInformation, WAIT_OBJECT_0, WAIT_TIMEOUT,
    };
    use windows_sys::Win32::System::Console::GetConsoleProcessList;
    use windows_sys::Win32::System::Threading::{
        CREATE_BREAKAWAY_FROM_JOB, OpenProcess, PROCESS_SYNCHRONIZE, PROCESS_TERMINATE,
        TerminateProcess, WaitForSingleObject,
    };

    use super::{JobProcess, WorkerLaunch};

    const FIXTURE: &str = "windows_worker::tests::worker_fixture";
    const ROLE: &str = "RIPHT_TEST_ROLE";
    const REPORT: &str = "RIPHT_TEST_REPORT";

    /// Runs as a worker child when one of these tests starts this binary.
    #[test]
    #[ignore = "a child process the Windows worker tests start"]
    fn worker_fixture() {
        let report = std::env::var_os(REPORT)
            .map(PathBuf::from)
            .expect("report path");
        let role = std::env::var(ROLE).expect("fixture role");
        let mut output = File::create(&report).expect("report");

        match role.as_str() {
            "handles" => {
                let listed = read_handle(&std::env::var("RIPHT_TEST_LISTED").expect("listed"));
                let unlisted =
                    read_handle(&std::env::var("RIPHT_TEST_UNLISTED").expect("unlisted"));
                write!(output, "listed={listed} unlisted={unlisted}").expect("write");
            }
            "args" => {
                let args: Vec<String> = std::env::args()
                    .skip_while(|arg| arg != "--")
                    .skip(1)
                    .collect();
                write!(output, "{}", args.join("\u{1}")).expect("write");
            }
            "console" => {
                let host: u32 = std::env::var("RIPHT_TEST_HOST_PID")
                    .expect("host")
                    .parse()
                    .expect("pid");
                let mut processes = [0_u32; 64];
                // SAFETY: `processes` is a writable array of the length passed.
                let count = unsafe { GetConsoleProcessList(processes.as_mut_ptr(), 64) } as usize;
                let shared = processes[..count.min(64)].contains(&host);
                print!("worker-stdout");
                std::io::stdout().flush().expect("flush");
                write!(output, "shares_host_console={shared}").expect("write");
            }
            "console-host" => {
                let worker_report = report.with_extension("worker");
                let env = fixture_env(
                    "console",
                    &worker_report,
                    &[("RIPHT_TEST_HOST_PID", std::process::id().to_string())],
                );
                let worker = spawn_fixture(&env, &[], &[]);
                while worker.try_wait().expect("try_wait").is_none() {
                    std::thread::sleep(Duration::from_millis(10));
                }
                write!(output, "done").expect("write");
            }
            "tree" => {
                let mut grandchild = fixture_command("sleep", &report.with_extension("grandchild"))
                    .spawn()
                    .expect("grandchild");
                write!(output, "{}", grandchild.id()).expect("write");
                std::thread::sleep(Duration::from_secs(60));
                let _ = grandchild.wait();
            }
            "ends-first" => {
                #[expect(
                    clippy::zombie_processes,
                    reason = "the process it starts outlives this one"
                )]
                let child = fixture_command("sleep", &report.with_extension("child"))
                    .spawn()
                    .expect("child");
                write!(output, "{}", child.id()).expect("write");
            }
            "orphan" => {
                let parent_report = report.with_extension("parent");
                fixture_command("ends-first", &parent_report)
                    .status()
                    .expect("parent");
                write!(output, "{}", report_text(&parent_report)).expect("write");
                std::thread::sleep(Duration::from_secs(60));
            }
            "breakaway" => {
                let started = fixture_command("exit", &report.with_extension("child"))
                    .creation_flags(CREATE_BREAKAWAY_FROM_JOB)
                    .spawn();
                let refusal = started.err().and_then(|error| error.raw_os_error());
                write!(output, "{refusal:?}").expect("write");
            }
            "host" => {
                let worker_report = report.with_extension("worker");
                let env = fixture_env("tree", &worker_report, &[]);
                let worker = spawn_fixture(&env, &[], &[]);
                write!(output, "{}", worker.id()).expect("write");
                drop(output);
                std::thread::sleep(Duration::from_secs(60));
                drop(worker);
            }
            "exit" => std::process::exit(7),
            "sleep" => std::thread::sleep(Duration::from_secs(60)),
            other => panic!("unknown fixture role {other}"),
        }
    }

    /// The text at the start of the file a handle value names in this process,
    /// or `none` when the value names nothing readable.
    fn read_handle(value: &str) -> String {
        let raw: usize = value.parse().expect("handle value");
        // SAFETY: the value may name nothing or an unrelated object; the handle
        // is only read through, never closed.
        let file = ManuallyDrop::new(unsafe { File::from_raw_handle(raw as RawHandle) });
        let mut buffer = [0_u8; 16];

        match file.seek_read(&mut buffer, 0) {
            Ok(read) => String::from_utf8_lossy(&buffer[..read]).into_owned(),
            Err(_) => "none".to_string(),
        }
    }

    fn fixture_env(
        role: &str,
        report: &Path,
        extra: &[(&str, String)],
    ) -> BTreeMap<OsString, OsString> {
        let mut env = BTreeMap::new();
        for name in ["SystemRoot", "PATH", "TEMP", "TMP"] {
            if let Some(value) = std::env::var_os(name) {
                env.insert(OsString::from(name), value);
            }
        }
        env.insert(OsString::from(ROLE), OsString::from(role));
        env.insert(OsString::from(REPORT), report.as_os_str().to_owned());
        for (name, value) in extra {
            env.insert(OsString::from(*name), OsString::from(value));
        }
        env
    }

    /// Starts this test binary as a worker running `env`'s fixture role.
    fn spawn_fixture(
        env: &BTreeMap<OsString, OsString>,
        extra_args: &[OsString],
        inherited: &[super::HANDLE],
    ) -> JobProcess {
        let program = std::env::current_exe().expect("test binary");
        let args = fixture_args(extra_args);
        let launch = WorkerLaunch {
            program: &program,
            args: &args,
            env,
            current_dir: None,
        };

        JobProcess::spawn(&launch, inherited).expect("spawn fixture")
    }

    /// This test binary as a process that runs the fixture's `role`.
    fn fixture_command(role: &str, report: &Path) -> std::process::Command {
        let mut command = std::process::Command::new(std::env::current_exe().expect("exe"));
        command
            .args(fixture_args(&[]))
            .env(ROLE, role)
            .env(REPORT, report);
        command
    }

    fn fixture_args(extra: &[OsString]) -> Vec<OsString> {
        let mut args: Vec<OsString> = [FIXTURE, "--exact", "--ignored", "--nocapture"]
            .into_iter()
            .map(OsString::from)
            .collect();
        if !extra.is_empty() {
            args.push(OsString::from("--"));
            args.extend(extra.iter().cloned());
        }
        args
    }

    fn report_text(path: &Path) -> String {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            if let Ok(text) = std::fs::read_to_string(path)
                && !text.is_empty()
            {
                return text;
            }
            assert!(Instant::now() < deadline, "no report at {}", path.display());
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Opens the running process that a fixture reports. Its PID names no other
    /// process while the handle is open.
    fn reported_process(report: &Path) -> OwnedHandle {
        let pid = report_text(report).parse().expect("reported PID");
        // SAFETY: `OpenProcess` reads only its three arguments.
        let process = unsafe { OpenProcess(PROCESS_SYNCHRONIZE | PROCESS_TERMINATE, 0, pid) };
        assert!(!process.is_null(), "process {pid} has ended");

        // SAFETY: `OpenProcess` succeeded, so `process` is open and owned here.
        unsafe { OwnedHandle::from_raw_handle(process) }
    }

    fn is_running(process: &OwnedHandle) -> bool {
        // SAFETY: `process` is open with `PROCESS_SYNCHRONIZE`.
        unsafe { WaitForSingleObject(process.as_raw_handle(), 0) == WAIT_TIMEOUT }
    }

    /// Waits up to 5 s for `process` to end by itself, and ends it otherwise.
    fn ends_by_itself(process: &OwnedHandle) -> bool {
        // SAFETY: `process` is open with the access both calls need.
        unsafe {
            let ended = WaitForSingleObject(process.as_raw_handle(), 5_000) == WAIT_OBJECT_0;
            if !ended {
                TerminateProcess(process.as_raw_handle(), 9);
            }

            ended
        }
    }

    fn file_with(dir: &Path, name: &str, contents: &str) -> File {
        let path = dir.join(name);
        std::fs::write(&path, contents).expect("write fixture file");
        File::open(path).expect("open fixture file")
    }

    #[tokio::test]
    async fn a_worker_inherits_only_its_listed_handles() {
        let dir = tempfile::tempdir().expect("temp dir");
        let listed = file_with(dir.path(), "listed", "listed-file");
        let unlisted = file_with(dir.path(), "unlisted", "unlisted-file");
        // SAFETY: `unlisted` is open; this marks it inheritable, as a handle
        // another part of the program made inheritable would be.
        assert_ne!(
            unsafe {
                SetHandleInformation(
                    unlisted.as_raw_handle(),
                    HANDLE_FLAG_INHERIT,
                    HANDLE_FLAG_INHERIT,
                )
            },
            0
        );
        let report = dir.path().join("report");
        let env = fixture_env(
            "handles",
            &report,
            &[
                (
                    "RIPHT_TEST_LISTED",
                    (listed.as_raw_handle() as usize).to_string(),
                ),
                (
                    "RIPHT_TEST_UNLISTED",
                    (unlisted.as_raw_handle() as usize).to_string(),
                ),
            ],
        );

        let worker = spawn_fixture(&env, &[], &[listed.as_raw_handle()]);
        let status = worker.wait().await.expect("wait");

        assert!(status.success(), "fixture failed: {status:?}");
        assert_eq!(report_text(&report), "listed=listed-file unlisted=none");
    }

    #[tokio::test]
    async fn a_worker_receives_its_arguments_unchanged() {
        let dir = tempfile::tempdir().expect("temp dir");
        let report = dir.path().join("report");
        let env = fixture_env("args", &report, &[]);
        let args: Vec<OsString> = [
            "plain",
            "two words",
            "",
            r#"say "hi""#,
            r"trailing\",
            r#"back\"slash"#,
            r"C:\dir with space\",
        ]
        .into_iter()
        .map(OsString::from)
        .collect();

        let worker = spawn_fixture(&env, &args, &[]);
        worker.wait().await.expect("wait");

        let received: Vec<String> = report_text(&report)
            .split('\u{1}')
            .map(str::to_string)
            .collect();
        let expected: Vec<String> = args
            .iter()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert_eq!(received, expected);
    }

    /// Starts the `console-host` fixture with `flags` and its stdout piped, and
    /// returns the worker's report and what reached the host's stdout.
    fn run_console_host(flags: u32) -> (String, String) {
        use std::io::Read;

        let dir = tempfile::tempdir().expect("temp dir");
        let report = dir.path().join("report");
        let mut host = fixture_command("console-host", &report)
            .creation_flags(flags)
            .stdout(std::process::Stdio::piped())
            .spawn()
            .expect("host fixture");
        let mut stdout = String::new();
        host.stdout
            .take()
            .expect("piped stdout")
            .read_to_string(&mut stdout)
            .expect("host stdout");
        host.wait().expect("host exit");
        report_text(&report);

        (report_text(&report.with_extension("worker")), stdout)
    }

    #[test]
    fn a_worker_shares_its_hosts_console() {
        const CREATE_NEW_CONSOLE: u32 = 0x0000_0010;

        let (worker, stdout) = run_console_host(CREATE_NEW_CONSOLE);

        assert_eq!(worker, "shares_host_console=true");
        assert!(stdout.contains("worker-stdout"), "host stdout: {stdout:?}");
    }

    #[test]
    fn a_host_with_a_console_but_no_window_shares_it() {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;

        let (worker, stdout) = run_console_host(CREATE_NO_WINDOW);

        assert_eq!(worker, "shares_host_console=true");
        assert!(stdout.contains("worker-stdout"), "host stdout: {stdout:?}");
    }

    #[test]
    fn a_batch_file_or_a_malformed_environment_name_is_refused() {
        let program = std::env::current_exe().expect("test binary");
        let args = fixture_args(&[]);
        let empty = BTreeMap::new();

        for batch in ["worker.bat", "worker.CMD"] {
            let launch = WorkerLaunch {
                program: &program.with_file_name(batch),
                args: &args,
                env: &empty,
                current_dir: None,
            };
            let error = JobProcess::spawn(&launch, &[])
                .err()
                .expect("batch file refused");
            assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput, "{batch}");
        }

        for name in ["", "A=B", "=C:=D"] {
            let env = BTreeMap::from([(OsString::from(name), OsString::from("value"))]);
            let launch = WorkerLaunch {
                program: &program,
                args: &args,
                env: &env,
                current_dir: None,
            };
            let error = JobProcess::spawn(&launch, &[]).err().expect("name refused");
            assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput, "{name:?}");
        }
    }

    #[test]
    fn a_host_without_a_console_starts_its_worker_on_a_hidden_one() {
        const DETACHED_PROCESS: u32 = 0x0000_0008;

        let (worker, stdout) = run_console_host(DETACHED_PROCESS);

        assert_eq!(worker, "shares_host_console=false");
        assert!(stdout.contains("worker-stdout"), "host stdout: {stdout:?}");
    }

    #[tokio::test]
    async fn wait_reports_the_exit_code_and_try_wait_sees_a_running_worker() {
        let dir = tempfile::tempdir().expect("temp dir");
        let sleeping_env = fixture_env("sleep", &dir.path().join("sleep"), &[]);
        let sleeping = spawn_fixture(&sleeping_env, &[], &[]);

        assert!(sleeping.try_wait().expect("try_wait").is_none());
        sleeping.kill().expect("kill");
        assert!(sleeping.wait().await.expect("wait").code().is_some());
        sleeping.kill().expect("kill after exit");

        let exiting_env = fixture_env("exit", &dir.path().join("exit"), &[]);
        let exiting = spawn_fixture(&exiting_env, &[], &[]);

        assert_eq!(exiting.wait().await.expect("wait").code(), Some(7));
    }

    #[tokio::test]
    async fn a_drive_directory_variable_reaches_the_worker() {
        let dir = tempfile::tempdir().expect("temp dir");
        let mut env = fixture_env("exit", &dir.path().join("exit"), &[]);
        env.insert(OsString::from("=C:"), OsString::from(r"C:\Windows"));
        let worker = spawn_fixture(&env, &[], &[]);

        assert_eq!(worker.wait().await.expect("wait").code(), Some(7));
    }

    #[tokio::test]
    async fn ending_a_worker_ends_the_processes_it_started() {
        for role in ["tree", "orphan"] {
            let dir = tempfile::tempdir().expect("temp dir");
            let report = dir.path().join("report");
            let worker = spawn_fixture(&fixture_env(role, &report, &[]), &[], &[]);
            let started = reported_process(&report);

            worker.kill().expect("kill");
            worker.wait().await.expect("wait");
            drop(worker);

            assert!(
                ends_by_itself(&started),
                "{role}: a process outlived the job"
            );
        }
    }

    #[tokio::test]
    async fn a_worker_that_ended_by_itself_leaves_its_processes_to_its_job() {
        let dir = tempfile::tempdir().expect("temp dir");
        let report = dir.path().join("report");
        let worker = spawn_fixture(&fixture_env("ends-first", &report, &[]), &[], &[]);
        let started = reported_process(&report);

        worker.wait().await.expect("wait");
        let outlived_worker = is_running(&started);
        drop(worker);

        assert!(ends_by_itself(&started), "a process outlived the job");
        assert!(outlived_worker, "the process ended before the job closed");
    }

    #[tokio::test]
    async fn a_worker_cannot_start_a_process_outside_its_job() {
        let dir = tempfile::tempdir().expect("temp dir");
        let report = dir.path().join("report");
        let worker = spawn_fixture(&fixture_env("breakaway", &report, &[]), &[], &[]);

        worker.wait().await.expect("wait");

        assert_eq!(
            report_text(&report),
            format!("{:?}", Some(ERROR_ACCESS_DENIED as i32))
        );
    }

    #[test]
    fn a_host_that_dies_takes_its_workers_and_their_children_with_it() {
        let dir = tempfile::tempdir().expect("temp dir");
        let report = dir.path().join("report");
        let mut host = fixture_command("host", &report)
            .spawn()
            .expect("host fixture");
        let worker = reported_process(&report);
        let grandchild = reported_process(&report.with_extension("worker"));

        host.kill().expect("terminate host");
        host.wait().expect("host exit");

        let worker_ended = ends_by_itself(&worker);
        let grandchild_ended = ends_by_itself(&grandchild);

        assert!(worker_ended, "the worker outlived its host");
        assert!(grandchild_ended, "the worker's child outlived its host");
    }
}
