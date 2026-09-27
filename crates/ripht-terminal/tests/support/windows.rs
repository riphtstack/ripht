use std::ffi::OsStr;
use std::fs::File;
use std::io::{self, Read};
use std::mem::{size_of, zeroed};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::process::{Child, Command, Stdio};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{
    ERROR_BROKEN_PIPE, GENERIC_READ, GENERIC_WRITE, HANDLE, INVALID_HANDLE_VALUE, WAIT_OBJECT_0,
    WAIT_TIMEOUT,
};
use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING, ReadFile,
};
use windows_sys::Win32::System::Console::{
    CONSOLE_SCREEN_BUFFER_INFO, COORD, ClosePseudoConsole, CreatePseudoConsole,
    FlushConsoleInputBuffer, GetConsoleMode, GetConsoleScreenBufferInfo, GetStdHandle, HPCON,
    INPUT_RECORD, ResizePseudoConsole, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE,
    SetConsoleMode, SetConsoleScreenBufferSize, SetStdHandle, WriteConsoleInputW,
};
use windows_sys::Win32::System::Pipes::CreatePipe;
use windows_sys::Win32::System::Threading::{
    CREATE_NEW_CONSOLE, CREATE_UNICODE_ENVIRONMENT, CreateProcessW, DeleteProcThreadAttributeList,
    EXTENDED_STARTUPINFO_PRESENT, GetExitCodeProcess, InitializeProcThreadAttributeList,
    PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE, PROCESS_INFORMATION, STARTUPINFOEXW, TerminateProcess,
    UpdateProcThreadAttribute, WaitForSingleObject,
};

const CONIN: [u16; 7] = [
    b'C' as u16,
    b'O' as u16,
    b'N' as u16,
    b'I' as u16,
    b'N' as u16,
    b'$' as u16,
    0,
];
const CONOUT: [u16; 8] = [
    b'C' as u16,
    b'O' as u16,
    b'N' as u16,
    b'O' as u16,
    b'U' as u16,
    b'T' as u16,
    b'$' as u16,
    0,
];

pub const DEADLINE: Duration = Duration::from_secs(10);

pub struct ConsoleHandles {
    pub input: OwnedHandle,
    pub output: OwnedHandle,
}

pub struct StandardHandleRestorer {
    input: HANDLE,
    output: HANDLE,
}

impl StandardHandleRestorer {
    pub fn capture() -> Self {
        // SAFETY: GetStdHandle has no preconditions and does not transfer ownership.
        unsafe {
            Self {
                input: GetStdHandle(STD_INPUT_HANDLE),
                output: GetStdHandle(STD_OUTPUT_HANDLE),
            }
        }
    }
}

impl Drop for StandardHandleRestorer {
    fn drop(&mut self) {
        // SAFETY: these are the process standard handles captured before the
        // fixture replaced them, and the process still owns them.
        unsafe {
            SetStdHandle(STD_INPUT_HANDLE, self.input);
            SetStdHandle(STD_OUTPUT_HANDLE, self.output);
        }
    }
}

pub fn bind_console_handles() -> io::Result<ConsoleHandles> {
    bind_console_handles_inner(true)
}

pub fn bind_console_handles_preserving_error() -> io::Result<ConsoleHandles> {
    bind_console_handles_inner(false)
}

fn bind_console_handles_inner(bind_error: bool) -> io::Result<ConsoleHandles> {
    let input = open_console_handle(CONIN.as_ptr(), GENERIC_READ | GENERIC_WRITE)?;
    let output = open_console_handle(CONOUT.as_ptr(), GENERIC_READ | GENERIC_WRITE)?;

    set_standard_handle(STD_INPUT_HANDLE, &input)?;
    set_standard_handle(STD_OUTPUT_HANDLE, &output)?;
    if bind_error {
        set_standard_handle(STD_ERROR_HANDLE, &output)?;
    }

    Ok(ConsoleHandles { input, output })
}

