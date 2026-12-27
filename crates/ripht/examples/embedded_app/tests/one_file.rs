//! The built executable serves its PHP application with no other file beside it.

#![cfg(unix)]

use std::collections::BTreeSet;
use std::error::Error;
use std::fs;
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

const DEADLINE: Duration = Duration::from_secs(30);

struct Server(Child);

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn hello(address: SocketAddr) -> io::Result<String> {
    let mut stream = TcpStream::connect(address)?;
    stream.set_read_timeout(Some(DEADLINE))?;
    stream.write_all(b"GET /hello?name=Rust HTTP/1.0\r\nHost: localhost\r\n\r\n")?;

    let mut response = String::new();
    stream.read_to_string(&mut response)?;
    Ok(response)
}

#[test]
fn the_executable_alone_serves_the_application() -> Result<(), Box<dyn Error>> {
    let deploy = tempfile::tempdir()?;
    let home = tempfile::tempdir()?;
    let executable = deploy.path().join("hello");
    fs::copy(env!("CARGO_BIN_EXE_ripht-embedded-app"), &executable)?;

    let address = TcpListener::bind("127.0.0.1:0")?.local_addr()?;
    let mut server = Server(
        Command::new(&executable)
            .arg(address.to_string())
            .current_dir(deploy.path())
            .env("HOME", home.path())
            .env_remove("XDG_CACHE_HOME")
            .stdin(Stdio::null())
            .spawn()?,
    );

    let deadline = Instant::now() + DEADLINE;
    while TcpStream::connect(address).is_err() {
        assert!(Instant::now() < deadline, "the server never listened");
        assert!(server.0.try_wait()?.is_none(), "the server exited");
        thread::sleep(Duration::from_millis(20));
    }

    let mut workers = BTreeSet::new();
    let mut roots = BTreeSet::new();
    while workers.len() < 2 {
        assert!(
            Instant::now() < deadline,
            "one worker answered: {workers:?}"
        );

        let requests: Vec<_> = (0..4)
            .map(|_| thread::spawn(move || hello(address)))
            .collect();
        for request in requests {
            let response = request.join().unwrap()?;
            let (_, body) = response.split_once("\r\n\r\n").ok_or("no body")?;
            let body: serde_json::Value = serde_json::from_str(body)?;

            assert_eq!(body["hello"], "Rust", "{response}");
            workers.insert(body["worker"].as_u64().ok_or("no worker")?);
            roots.insert(PathBuf::from(body["root"].as_str().ok_or("no root")?));
        }
    }

    let cache = if cfg!(target_os = "macos") {
        "Library/Caches/ripht/apps"
    } else {
        ".cache/ripht/apps"
    };
    let unpacked: BTreeSet<_> = fs::read_dir(home.path().join(cache))?
        .map(|entry| entry?.path().canonicalize())
        .collect::<io::Result<_>>()?;
    assert_eq!(roots.len(), 1, "{roots:?}");
    assert_eq!(roots, unpacked);

    // SAFETY: `kill` reads only its two integers; the pid is this test's child.
    assert_eq!(
        unsafe { libc::kill(server.0.id().try_into()?, libc::SIGTERM) },
        0
    );
    assert!(server.0.wait()?.success());

    Ok(())
}
