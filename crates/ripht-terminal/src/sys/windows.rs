//! Windows console-mode preservation and visible-window coordinate adjustment.
//!
//! `crossterm` reads Windows console input records from the process's standard
//! handles. This adapter duplicates the console input handle so mode changes
//! stay bound to the captured console buffer, saves and restores the exact
//! Win32 input-mode `DWORD` without clobbering unrelated flags, and adjusts
//! crossterm's buffer-relative resize sizes and mouse columns to the visible
//! console window (`srWindow`).

use std::io;
use std::mem::MaybeUninit;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
#[cfg(test)]
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use windows_sys::Win32::Foundation::{
    DUPLICATE_SAME_ACCESS, DuplicateHandle, GENERIC_READ, HANDLE, INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows_sys::Win32::System::Console::{
    CONSOLE_SCREEN_BUFFER_INFO, ENABLE_ECHO_INPUT, ENABLE_EXTENDED_FLAGS, ENABLE_LINE_INPUT,
    ENABLE_MOUSE_INPUT, ENABLE_PROCESSED_INPUT, ENABLE_QUICK_EDIT_MODE,
    ENABLE_VIRTUAL_TERMINAL_INPUT, ENABLE_WINDOW_INPUT, GetConsoleMode, GetConsoleScreenBufferInfo,
    GetStdHandle, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, SetConsoleMode,
};
use windows_sys::Win32::System::Threading::GetCurrentProcess;

use crate::{TerminalEvent, TerminalMouseEvent, TerminalSize};

const COOKED_INPUT: u32 = ENABLE_PROCESSED_INPUT | ENABLE_LINE_INPUT | ENABLE_ECHO_INPUT;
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

/// Returns `true` when process standard output is attached to a Windows
/// console buffer that `GetConsoleMode` can inspect.
pub(crate) fn is_standard_output_console() -> bool {
    // SAFETY: GetStdHandle has no preconditions. GetConsoleMode only borrows
    // the returned process-table handle and writes to `mode` on success.
    let output = unsafe { GetStdHandle(STD_OUTPUT_HANDLE) };
    let mut mode = 0;

    !output.is_null()
        && output != INVALID_HANDLE_VALUE
        && unsafe { GetConsoleMode(output, &mut mode) } != 0
}

#[cfg(test)]
static FAIL_NEXT_SET_MODE: AtomicBool = AtomicBool::new(false);
#[cfg(test)]
static SET_MODE_ATTEMPTS: AtomicUsize = AtomicUsize::new(0);

/// Saved and active Win32 console input-mode state for one terminal session.
///
/// The duplicated `input` handle keeps `SetConsoleMode` attached to the console
/// buffer captured at activation, even if standard handles are later swapped.
pub(crate) struct WindowsInputMode {
    input: OwnedHandle,
    output: Option<OwnedHandle>,
    original_mode: u32,
    active_mode: u32,
    active: bool,
}

impl WindowsInputMode {
    /// Captures the current console input mode and switches to raw (and
    /// optionally window-event / mouse) mode.
    pub(crate) fn activate(window_events: bool, mouse: bool) -> io::Result<Self> {
        let input = duplicate_standard_input()?;
        let output = window_events.then(open_active_output).transpose()?;
        let original_mode = get_mode(&input)?;
        let active_mode = active_mode(original_mode, window_events, mouse);

        set_mode(&input, active_mode)?;

        Ok(Self {
            input,
            output,
            original_mode,
            active_mode,
            active: true,
        })
    }

    /// Restores the saved console input mode; failure leaves the mode marked
    /// active so restoration can be retried.
    pub(crate) fn restore(&mut self) -> io::Result<()> {
        if self.active {
            set_mode(&self.input, self.original_mode)?;
            self.active = false;
        }

        Ok(())
    }

    /// Reapplies the saved active console mode after a successful restore.
    pub(crate) fn reenter(&mut self) -> io::Result<()> {
        if !self.active {
            set_mode(&self.input, self.active_mode)?;
            self.active = true;
        }

        Ok(())
    }

    /// Returns `true` while the active raw console mode is currently applied.
    pub(crate) fn is_active(&self) -> bool {
        self.active
    }

    /// Adjusts crossterm's Windows buffer-relative resize and mouse coordinates
    /// to the visible console window (`srWindow`).
    pub(crate) fn correct_event(&self, event: TerminalEvent) -> io::Result<TerminalEvent> {
        match event {
            TerminalEvent::Resize(_) => {
                let (columns, rows) = visible_window_size(&self.screen_buffer_info()?)?;
                Ok(TerminalEvent::Resize(TerminalSize::new(rows, columns)))
            }
            TerminalEvent::Mouse(mouse) => {
                let info = self.screen_buffer_info()?;
                let column = window_relative_column(&info, mouse.column())?;
                Ok(TerminalEvent::Mouse(TerminalMouseEvent::new(
                    mouse.kind(),
                    column,
                    mouse.row(),
                    mouse.modifiers(),
                )))
            }
            event => Ok(event),
        }
    }

    fn screen_buffer_info(&self) -> io::Result<CONSOLE_SCREEN_BUFFER_INFO> {
        let output = self.output.as_ref().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "raw-only Windows terminal guard cannot correct input events",
            )
        })?;
        screen_buffer_info(output)
    }

    #[cfg(test)]
    pub(crate) fn original_mode(&self) -> u32 {
        self.original_mode
    }

    #[cfg(test)]
    pub(crate) fn active_mode(&self) -> u32 {
        self.active_mode
    }
}

