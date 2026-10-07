//! Process-boundary proof for the retained standalone render test artifact.

use std::io::{Read, Write};
use std::net::Shutdown;
use std::process::{Command, Stdio};
use std::thread;
use std::time::Duration;

use ripht_console::session::{MAX_FRAME, SessionSocket, console_session};
use serde_json::{Value, json};

fn render(input: &[u8]) -> (bool, String) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_ripht-console-render"))
        .arg("--ascii")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("the standalone renderer starts");
    child
        .stdin
        .take()
        .expect("stdin is piped")
        .write_all(input)
        .expect("the input fits in the pipe");
    let output = child.wait_with_output().expect("the renderer exits");

    (
        output.status.success(),
        String::from_utf8(output.stdout).expect("renderer output is UTF-8"),
    )
}

fn session_pair() -> (SessionSocket, SessionSocket) {
    #[cfg(unix)]
    {
        SessionSocket::pair().expect("socketpair")
    }
    #[cfg(windows)]
    {
        let listener = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .expect("loopback listener");
        let client = SessionSocket::connect(listener.local_addr().expect("listener address"))
            .expect("connect");
        let (endpoint, _) = listener.accept().expect("accept");

        (client, endpoint)
    }
}

fn send(socket: &mut SessionSocket, value: &Value) {
    let body = serde_json::to_vec(value).expect("valid JSON");
    let length = u32::try_from(body.len())
        .expect("a small frame")
        .to_be_bytes();
    socket.write_all(&length).expect("frame length writes");
    socket.write_all(&body).expect("frame body writes");
}

fn receive(socket: &mut SessionSocket) -> Option<Value> {
    let mut length = [0_u8; 4];
    if socket.read_exact(&mut length).is_err() {
        return None;
    }
    let mut body = vec![0_u8; u32::from_be_bytes(length) as usize];
    socket.read_exact(&mut body).expect("a whole frame");

    Some(serde_json::from_slice(&body).expect("valid JSON"))
}

fn capture(value: &Value) -> String {
    let (mut client, endpoint) = session_pair();
    client
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("read timeout");
    let served = thread::spawn(move || console_session(endpoint));

    let mut config: Value =
        serde_json::from_str(include_str!("fixtures/session-config.json")).expect("session config");
    config["mode"] = json!("capture");
    config["columns"] = json!(80);
    config["rows"] = json!(24);
    send(&mut client, &config);
    let ready = receive(&mut client).expect("a ready frame");
    assert_eq!(ready["ready"], true, "{ready}");

    send(&mut client, value);
    send(&mut client, &json!({"v": 3, "flush": {"id": 1}}));
    let frame = receive(&mut client).expect("a capture frame");
    assert_eq!(frame["v"], 3, "{frame}");
    assert_eq!(frame["event"]["kind"], "frame", "{frame}");
    assert_eq!(frame["event"]["seq"], 1, "{frame}");
    let text = frame["event"]["text"]
        .as_str()
        .expect("frame text")
        .to_owned();

    client.shutdown(Shutdown::Write).expect("client closes");
    assert!(receive(&mut client).is_none(), "the session closes");
    served.join().expect("the endpoint returns");

    text
}

#[test]
fn standalone_renderer_bounds_bytes_and_reports_invalid_input() {
    let valid = br#"{"v":3,"elements":[{"kind":"line","text":{"text":"ready","muted":false}}]}"#;
    let (success, rendered) = render(valid);
    assert!(success);
    assert_eq!(rendered, "ready\n");

    let (success, rendered) = render(&[0xff]);
    assert!(success);
    assert!(rendered.contains("render wire:"), "{rendered:?}");

    let oversized = vec![b' '; MAX_FRAME + 1];
    let (success, rendered) = render(&oversized);
    assert!(success);
    assert!(rendered.contains("frame limit"), "{rendered:?}");
}

#[test]
fn standalone_renderer_matches_capture_output_for_the_same_wire() {
    let wire = json!({
        "v": 3,
        "elements": [{"kind": "message", "tone": "success", "text": "ready", "hint": null}],
    });
    let encoded = serde_json::to_vec(&wire).expect("valid wire JSON");
    let (success, standalone) = render(&encoded);

    assert!(success);
    assert_eq!(standalone, capture(&wire));
}