pub fn console_output_file() -> io::Result<File> {
    open_console_handle(CONOUT.as_ptr(), GENERIC_READ | GENERIC_WRITE).map(File::from)
}

pub fn current_input_mode() -> io::Result<u32> {
    // SAFETY: GetStdHandle has no preconditions and the result is only borrowed.
    let input = unsafe { GetStdHandle(STD_INPUT_HANDLE) };
    get_mode(input)
}

pub fn set_current_input_mode(mode: u32) -> io::Result<()> {
    // SAFETY: GetStdHandle has no preconditions and the result is only borrowed.
    let input = unsafe { GetStdHandle(STD_INPUT_HANDLE) };

    // SAFETY: the fixture binds STD_INPUT_HANDLE to CONIN$ before this call.
    if unsafe { SetConsoleMode(input, mode) } == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

pub struct StandardOutputReplacement<'a> {
    original: &'a OwnedHandle,
    active: bool,
}

impl StandardOutputReplacement<'_> {
    pub fn restore(mut self) -> io::Result<()> {
        set_standard_handle(STD_OUTPUT_HANDLE, self.original)?;
        self.active = false;
        Ok(())
    }
}

impl Drop for StandardOutputReplacement<'_> {
    fn drop(&mut self) {
        if self.active {
            let _ = set_standard_handle(STD_OUTPUT_HANDLE, self.original);
        }
    }
}

pub fn replace_standard_output<'a, T: AsRawHandle>(
    replacement: &T,
    original: &'a OwnedHandle,
) -> io::Result<StandardOutputReplacement<'a>> {
    set_standard_handle(STD_OUTPUT_HANDLE, replacement)?;
    Ok(StandardOutputReplacement {
        original,
        active: true,
    })
}

pub fn screen_buffer_info(output: &OwnedHandle) -> io::Result<CONSOLE_SCREEN_BUFFER_INFO> {
    // SAFETY: zero is a valid initial representation for this output structure.
    let mut info = unsafe { zeroed() };

    // SAFETY: `output` remains open and `info` is writable for the call.
    if unsafe { GetConsoleScreenBufferInfo(raw(output), &mut info) } == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(info)
    }
}

pub fn set_screen_buffer_size(output: &OwnedHandle, size: COORD) -> io::Result<()> {
    // SAFETY: `output` is an open console screen-buffer handle.
    if unsafe { SetConsoleScreenBufferSize(raw(output), size) } == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

pub fn write_input(input: &OwnedHandle, records: &[INPUT_RECORD]) -> io::Result<()> {
    // SAFETY: `input` is an open console-input handle.
    if unsafe { FlushConsoleInputBuffer(raw(input)) } == 0 {
        return Err(io::Error::last_os_error());
    }

    let length = u32::try_from(records.len()).expect("fixture record count fits u32");
    let mut written = 0;

    // SAFETY: the input slice remains valid and `written` is writable.
    let result = unsafe { WriteConsoleInputW(raw(input), records.as_ptr(), length, &mut written) };

    if result == 0 {
        Err(io::Error::last_os_error())
    } else if written != length {
        Err(io::Error::new(
            io::ErrorKind::WriteZero,
            "Windows accepted only part of the input fixture",
        ))
    } else {
        Ok(())
    }
}

pub fn spawn_classic_console(test_name: &str) -> io::Result<Child> {
    use std::os::windows::process::CommandExt;

    let mut command = Command::new(std::env::current_exe()?);
    command.args([
        test_name,
        "--exact",
        "--ignored",
        "--nocapture",
        "--test-threads=1",
    ]);

    command.creation_flags(CREATE_NEW_CONSOLE);
    command.stdout(Stdio::piped());
    command.stderr(Stdio::piped());
    command.spawn()
}

pub fn wait_for_child(child: &mut Child, deadline: Duration) -> io::Result<()> {
    let expires = Instant::now() + deadline;

    loop {
        if let Some(status) = child.try_wait()? {
            let mut stdout = String::new();
            let mut stderr = String::new();

            if let Some(mut output) = child.stdout.take() {
                output.read_to_string(&mut stdout)?;
            }
            if let Some(mut error) = child.stderr.take() {
                error.read_to_string(&mut stderr)?;
            }

            return if status.success() {
                Ok(())
            } else {
                Err(io::Error::other(format!(
                    "native Windows fixture exited with {status}; stdout={stdout:?}; stderr={stderr:?}"
                )))
            };
        }

        if Instant::now() >= expires {
            child.kill()?;
            let _ = child.wait();
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "native Windows fixture exceeded its deadline",
            ));
        }

        thread::sleep(Duration::from_millis(10));
    }
}

