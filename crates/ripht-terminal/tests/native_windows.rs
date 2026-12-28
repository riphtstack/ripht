//! Native Windows console and ConPTY capability, event, and restoration proof.

#![cfg(windows)]

mod support {
    pub mod windows;
}

use std::ffi::OsStr;
use std::fs::OpenOptions;
use std::io;
use std::panic;
use std::thread;
use std::time::{Duration, Instant};

use ripht_terminal::{
    ColorCapability, KeyboardEnhancementFlags, RawMode, TerminalEvent, TerminalFacts,
    TerminalInput, TerminalInputConfig, TerminalInputError, TerminalInputModes, TerminalInputWait,
    TerminalKeyCode, TerminalKeyEventKind, TerminalKeyModifiers, TerminalMouseButton,
    TerminalMouseEventKind, UnsupportedInputMode, inspect_terminal,
};
use support::windows::{
    DEADLINE, PseudoConsoleChild, StandardHandleRestorer, bind_console_handles,
    bind_console_handles_preserving_error, console_output_file, current_input_mode,
    replace_standard_output, screen_buffer_info, set_current_input_mode, set_screen_buffer_size,
    spawn_classic_console, wait_for_child, write_input,
};
use windows_sys::Win32::System::Console::{
    COORD, ENABLE_ECHO_INPUT, ENABLE_EXTENDED_FLAGS, ENABLE_LINE_INPUT, ENABLE_MOUSE_INPUT,
    ENABLE_PROCESSED_INPUT, ENABLE_QUICK_EDIT_MODE, ENABLE_VIRTUAL_TERMINAL_INPUT,
    ENABLE_WINDOW_INPUT, FOCUS_EVENT, FOCUS_EVENT_RECORD, FROM_LEFT_1ST_BUTTON_PRESSED,
    INPUT_RECORD, INPUT_RECORD_0, KEY_EVENT, KEY_EVENT_RECORD, KEY_EVENT_RECORD_0,
    LEFT_ALT_PRESSED, MOUSE_EVENT, MOUSE_EVENT_RECORD, NUMLOCK_ON, SHIFT_PRESSED,
    WINDOW_BUFFER_SIZE_EVENT, WINDOW_BUFFER_SIZE_RECORD,
};

#[test]
fn classic_console_proves_modes_facts_events_and_restoration() -> io::Result<()> {
    let mut child = spawn_classic_console("classic_console_fixture")?;
    wait_for_child(&mut child, DEADLINE)
}

#[test]
fn conpty_proves_facts_size_and_mode_restoration() -> io::Result<()> {
    let child = PseudoConsoleChild::spawn("conpty_fixture", 80, 25)?;
    child.resize(123, 42)?;
    let output = child.wait(DEADLINE)?;

    assert!(
        output.contains("RIPHT_CONPTY_OK"),
        "fixture marker missing; output={output:?}"
    );

    Ok(())
}

#[test]
#[ignore = "launched inside an isolated classic Windows console"]
fn classic_console_fixture() -> io::Result<()> {
    let _standard_handles = StandardHandleRestorer::capture();
    let handles = bind_console_handles_preserving_error()?;
    let initial_mode = current_input_mode()?;
    let requested_baseline = initial_mode
        | ENABLE_PROCESSED_INPUT
        | ENABLE_LINE_INPUT
        | ENABLE_ECHO_INPUT
        | ENABLE_WINDOW_INPUT
        | ENABLE_EXTENDED_FLAGS
        | ENABLE_QUICK_EDIT_MODE
        | ENABLE_VIRTUAL_TERMINAL_INPUT;
    set_current_input_mode(requested_baseline)?;
    let baseline = current_input_mode()?;

    prove_explicit_restore_and_reentry(baseline)?;
    prove_drop_paths(baseline)?;
    prove_terminal_facts(&handles)?;
    prove_unsupported_modes_do_not_mutate(&handles, baseline)?;
    prove_input_events_and_resize(&handles, baseline)?;
    prove_alt_codes_reach_the_reader_as_presses(&handles)?;
    prove_unrequested_focus_is_filtered(&handles, baseline)?;

    set_current_input_mode(initial_mode)?;
    Ok(())
}

