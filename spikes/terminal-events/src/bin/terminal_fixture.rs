use std::env;
use std::io::{self, IsTerminal, Read, Write};
use std::os::fd::AsFd;
use std::process::ExitCode;
use std::thread;
use std::time::Duration;

use ripht_terminal_events_spike::{
    ColorCapability, RawMode, TerminalFacts, TerminalSize, inspect_terminal,
};
use rustix::process::{Signal, getpid, kill_process};
use signal_hook::consts::signal::{SIGHUP, SIGINT, SIGTERM, SIGTSTP, SIGWINCH};
use signal_hook::iterator::Signals;

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("ERROR {error}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> io::Result<()> {
    match env::args().nth(1).as_deref() {
        Some("probe") => probe(),
        Some("events") => events(),
        Some("normal") => exit_path(ExitPath::Normal),
        Some("error") => exit_path(ExitPath::Error),
        Some("panic") => exit_path(ExitPath::Panic),
        Some("signal") => signal_exit(),
        Some("suspend") => suspend(),
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected probe, events, normal, error, panic, signal, or suspend",
        )),
    }
}

fn probe() -> io::Result<()> {
    let stdin = io::stdin();
    let stdout = io::stdout();
    let term = env::var_os("TERM");
    let colorterm = env::var_os("COLORTERM");
    let no_color = env::var_os("NO_COLOR").is_some();
    let stdin_facts = inspect_terminal(
        stdin.as_fd(),
        term.as_deref(),
        colorterm.as_deref(),
        no_color,
    );
    let stdout_facts = inspect_terminal(
        stdout.as_fd(),
        term.as_deref(),
        colorterm.as_deref(),
        no_color,
    );

    println!("STDIN {}", facts(&stdin_facts));
    println!("STDOUT {}", facts(&stdout_facts));
    println!("STDIN_STD {}", stdin.is_terminal());
    println!("STDOUT_STD {}", stdout.is_terminal());

    Ok(())
}

fn facts(facts: &TerminalFacts) -> String {
    let size = facts.size.map_or_else(|| "none".to_owned(), size_string);
    let foreground = facts
        .foreground_process_group
        .map_or_else(|| "none".to_owned(), |pid| pid.to_string());
    let color = match facts.color {
        ColorCapability::None => "none",
        ColorCapability::Ansi16 => "ansi16",
        ColorCapability::Ansi256 => "ansi256",
        ColorCapability::TrueColor => "truecolor",
    };

    format!(
        "tty={} size={size} color={color} foreground={foreground} owns_foreground={}",
        facts.is_terminal, facts.owns_foreground
    )
}

fn size_string(size: TerminalSize) -> String {
    format!("{}x{}", size.rows, size.columns)
}

fn events() -> io::Result<()> {
    let stdin = io::stdin();
    let mut raw = RawMode::enable(stdin.as_fd())?;
    let mut signals = Signals::new([SIGWINCH, SIGINT, SIGTERM, SIGHUP])?;
    let mut bytes = [0_u8; 64];

    ready()?;

    loop {
        for signal in signals.pending() {
            match signal {
                SIGWINCH => {
                    let facts = inspect_terminal(stdin.as_fd(), None, None, false);
                    let size = facts.size.ok_or_else(|| {
                        io::Error::new(io::ErrorKind::Unsupported, "terminal has no size")
                    })?;

                    println!("RESIZE {}", size_string(size));
                    io::stdout().flush()?;
                }
                SIGINT | SIGTERM | SIGHUP => {
                    raw.restore()?;
                    return Ok(());
                }
                _ => unreachable!(),
            }
        }

        let read = stdin.lock().read(&mut bytes)?;

        if read == 0 {
            continue;
        }

        if bytes[..read] == [0x04] {
            return Ok(());
        }

        println!("KEY {}", hex(&bytes[..read]));
        io::stdout().flush()?;
    }
}

fn hex(bytes: &[u8]) -> String {
    let mut encoded = String::with_capacity(bytes.len() * 2);

    for byte in bytes {
        use std::fmt::Write as _;

        write!(encoded, "{byte:02x}").expect("writing to String cannot fail");
    }

    encoded
}

enum ExitPath {
    Normal,
    Error,
    Panic,
}

fn exit_path(path: ExitPath) -> io::Result<()> {
    let stdin = io::stdin();
    let _raw = RawMode::enable(stdin.as_fd())?;

    ready()?;
    wait_for_release()?;

    match path {
        ExitPath::Normal => Ok(()),
        ExitPath::Error => Err(io::Error::other("requested fixture error")),
        ExitPath::Panic => panic!("requested fixture panic"),
    }
}

fn wait_for_release() -> io::Result<()> {
    let mut byte = [0_u8; 1];

    loop {
        if io::stdin().read(&mut byte)? == 1 {
            return Ok(());
        }
    }
}

fn signal_exit() -> io::Result<()> {
    let stdin = io::stdin();
    let mut raw = RawMode::enable(stdin.as_fd())?;
    let mut signals = Signals::new([SIGINT, SIGTERM, SIGHUP])?;

    ready()?;

    loop {
        if let Some(signal) = signals.pending().next() {
            raw.restore()?;
            println!("SIGNAL {signal}");
            io::stdout().flush()?;

            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                format!("handled termination signal {signal}"),
            ));
        }

        thread::sleep(Duration::from_millis(5));
    }
}

fn suspend() -> io::Result<()> {
    let stdin = io::stdin();
    let mut raw = RawMode::enable(stdin.as_fd())?;
    let mut signals = Signals::new([SIGTSTP])?;

    ready()?;

    loop {
        for signal in signals.pending() {
            match signal {
                SIGTSTP => {
                    raw.restore()?;
                    println!("SUSPENDING");
                    io::stdout().flush()?;
                    kill_process(getpid(), Signal::STOP)?;
                    raw.reenter()?;
                    println!("RESUMED");
                    io::stdout().flush()?;
                }
                _ => unreachable!(),
            }
        }

        let mut byte = [0_u8; 1];
        let read = stdin.lock().read(&mut byte)?;

        if read == 1 && byte[0] == 0x04 {
            return Ok(());
        }
    }
}

fn ready() -> io::Result<()> {
    println!("READY");
    io::stdout().flush()
}