pub struct PseudoConsoleChild {
    pseudoconsole: HPCON,
    input: Option<OwnedHandle>,
    process: Option<OwnedHandle>,
    thread: Option<OwnedHandle>,
    output: Option<JoinHandle<io::Result<Vec<u8>>>>,
}

impl PseudoConsoleChild {
    pub fn spawn(test_name: &str, columns: i16, rows: i16) -> io::Result<Self> {
        let (pseudoconsole_input, host_input) = pipe()?;
        let (host_output, pseudoconsole_output) = pipe()?;
        let mut pseudoconsole = 0;

        // SAFETY: both pipe ends are open for the duration of the call and the
        // output pointer is writable.
        let result = unsafe {
            CreatePseudoConsole(
                COORD {
                    X: columns,
                    Y: rows,
                },
                raw(&pseudoconsole_input),
                raw(&pseudoconsole_output),
                0,
                &mut pseudoconsole,
            )
        };
        hresult(result)?;

        let process = spawn_in_pseudoconsole(pseudoconsole, test_name);
        drop(pseudoconsole_input);
        drop(pseudoconsole_output);

        let process = match process {
            Ok(process) => process,
            Err(error) => {
                // SAFETY: CreatePseudoConsole initialized this handle.
                unsafe { ClosePseudoConsole(pseudoconsole) };
                return Err(error);
            }
        };
        let output = thread::spawn(move || read_to_end(host_output));

        Ok(Self {
            pseudoconsole,
            input: Some(host_input),
            process: Some(process.0),
            thread: Some(process.1),
            output: Some(output),
        })
    }

    pub fn resize(&self, columns: i16, rows: i16) -> io::Result<()> {
        // SAFETY: this object owns an open pseudoconsole handle.
        hresult(unsafe {
            ResizePseudoConsole(
                self.pseudoconsole,
                COORD {
                    X: columns,
                    Y: rows,
                },
            )
        })
    }

    pub fn wait(mut self, deadline: Duration) -> io::Result<String> {
        let process = self.process.as_ref().expect("process is present");
        let expires = Instant::now() + deadline;

        loop {
            // SAFETY: the process handle remains open while waiting.
            match unsafe { WaitForSingleObject(raw(process), 10) } {
                WAIT_OBJECT_0 => break,
                WAIT_TIMEOUT if Instant::now() < expires => {}
                WAIT_TIMEOUT => {
                    terminate_and_wait(process, 124)?;
                    self.process.take();
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "ConPTY fixture exceeded its deadline",
                    ));
                }
                _ => return Err(io::Error::last_os_error()),
            }
        }

        let mut exit_code = 0;
        // SAFETY: the process handle is open and `exit_code` is writable.
        if unsafe { GetExitCodeProcess(raw(process), &mut exit_code) } == 0 {
            return Err(io::Error::last_os_error());
        }

        self.input.take();
        self.close_pseudoconsole();
        let bytes = self
            .output
            .take()
            .expect("output reader is present")
            .join()
            .map_err(|_| io::Error::other("ConPTY output reader panicked"))??;
        self.process.take();
        self.thread.take();

        if exit_code != 0 {
            return Err(io::Error::other(format!(
                "ConPTY fixture exited with code {exit_code} (0x{exit_code:08X}); output={:?}",
                String::from_utf8_lossy(&bytes)
            )));
        }

        String::from_utf8(bytes).map_err(io::Error::other)
    }

    fn close_pseudoconsole(&mut self) {
        if self.pseudoconsole != 0 {
            // SAFETY: this object owns the nonzero pseudoconsole handle.
            unsafe { ClosePseudoConsole(self.pseudoconsole) };
            self.pseudoconsole = 0;
        }
    }
}