#[test]
#[ignore = "launched inside a Windows pseudoconsole"]
fn conpty_fixture() -> io::Result<()> {
    let handles = bind_console_handles()?;
    let input_facts = inspect_terminal(&handles.input, None, None, false);
    let output_facts = wait_for_terminal_size(&handles.output, 123, 42)?;

    assert!(input_facts.is_terminal());
    assert_eq!(input_facts.size(), None);
    assert!(output_facts.is_terminal());
    assert_eq!(
        output_facts
            .size()
            .map(|size| (size.columns(), size.rows())),
        Some((123, 42))
    );

    let baseline = current_input_mode()?;
    let mut input = TerminalInput::open(
        TerminalInputConfig::new(TerminalInputModes::MOUSE, KeyboardEnhancementFlags::empty()),
        console_output_file()?,
    )
    .map_err(io::Error::other)?;
    assert!(input.is_active());
    input.suspend().map_err(io::Error::other)?;
    assert_eq!(current_input_mode()?, baseline);

    println!("RIPHT_CONPTY_OK");
    Ok(())
}

fn prove_explicit_restore_and_reentry(baseline: u32) -> io::Result<()> {
    let mut mode = RawMode::enable().map_err(io::Error::other)?;
    let expected = baseline
        & !(ENABLE_PROCESSED_INPUT | ENABLE_LINE_INPUT | ENABLE_ECHO_INPUT | ENABLE_MOUSE_INPUT);

    assert!(mode.is_active());
    assert_eq!(current_input_mode()?, expected);

    mode.suspend().map_err(io::Error::other)?;
    assert!(!mode.is_active());
    assert_eq!(current_input_mode()?, baseline);
    mode.suspend().map_err(io::Error::other)?;
    assert_eq!(current_input_mode()?, baseline);

    mode.resume().map_err(io::Error::other)?;
    assert!(mode.is_active());
    assert_eq!(current_input_mode()?, expected);
    mode.suspend().map_err(io::Error::other)?;
    assert_eq!(current_input_mode()?, baseline);
    Ok(())
}

fn prove_drop_paths(baseline: u32) -> io::Result<()> {
    {
        let input = TerminalInput::open(TerminalInputConfig::default(), console_output_file()?)
            .map_err(io::Error::other)?;
        assert!(input.is_active());
    }
    assert_eq!(current_input_mode()?, baseline);

    fn error_scope() -> io::Result<()> {
        let _input = TerminalInput::open(TerminalInputConfig::default(), console_output_file()?)
            .map_err(io::Error::other)?;
        Err(io::Error::other("intentional fixture error"))
    }

    assert_eq!(
        error_scope().unwrap_err().to_string(),
        "intentional fixture error"
    );
    assert_eq!(current_input_mode()?, baseline);

    let unwind = panic::catch_unwind(|| {
        let _input = TerminalInput::open(
            TerminalInputConfig::default(),
            console_output_file().unwrap(),
        )
        .unwrap();
        panic!("intentional fixture panic");
    });
    assert!(unwind.is_err());
    assert_eq!(current_input_mode()?, baseline);
    Ok(())
}

fn prove_terminal_facts(handles: &support::windows::ConsoleHandles) -> io::Result<()> {
    let input = inspect_terminal(&handles.input, None, None, false);
    let output = inspect_terminal(
        &handles.output,
        Some(OsStr::new("xterm-256color")),
        None,
        false,
    );
    let buffer = screen_buffer_info(&handles.output)?;
    let columns = u16::try_from(buffer.srWindow.Right - buffer.srWindow.Left + 1).unwrap();
    let rows = u16::try_from(buffer.srWindow.Bottom - buffer.srWindow.Top + 1).unwrap();

    assert!(input.is_terminal());
    assert_eq!(input.size(), None);
    assert_eq!(input.color(), ColorCapability::Ansi16);
    assert!(output.is_terminal());
    assert_eq!(output.color(), ColorCapability::Ansi256);
    assert_eq!(
        output.size().map(|size| (size.columns(), size.rows())),
        Some((columns, rows))
    );

    let path = std::env::temp_dir().join(format!(
        "ripht-terminal-redirected-{}.txt",
        std::process::id()
    ));
    let redirected = OpenOptions::new()
        .create(true)
        .truncate(true)
        .read(true)
        .write(true)
        .open(&path)?;
    assert_eq!(
        inspect_terminal(&redirected, None, None, false),
        TerminalFacts::Redirected
    );
    drop(redirected);
    std::fs::remove_file(path)?;
    Ok(())
}