fn active_mode(original: u32, window_events: bool, mouse: bool) -> u32 {
    let mut mode = original & !(COOKED_INPUT | ENABLE_MOUSE_INPUT);

    if window_events || mouse {
        mode &= !ENABLE_VIRTUAL_TERMINAL_INPUT;
        mode |= ENABLE_WINDOW_INPUT | ENABLE_EXTENDED_FLAGS;
    }

    if mouse {
        mode |= ENABLE_MOUSE_INPUT;
        mode &= !ENABLE_QUICK_EDIT_MODE;
    }

    mode
}

fn duplicate_standard_input() -> io::Result<OwnedHandle> {
    // SAFETY: GetStdHandle has no preconditions. The returned value is only
    // borrowed and is validated before it is passed to DuplicateHandle.
    let standard_input = unsafe { GetStdHandle(STD_INPUT_HANDLE) };

    if standard_input.is_null() || standard_input == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }

    // SAFETY: the pseudo-handle denotes this process for the duration of the
    // call, `standard_input` is validated above, and `duplicate` is writable.
    let process = unsafe { GetCurrentProcess() };
    let mut duplicate: HANDLE = std::ptr::null_mut();
    let duplicated = unsafe {
        DuplicateHandle(
            process,
            standard_input,
            process,
            &mut duplicate,
            0,
            0,
            DUPLICATE_SAME_ACCESS,
        )
    };

    if duplicated == 0 {
        return Err(io::Error::last_os_error());
    }

    // SAFETY: DuplicateHandle returned a new owned handle on success.
    Ok(unsafe { OwnedHandle::from_raw_handle(duplicate.cast()) })
}

fn open_active_output() -> io::Result<OwnedHandle> {
    // CONOUT$ opens the active console screen buffer without depending on a
    // redirected STD_OUTPUT_HANDLE.
    // SAFETY: CONOUT is a static, nul-terminated UTF-16 console name.
    let output = unsafe {
        CreateFileW(
            CONOUT.as_ptr(),
            GENERIC_READ,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            std::ptr::null(),
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL,
            std::ptr::null_mut(),
        )
    };

    if output == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }

    // SAFETY: CreateFileW returned a newly owned handle.
    Ok(unsafe { OwnedHandle::from_raw_handle(output.cast()) })
}

fn screen_buffer_info(output: &OwnedHandle) -> io::Result<CONSOLE_SCREEN_BUFFER_INFO> {
    let mut info = MaybeUninit::<CONSOLE_SCREEN_BUFFER_INFO>::uninit();

    // SAFETY: `output` remains open and `info` is writable for the call.
    if unsafe { GetConsoleScreenBufferInfo(output.as_raw_handle().cast(), info.as_mut_ptr()) } == 0
    {
        return Err(io::Error::last_os_error());
    }

    // SAFETY: GetConsoleScreenBufferInfo initialized `info` on success.
    Ok(unsafe { info.assume_init() })
}