impl Drop for PseudoConsoleChild {
    fn drop(&mut self) {
        if let Some(process) = &self.process {
            let _ = terminate_and_wait(process, 125);
        }

        self.process.take();
        self.thread.take();
        self.input.take();
        self.close_pseudoconsole();

        if let Some(output) = self.output.take() {
            let _ = output.join();
        }
    }
}

fn spawn_in_pseudoconsole(
    pseudoconsole: HPCON,
    test_name: &str,
) -> io::Result<(OwnedHandle, OwnedHandle)> {
    let executable = std::env::current_exe()?;
    let mut bytes = 0;

    // SAFETY: a null first call obtains the required buffer size.
    unsafe { InitializeProcThreadAttributeList(std::ptr::null_mut(), 1, 0, &mut bytes) };
    if bytes == 0 {
        return Err(io::Error::last_os_error());
    }

    let words = bytes.div_ceil(size_of::<usize>());
    let mut storage = vec![0_usize; words];
    let attributes = storage.as_mut_ptr().cast();

    // SAFETY: `storage` is pointer-aligned, large enough, and lives until the
    // attribute list is deleted after process creation.
    if unsafe { InitializeProcThreadAttributeList(attributes, 1, 0, &mut bytes) } == 0 {
        return Err(io::Error::last_os_error());
    }

    // SAFETY: the initialized attribute list and pseudoconsole handle remain
    // valid through CreateProcessW below. This attribute takes the handle
    // value itself rather than a pointer to the local HPCON variable.
    let updated = unsafe {
        UpdateProcThreadAttribute(
            attributes,
            0,
            PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE as usize,
            pseudoconsole as *const std::ffi::c_void,
            size_of::<HPCON>(),
            std::ptr::null_mut(),
            std::ptr::null(),
        )
    };
    if updated == 0 {
        // SAFETY: the list was initialized above.
        unsafe { DeleteProcThreadAttributeList(attributes) };
        return Err(io::Error::last_os_error());
    }

    let application = wide(executable.as_os_str());
    let command = format!(
        "\"{}\" {test_name} --exact --ignored --nocapture --test-threads=1",
        executable.display()
    );
    let mut command = wide(OsStr::new(&command));
    let mut startup = STARTUPINFOEXW::default();
    startup.StartupInfo.cb = u32::try_from(size_of::<STARTUPINFOEXW>()).unwrap();
    startup.lpAttributeList = attributes;
    let mut information = PROCESS_INFORMATION::default();

    // SAFETY: all pointers reference initialized storage through the call;
    // CreateProcessW is permitted to mutate the command-line buffer.
    let created = unsafe {
        CreateProcessW(
            application.as_ptr(),
            command.as_mut_ptr(),
            std::ptr::null::<SECURITY_ATTRIBUTES>(),
            std::ptr::null::<SECURITY_ATTRIBUTES>(),
            0,
            EXTENDED_STARTUPINFO_PRESENT | CREATE_UNICODE_ENVIRONMENT,
            std::ptr::null(),
            std::ptr::null(),
            (&raw const startup.StartupInfo),
            &mut information,
        )
    };

    // SAFETY: the list was initialized above and CreateProcessW has returned.
    unsafe { DeleteProcThreadAttributeList(attributes) };

    if created == 0 {
        return Err(io::Error::last_os_error());
    }

    // SAFETY: successful CreateProcessW transfers these two owned handles.
    Ok(unsafe {
        (
            OwnedHandle::from_raw_handle(information.hProcess.cast()),
            OwnedHandle::from_raw_handle(information.hThread.cast()),
        )
    })
}