fn prove_unsupported_modes_do_not_mutate(
    handles: &support::windows::ConsoleHandles,
    baseline: u32,
) -> io::Result<()> {
    let paste = TerminalInput::open(
        TerminalInputConfig::new(
            TerminalInputModes::BRACKETED_PASTE,
            KeyboardEnhancementFlags::empty(),
        ),
        console_output_file()?,
    )
    .err()
    .expect("bracketed paste must be rejected on Windows");
    assert!(matches!(
        paste,
        TerminalInputError::Unsupported(UnsupportedInputMode::BracketedPaste)
    ));
    assert_eq!(current_input_mode()?, baseline);

    let keyboard = TerminalInput::open(
        TerminalInputConfig::new(
            TerminalInputModes::empty(),
            KeyboardEnhancementFlags::REPORT_EVENT_TYPES,
        ),
        console_output_file()?,
    )
    .err()
    .expect("keyboard enhancement must be rejected on Windows");
    assert!(matches!(
        keyboard,
        TerminalInputError::Unsupported(UnsupportedInputMode::KeyboardEnhancement)
    ));
    assert_eq!(current_input_mode()?, baseline);

    let path = std::env::temp_dir().join(format!(
        "ripht-terminal-mouse-redirected-{}.txt",
        std::process::id()
    ));
    let redirected = OpenOptions::new()
        .create(true)
        .truncate(true)
        .read(true)
        .write(true)
        .open(&path)?;
    let stdout = replace_standard_output(&redirected, &handles.output)?;
    let mouse = TerminalInput::open(
        TerminalInputConfig::new(TerminalInputModes::MOUSE, KeyboardEnhancementFlags::empty()),
        console_output_file()?,
    )
    .err()
    .expect("mouse input must reject redirected process stdout");
    assert!(matches!(mouse, TerminalInputError::MouseOutputNotTerminal));
    assert_eq!(current_input_mode()?, baseline);
    stdout.restore()?;
    drop(redirected);
    std::fs::remove_file(path)?;
    Ok(())
}

fn prove_input_events_and_resize(
    handles: &support::windows::ConsoleHandles,
    baseline: u32,
) -> io::Result<()> {
    let mut input = TerminalInput::open(
        TerminalInputConfig::new(
            TerminalInputModes::MOUSE | TerminalInputModes::FOCUS,
            KeyboardEnhancementFlags::empty(),
        ),
        console_output_file()?,
    )
    .map_err(io::Error::other)?;
    let buffer = screen_buffer_info(&handles.output)?;
    let expected = (baseline
        & !(ENABLE_PROCESSED_INPUT
            | ENABLE_LINE_INPUT
            | ENABLE_ECHO_INPUT
            | ENABLE_QUICK_EDIT_MODE
            | ENABLE_VIRTUAL_TERMINAL_INPUT))
        | ENABLE_WINDOW_INPUT
        | ENABLE_EXTENDED_FLAGS
        | ENABLE_MOUSE_INPUT;
    assert_eq!(current_input_mode()?, expected);

    write_input(&handles.input, &[key_record(true)])?;
    match read_terminal_event(&mut input)? {
        TerminalEvent::Key(key) => {
            assert_eq!(key.code(), TerminalKeyCode::Character('A'));
            assert_eq!(key.kind(), TerminalKeyEventKind::Press);
            assert!(key.modifiers().contains(TerminalKeyModifiers::SHIFT));
        }
        event => panic!("expected key press, got {event:?}"),
    }

    write_input(&handles.input, &[key_record(false)])?;
    match read_terminal_event(&mut input)? {
        TerminalEvent::Key(key) => assert_eq!(key.kind(), TerminalKeyEventKind::Release),
        event => panic!("expected key release, got {event:?}"),
    }

    write_input(&handles.input, &[key_record(true)])?;
    assert!(matches!(
        input.wait(Some(Instant::now())).map_err(io::Error::other)?,
        TerminalInputWait::Event(TerminalEvent::Key(_))
    ));
    input.waker().wake().map_err(io::Error::other)?;
    input.waker().wake().map_err(io::Error::other)?;
    assert_eq!(
        input.wait(Some(Instant::now())).map_err(io::Error::other)?,
        TerminalInputWait::Woken
    );

    let mouse_row = buffer.srWindow.Top + 3;
    write_input(&handles.input, &[mouse_record(mouse_row)])?;
    match read_terminal_event(&mut input)? {
        TerminalEvent::Mouse(mouse) => {
            assert_eq!(
                mouse.kind(),
                TerminalMouseEventKind::Down(TerminalMouseButton::Left)
            );
            assert_eq!((mouse.column(), mouse.row()), (2, 3));
        }
        event => panic!("expected mouse event, got {event:?}"),
    }

    write_input(&handles.input, &[focus_record(true)])?;
    assert_eq!(read_terminal_event(&mut input)?, TerminalEvent::FocusGained);
    write_input(&handles.input, &[focus_record(false)])?;
    assert_eq!(read_terminal_event(&mut input)?, TerminalEvent::FocusLost);

    let enlarged = COORD {
        X: buffer
            .dwSize
            .X
            .checked_add(7)
            .expect("console buffer width must leave fixture headroom"),
        Y: buffer
            .dwSize
            .Y
            .checked_add(7)
            .expect("console buffer height must leave fixture headroom"),
    };
    set_screen_buffer_size(&handles.output, enlarged)?;
    let enlarged_info = screen_buffer_info(&handles.output)?;

    write_input(
        &handles.input,
        &[resize_record(
            enlarged_info.dwSize.X,
            enlarged_info.dwSize.Y,
        )],
    )?;
    let size = read_resize_event(&mut input)?;
    let expected_columns =
        u16::try_from(enlarged_info.srWindow.Right - enlarged_info.srWindow.Left + 1).unwrap();
    let expected_rows =
        u16::try_from(enlarged_info.srWindow.Bottom - enlarged_info.srWindow.Top + 1).unwrap();
    assert_eq!(
        (size.columns(), size.rows()),
        (expected_columns, expected_rows),
        "Ripht must correct Crossterm's buffer dimensions to the visible window"
    );
    set_screen_buffer_size(&handles.output, buffer.dwSize)?;

    input.suspend().map_err(io::Error::other)?;
    assert_eq!(current_input_mode()?, baseline);
    input.resume().map_err(io::Error::other)?;
    assert!(input.is_active());
    input.suspend().map_err(io::Error::other)?;
    assert_eq!(current_input_mode()?, baseline);
    Ok(())
}