fn visible_window_size(info: &CONSOLE_SCREEN_BUFFER_INFO) -> io::Result<(u16, u16)> {
    let columns = i32::from(info.srWindow.Right) - i32::from(info.srWindow.Left) + 1;
    let rows = i32::from(info.srWindow.Bottom) - i32::from(info.srWindow.Top) + 1;
    let columns = u16::try_from(columns).map_err(|_| invalid_window_geometry())?;
    let rows = u16::try_from(rows).map_err(|_| invalid_window_geometry())?;

    if columns == 0 || rows == 0 {
        return Err(invalid_window_geometry());
    }

    Ok((columns, rows))
}

fn window_relative_column(info: &CONSOLE_SCREEN_BUFFER_INFO, column: u16) -> io::Result<u16> {
    let column = i32::from(column) - i32::from(info.srWindow.Left);
    u16::try_from(column).map_err(|_| invalid_window_geometry())
}

fn invalid_window_geometry() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "Windows returned invalid console-window geometry",
    )
}

fn get_mode(input: &OwnedHandle) -> io::Result<u32> {
    let mut mode = 0;

    // SAFETY: `input` remains open for the call and `mode` is writable.
    let result = unsafe { GetConsoleMode(input.as_raw_handle().cast(), &mut mode) };

    if result == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(mode)
    }
}

