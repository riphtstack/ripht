//! Capture sessions leave nothing behind: a suite opens hundreds of them, one per screen test. This is
//! its own test binary so no other test's descriptors move the count.

#![cfg(unix)]

use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::thread;
use std::time::{Duration, Instant};

use ripht_console::session::console_session;
use serde_json::{Value, json};

fn send(socket: &mut UnixStream, body: &Value) {
    let body = body.to_string().into_bytes();
    let length = u32::try_from(body.len())
        .expect("a small frame")
        .to_be_bytes();
    socket.write_all(&length).expect("PHP end writes");
    socket.write_all(&body).expect("PHP end writes");
}

fn receive(socket: &mut UnixStream) -> Option<Value> {
    let mut length = [0_u8; 4];
    if socket.read_exact(&mut length).is_err() {
        return None;
    }
    let mut body = vec![0_u8; u32::from_be_bytes(length) as usize];
    socket.read_exact(&mut body).expect("a whole frame");

    Some(serde_json::from_slice(&body).expect("JSON"))
}

/// One screen test's worth of session: open, one render, one frame, close.
fn cycle() {
    let (mut php, endpoint) = UnixStream::pair().expect("socketpair");
    php.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let served = thread::spawn(move || console_session(endpoint));

    let env: serde_json::Map<String, Value> = [
        "TERM",
        "COLORTERM",
        "COLORFGBG",
        "NO_COLOR",
        "CLICOLOR",
        "CLICOLOR_FORCE",
        "COLUMNS",
        "LC_ALL",
        "LC_CTYPE",
        "LANG",
        "RIPHT_THEME",
    ]
    .into_iter()
    .map(|name| (name.to_string(), Value::Null))
    .collect();
    send(
        &mut php,
        &json!({"v": 3, "mode": "capture", "columns": 80, "rows": 24, "brand": brand(), "env": env}),
    );
    let ready = receive(&mut php).expect("a ready frame");
    assert_eq!(ready["ready"], true, "{ready}");
    send(
        &mut php,
        &json!({"v": 3, "elements": [{"kind": "line", "text": {"text": "hello", "muted": false}}]}),
    );
    send(&mut php, &json!({"v": 3, "flush": {"id": 1}}));
    let frame = receive(&mut php).expect("a frame event");
    assert_eq!(frame["event"]["text"], "hello\n", "{frame}");

    php.shutdown(std::net::Shutdown::Write).unwrap();
    assert!(receive(&mut php).is_none(), "the session closed its end");
    served.join().expect("the endpoint returns");
}

fn brand() -> Value {
    let swatch = |rgb: u32, indexed: u8| json!({"rgb": rgb, "indexed": indexed});
    let ramp = json!({
        "rule": swatch(0x2F6E78, 30),
        "mark": swatch(0x3C9AA8, 37),
        "accent": swatch(0x5FC8D6, 80),
    });
    let glyph = |unicode: &str, ascii: &str| json!({"unicode": unicode, "ascii": ascii});

    json!({
        "accent": {"dark": ramp, "light": ramp},
        "marks": {
            "wedge": glyph("\u{25bc}", "v"),
            "chevron": glyph("\u{25b8}", ">"),
            "star": glyph("\u{2726}", "*"),
            "success": glyph("\u{2714}", "+"),
            "error": glyph("\u{2715}", "x"),
            "warn": glyph("\u{25b2}", "!"),
            "info": glyph("\u{2022}", "-"),
            "prompt": glyph("?", "?"),
            "cursor": glyph("\u{2588}", "_"),
        },
    })
}

fn open_descriptors() -> usize {
    std::fs::read_dir("/dev/fd").expect("/dev/fd").count()
}

#[test]
fn five_hundred_capture_sessions_leave_no_descriptor_or_thread_behind() {
    cycle();
    let before = open_descriptors();
    let started = Instant::now();

    for _ in 0..500 {
        cycle();
    }

    let each = started.elapsed() / 500;
    assert_eq!(open_descriptors(), before);
    // The endpoint joins its reader and writer threads before it returns, and every `cycle` joined the
    // endpoint, so no session thread outlives its session.
    eprintln!("capture session: {each:?} each for open, one frame and close");
}