fn wait_for_terminal_size(
    output: &std::os::windows::io::OwnedHandle,
    columns: u16,
    rows: u16,
) -> io::Result<TerminalFacts> {
    let expires = Instant::now() + DEADLINE;

    loop {
        let facts = inspect_terminal(output, None, None, false);
        if facts
            .size()
            .is_some_and(|size| (size.columns(), size.rows()) == (columns, rows))
        {
            return Ok(facts);
        }

        if Instant::now() >= expires {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!("ConPTY did not reach {columns}x{rows}; last facts={facts:?}"),
            ));
        }

        thread::sleep(Duration::from_millis(10));
    }
}

fn prove_unrequested_focus_is_filtered(
    handles: &support::windows::ConsoleHandles,
    baseline: u32,
) -> io::Result<()> {
    let mut input = TerminalInput::open(TerminalInputConfig::default(), console_output_file()?)
        .map_err(io::Error::other)?;
    write_input(&handles.input, &[focus_record(true), key_record(true)])?;

    assert!(matches!(
        read_terminal_event(&mut input)?,
        TerminalEvent::Key(_)
    ));
    input.suspend().map_err(io::Error::other)?;
    assert_eq!(current_input_mode()?, baseline);
    Ok(())
}

fn read_terminal_event(input: &mut TerminalInput) -> io::Result<TerminalEvent> {
    match input
        .wait(Some(Instant::now() + DEADLINE))
        .map_err(io::Error::other)?
    {
        TerminalInputWait::Event(event) => Ok(event),
        TerminalInputWait::Woken | TerminalInputWait::Deadline => Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "deadline waiting for native Windows input event",
        )),
        _ => Err(io::Error::other("unknown terminal input wait result")),
    }
}

fn read_resize_event(input: &mut TerminalInput) -> io::Result<ripht_terminal::TerminalSize> {
    loop {
        if let TerminalEvent::Resize(size) = read_terminal_event(input)? {
            return Ok(size);
        }
    }
}