fn set_mode(input: &OwnedHandle, mode: u32) -> io::Result<()> {
    #[cfg(test)]
    SET_MODE_ATTEMPTS.fetch_add(1, Ordering::SeqCst);

    #[cfg(test)]
    if FAIL_NEXT_SET_MODE.swap(false, Ordering::SeqCst) {
        return Err(io::Error::other("injected Windows SetConsoleMode failure"));
    }

    // SAFETY: `input` remains open for the call and refers to the captured
    // console input buffer when activation succeeded.
    let result = unsafe { SetConsoleMode(input.as_raw_handle().cast(), mode) };

    if result == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use windows_sys::Win32::Foundation::{ERROR_ACCESS_DENIED, GENERIC_READ, GENERIC_WRITE};
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
    };
    use windows_sys::Win32::System::Console::{
        AllocConsole, COORD, FreeConsole, SMALL_RECT, SetStdHandle,
    };

    use super::*;

    static CONSOLE_TEST: Mutex<()> = Mutex::new(());
    const CONIN: [u16; 7] = [
        b'C' as u16,
        b'O' as u16,
        b'N' as u16,
        b'I' as u16,
        b'N' as u16,
        b'$' as u16,
        0,
    ];

    #[test]
    fn raw_mode_preserves_unrelated_bits() {
        let original = COOKED_INPUT | ENABLE_QUICK_EDIT_MODE | ENABLE_VIRTUAL_TERMINAL_INPUT;

        assert_eq!(
            active_mode(original, false, false),
            ENABLE_QUICK_EDIT_MODE | ENABLE_VIRTUAL_TERMINAL_INPUT
        );
    }

    #[test]
    fn event_mode_uses_input_records_and_preserves_unrelated_bits() {
        let unrelated = 0x1_0000;
        let original = COOKED_INPUT
            | ENABLE_MOUSE_INPUT
            | ENABLE_QUICK_EDIT_MODE
            | ENABLE_VIRTUAL_TERMINAL_INPUT
            | unrelated;

        assert_eq!(
            active_mode(original, true, false),
            ENABLE_QUICK_EDIT_MODE | ENABLE_WINDOW_INPUT | ENABLE_EXTENDED_FLAGS | unrelated
        );
    }

    #[test]
    fn mouse_mode_disables_quick_edit_without_clobbering_other_bits() {
        let unrelated = 0x1_0000;
        let original =
            COOKED_INPUT | ENABLE_QUICK_EDIT_MODE | ENABLE_VIRTUAL_TERMINAL_INPUT | unrelated;

        assert_eq!(
            active_mode(original, true, true),
            ENABLE_WINDOW_INPUT | ENABLE_EXTENDED_FLAGS | ENABLE_MOUSE_INPUT | unrelated
        );
    }

    #[test]
    fn post_normalization_corrections_use_visible_window_geometry() {
        let info = CONSOLE_SCREEN_BUFFER_INFO {
            dwSize: COORD { X: 240, Y: 500 },
            dwCursorPosition: COORD { X: 0, Y: 0 },
            wAttributes: 0,
            srWindow: SMALL_RECT {
                Left: 7,
                Top: 11,
                Right: 126,
                Bottom: 40,
            },
            dwMaximumWindowSize: COORD { X: 240, Y: 80 },
        };

        assert_eq!(visible_window_size(&info).unwrap(), (120, 30));
        assert_eq!(window_relative_column(&info, 12).unwrap(), 5);
    }

    #[test]
    fn adapter_captures_exact_original_and_active_modes() {
        let _serial = CONSOLE_TEST
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let console = TestConsole::bind().expect("test console should be available");
        let expected = active_mode(console.baseline_mode, true, true);

        let mut mode = WindowsInputMode::activate(true, true).expect("mode should activate");
        assert_eq!(mode.original_mode(), console.baseline_mode);
        assert_eq!(mode.active_mode(), expected);
        assert_eq!(console.mode().unwrap(), expected);

        mode.restore().expect("mode should restore");
        assert_eq!(console.mode().unwrap(), console.baseline_mode);
    }

    #[test]
    fn explicit_restore_failure_remains_retryable() {
        let _serial = CONSOLE_TEST
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let console = TestConsole::bind().expect("test console should be available");
        crate::raw_mode::reset_terminal_lease();

        let mut raw = crate::RawMode::enable().expect("raw mode should activate");
        FAIL_NEXT_SET_MODE.store(true, Ordering::SeqCst);

        assert!(matches!(
            raw.suspend(),
            Err(crate::TerminalControlError::Backend(_))
        ));
        assert!(raw.is_active());
        assert_ne!(console.mode().unwrap(), console.baseline_mode);

        raw.suspend().expect("second restoration should succeed");
        assert!(!raw.is_active());
        assert_eq!(console.mode().unwrap(), console.baseline_mode);
        drop(raw);

        crate::RawMode::enable()
            .expect("successful retry must release the terminal lease")
            .suspend()
            .expect("verification guard should restore");
    }

    #[test]
    fn failed_drop_restoration_poisons_the_terminal_lease() {
        let _serial = CONSOLE_TEST
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let console = TestConsole::bind().expect("test console should be available");
        crate::raw_mode::reset_terminal_lease();

        let raw = crate::RawMode::enable().expect("raw mode should activate");
        FAIL_NEXT_SET_MODE.store(true, Ordering::SeqCst);
        drop(raw);

        assert!(matches!(
            crate::RawMode::enable(),
            Err(crate::TerminalControlError::Poisoned)
        ));
        console
            .restore_baseline()
            .expect("fixture should restore the console mode");
        crate::raw_mode::reset_terminal_lease();
    }

    #[test]
    fn terminal_input_restore_failure_is_pending_and_retryable() {
        let _serial = CONSOLE_TEST
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let console = TestConsole::bind().expect("test console should be available");
        crate::raw_mode::reset_terminal_lease();

        let mut input =
            crate::TerminalInput::open(crate::TerminalInputConfig::default(), io::stdout())
                .expect("terminal input should activate");
        let attempts_before_restore = SET_MODE_ATTEMPTS.load(Ordering::SeqCst);
        FAIL_NEXT_SET_MODE.store(true, Ordering::SeqCst);

        assert!(matches!(
            input.suspend(),
            Err(crate::TerminalInputError::Backend(_))
        ));
        assert_eq!(input.state(), crate::TerminalInputState::RestorationPending);
        assert_eq!(
            SET_MODE_ATTEMPTS.load(Ordering::SeqCst),
            attempts_before_restore + 1
        );
        assert_ne!(console.mode().unwrap(), console.baseline_mode);

        input.suspend().expect("explicit retry should restore");
        assert_eq!(input.state(), crate::TerminalInputState::Suspended);
        assert_eq!(console.mode().unwrap(), console.baseline_mode);
        assert_eq!(
            SET_MODE_ATTEMPTS.load(Ordering::SeqCst),
            attempts_before_restore + 2
        );
        drop(input);

        crate::TerminalInput::open(crate::TerminalInputConfig::default(), io::stdout())
            .expect("successful retry must release the terminal lease")
            .suspend()
            .expect("verification session should suspend");
    }

    #[test]
    fn terminal_input_failed_drop_poison_uses_one_final_mode_attempt() {
        let _serial = CONSOLE_TEST
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let console = TestConsole::bind().expect("test console should be available");
        crate::raw_mode::reset_terminal_lease();

        let input = crate::TerminalInput::open(crate::TerminalInputConfig::default(), io::stdout())
            .expect("terminal input should activate");
        let attempts_before_drop = SET_MODE_ATTEMPTS.load(Ordering::SeqCst);
        FAIL_NEXT_SET_MODE.store(true, Ordering::SeqCst);
        drop(input);

        assert_eq!(
            SET_MODE_ATTEMPTS.load(Ordering::SeqCst),
            attempts_before_drop + 1,
            "TerminalInput and RawMode must not both retry during Drop"
        );
        assert!(matches!(
            crate::TerminalInput::open(crate::TerminalInputConfig::default(), io::stdout()),
            Err(crate::TerminalInputError::Poisoned)
        ));
        assert_eq!(
            SET_MODE_ATTEMPTS.load(Ordering::SeqCst),
            attempts_before_drop + 1
        );

        console
            .restore_baseline()
            .expect("fixture should restore the console mode");
        crate::raw_mode::reset_terminal_lease();
    }

    struct TestConsole {
        input: OwnedHandle,
        previous_input: HANDLE,
        original_mode: u32,
        baseline_mode: u32,
        allocated: bool,
    }

    impl TestConsole {
        fn bind() -> io::Result<Self> {
            FAIL_NEXT_SET_MODE.store(false, Ordering::SeqCst);
            SET_MODE_ATTEMPTS.store(0, Ordering::SeqCst);
            // SAFETY: AllocConsole has no preconditions. ERROR_ACCESS_DENIED
            // means this test process already has a console to open.
            let allocated = unsafe { AllocConsole() } != 0;
            if !allocated {
                let error = io::Error::last_os_error();
                if error.raw_os_error() != Some(ERROR_ACCESS_DENIED as i32) {
                    return Err(error);
                }
            }

            // SAFETY: CONIN is a static, nul-terminated UTF-16 console name.
            let input = unsafe {
                CreateFileW(
                    CONIN.as_ptr(),
                    GENERIC_READ | GENERIC_WRITE,
                    FILE_SHARE_READ | FILE_SHARE_WRITE,
                    std::ptr::null(),
                    OPEN_EXISTING,
                    FILE_ATTRIBUTE_NORMAL,
                    std::ptr::null_mut(),
                )
            };
            if input == INVALID_HANDLE_VALUE {
                return Err(io::Error::last_os_error());
            }

            // SAFETY: CreateFileW returned a newly owned console handle.
            let input = unsafe { OwnedHandle::from_raw_handle(input.cast()) };
            let original_mode = get_mode(&input)?;
            let baseline_mode = original_mode | COOKED_INPUT;
            // Bypass the injected adapter so fixture cleanup always works.
            set_console_mode(&input, baseline_mode)?;
            // SAFETY: GetStdHandle has no preconditions and returns a borrowed
            // process-table value retained only for SetStdHandle in Drop.
            let previous_input = unsafe { GetStdHandle(STD_INPUT_HANDLE) };

            // This is the final fallible operation so no later error can leave
            // STD_INPUT_HANDLE referring to a dropped fixture handle.
            // SAFETY: `input` remains owned by this fixture until Drop.
            if unsafe { SetStdHandle(STD_INPUT_HANDLE, input.as_raw_handle().cast()) } == 0 {
                return Err(io::Error::last_os_error());
            }

            Ok(Self {
                input,
                previous_input,
                original_mode,
                baseline_mode,
                allocated,
            })
        }

        fn mode(&self) -> io::Result<u32> {
            get_mode(&self.input)
        }

        fn restore_baseline(&self) -> io::Result<()> {
            set_console_mode(&self.input, self.baseline_mode)
        }
    }

    impl Drop for TestConsole {
        fn drop(&mut self) {
            FAIL_NEXT_SET_MODE.store(false, Ordering::SeqCst);
            SET_MODE_ATTEMPTS.store(0, Ordering::SeqCst);
            let _ = set_console_mode(&self.input, self.original_mode);
            // SAFETY: `previous_input` is the borrowed process-table value
            // captured before this fixture replaced STD_INPUT_HANDLE.
            unsafe { SetStdHandle(STD_INPUT_HANDLE, self.previous_input) };
            if self.allocated {
                // SAFETY: this fixture attached the process to this console.
                unsafe { FreeConsole() };
            }
            crate::raw_mode::reset_terminal_lease();
        }
    }

    fn set_console_mode(input: &OwnedHandle, mode: u32) -> io::Result<()> {
        // SAFETY: `input` remains open for the duration of the call.
        if unsafe { SetConsoleMode(input.as_raw_handle().cast(), mode) } == 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }
}