fn pipe() -> io::Result<(OwnedHandle, OwnedHandle)> {
    let mut read: HANDLE = std::ptr::null_mut();
    let mut write: HANDLE = std::ptr::null_mut();

    // SAFETY: both output pointers are writable; null attributes request
    // non-inheritable handles, which are passed directly to ConPTY.
    if unsafe { CreatePipe(&mut read, &mut write, std::ptr::null(), 0) } == 0 {
        return Err(io::Error::last_os_error());
    }

    // SAFETY: CreatePipe returned two newly owned handles.
    Ok(unsafe {
        (
            OwnedHandle::from_raw_handle(read.cast()),
            OwnedHandle::from_raw_handle(write.cast()),
        )
    })
}

fn read_to_end(handle: OwnedHandle) -> io::Result<Vec<u8>> {
    let mut output = Vec::new();
    let mut buffer = [0_u8; 4096];

    loop {
        let mut read = 0;
        // SAFETY: `handle` and `buffer` remain valid; synchronous I/O requires
        // a null OVERLAPPED pointer.
        let result = unsafe {
            ReadFile(
                raw(&handle),
                buffer.as_mut_ptr(),
                u32::try_from(buffer.len()).unwrap(),
                &mut read,
                std::ptr::null_mut(),
            )
        };

        if result == 0 {
            let error = io::Error::last_os_error();
            return if error.raw_os_error() == Some(ERROR_BROKEN_PIPE as i32) {
                Ok(output)
            } else {
                Err(error)
            };
        }

        if read == 0 {
            return Ok(output);
        }

        output.extend_from_slice(&buffer[..read as usize]);
    }
}

fn terminate_and_wait(process: &OwnedHandle, exit_code: u32) -> io::Result<()> {
    // SAFETY: this terminates only the exact fixture process owned by the
    // PseudoConsoleChild.
    if unsafe { TerminateProcess(raw(process), exit_code) } == 0 {
        return Err(io::Error::last_os_error());
    }

    // SAFETY: the process handle remains open through the bounded wait.
    match unsafe { WaitForSingleObject(raw(process), 5_000) } {
        WAIT_OBJECT_0 => Ok(()),
        WAIT_TIMEOUT => Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "terminated ConPTY fixture did not exit",
        )),
        _ => Err(io::Error::last_os_error()),
    }
}

fn open_console_handle(name: *const u16, access: u32) -> io::Result<OwnedHandle> {
    // SAFETY: `name` points to a static, nul-terminated UTF-16 console name.
    let handle = unsafe {
        CreateFileW(
            name,
            access,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            std::ptr::null(),
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL,
            std::ptr::null_mut(),
        )
    };

    if handle == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }

    // SAFETY: CreateFileW returned a newly owned handle.
    Ok(unsafe { OwnedHandle::from_raw_handle(handle.cast()) })
}

fn set_standard_handle<T: AsRawHandle>(kind: u32, handle: &T) -> io::Result<()> {
    // SAFETY: the fixture keeps `handle` open until it replaces this standard
    // handle again or exits.
    if unsafe { SetStdHandle(kind, handle.as_raw_handle().cast()) } == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

fn get_mode(handle: HANDLE) -> io::Result<u32> {
    if handle.is_null() || handle == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }

    let mut mode = 0;
    // SAFETY: the handle is validated above and `mode` is writable.
    if unsafe { GetConsoleMode(handle, &mut mode) } == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(mode)
    }
}

fn hresult(result: i32) -> io::Result<()> {
    if result < 0 {
        Err(io::Error::from_raw_os_error(result & 0xffff))
    } else {
        Ok(())
    }
}

fn raw(handle: &OwnedHandle) -> HANDLE {
    handle.as_raw_handle().cast()
}

fn wide(value: &OsStr) -> Vec<u16> {
    value.encode_wide().chain(Some(0)).collect()
}