/// Conhost's records for Alt+0233 (NumLock on): Alt down, the numpad digits pressed and released with
/// Alt held, and Alt released carrying the character. Then `é` typed on a key of its own, down and up.
/// The reader gets one press of `é` for the Alt code and the plain key's own press and release: no
/// digit, and no second press.
fn prove_alt_codes_reach_the_reader_as_presses(
    handles: &support::windows::ConsoleHandles,
) -> io::Result<()> {
    const VK_MENU: u16 = 0x12;
    const VK_NUMPAD0: u16 = 0x60;
    const E_ACUTE: u16 = 0x00e9;
    let held = LEFT_ALT_PRESSED | NUMLOCK_ON;

    let mut records = vec![console_key(VK_MENU, 0, true, held)];
    for digit in [0, 2, 3, 3] {
        records.push(console_key(VK_NUMPAD0 + digit, 0, true, held));
        records.push(console_key(VK_NUMPAD0 + digit, 0, false, held));
    }
    records.push(console_key(VK_MENU, E_ACUTE, false, NUMLOCK_ON));
    records.push(console_key(0xde, E_ACUTE, true, NUMLOCK_ON));
    records.push(console_key(0xde, E_ACUTE, false, NUMLOCK_ON));

    let mut input = TerminalInput::open(TerminalInputConfig::default(), console_output_file()?)
        .map_err(io::Error::other)?;
    write_input(&handles.input, &records)?;

    let mut keys = Vec::new();
    for _ in 0..3 {
        match read_terminal_event(&mut input)? {
            TerminalEvent::Key(key) => keys.push((key.code(), key.kind())),
            event => panic!("expected a key, got {event:?}"),
        }
    }
    input.suspend().map_err(io::Error::other)?;

    assert_eq!(
        keys,
        [
            (TerminalKeyCode::Character('é'), TerminalKeyEventKind::Press),
            (TerminalKeyCode::Character('é'), TerminalKeyEventKind::Press),
            (
                TerminalKeyCode::Character('é'),
                TerminalKeyEventKind::Release
            ),
        ],
    );
    Ok(())
}

fn console_key(virtual_key: u16, character: u16, down: bool, state: u32) -> INPUT_RECORD {
    INPUT_RECORD {
        EventType: KEY_EVENT as u16,
        Event: INPUT_RECORD_0 {
            KeyEvent: KEY_EVENT_RECORD {
                bKeyDown: down.into(),
                wRepeatCount: 1,
                wVirtualKeyCode: virtual_key,
                wVirtualScanCode: 0,
                uChar: KEY_EVENT_RECORD_0 {
                    UnicodeChar: character,
                },
                dwControlKeyState: state,
            },
        },
    }
}

fn key_record(down: bool) -> INPUT_RECORD {
    INPUT_RECORD {
        EventType: KEY_EVENT as u16,
        Event: INPUT_RECORD_0 {
            KeyEvent: KEY_EVENT_RECORD {
                bKeyDown: down.into(),
                wRepeatCount: 1,
                wVirtualKeyCode: b'A' as u16,
                wVirtualScanCode: 0x1e,
                uChar: KEY_EVENT_RECORD_0 {
                    UnicodeChar: b'A' as u16,
                },
                dwControlKeyState: SHIFT_PRESSED,
            },
        },
    }
}

fn mouse_record(row: i16) -> INPUT_RECORD {
    INPUT_RECORD {
        EventType: MOUSE_EVENT as u16,
        Event: INPUT_RECORD_0 {
            MouseEvent: MOUSE_EVENT_RECORD {
                dwMousePosition: COORD { X: 2, Y: row },
                dwButtonState: FROM_LEFT_1ST_BUTTON_PRESSED,
                dwControlKeyState: 0,
                dwEventFlags: 0,
            },
        },
    }
}

fn focus_record(focused: bool) -> INPUT_RECORD {
    INPUT_RECORD {
        EventType: FOCUS_EVENT as u16,
        Event: INPUT_RECORD_0 {
            FocusEvent: FOCUS_EVENT_RECORD {
                bSetFocus: focused.into(),
            },
        },
    }
}

fn resize_record(columns: i16, rows: i16) -> INPUT_RECORD {
    INPUT_RECORD {
        EventType: WINDOW_BUFFER_SIZE_EVENT as u16,
        Event: INPUT_RECORD_0 {
            WindowBufferSizeEvent: WINDOW_BUFFER_SIZE_RECORD {
                dwSize: COORD {
                    X: columns,
                    Y: rows,
                },
            },
        },
    }
}
