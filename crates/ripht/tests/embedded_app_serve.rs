//! Two releases of one executable serve the application each one carries.
//!
//! A release is a copy of this binary beside the archive it embeds. Its server,
//! linked workers and PHP children all run `main` again from that copy.

#[cfg(not(unix))]
fn main() {}

#[cfg(unix)]
use std::{
    error::Error,
    fs,
    io::{self, Read, Write},
    net::{SocketAddr, TcpListener, TcpStream},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

#[cfg(unix)]
use ripht::{
    App, EnvVars,
    advanced::extension::{ForkBoot, RuntimeFloorExtension},
    app::EmbeddedApp,
    extension::ExtensionSet,
};
#[cfg(unix)]
use ripht_build::{ApplicationBundleBuilder, ApplicationBundleLimits};

#[cfg(unix)]
const DEADLINE: Duration = Duration::from_secs(30);

#[cfg(unix)]
fn main() -> Result<(), Box<dyn Error>> {
    let release = std::env::current_exe()?.with_file_name("app.bundle");
    if release.is_file() {
        return serve(&release);
    }

    let deploy = tempfile::tempdir()?;
    let deploy = deploy.path().canonicalize()?;
    fs::write(deploy.join("ripht.toml"), "outside = true\n")?;

    let old = Server::start(&deploy, "old")?;
    let new = Server::start(&deploy, "new")?;

    for (server, version) in [(&old, "old"), (&new, "new")] {
        assert_eq!(server.get("/")?, version);
        assert_eq!(server.get("/late")?, format!("late {version}"));
    }

    let root = PathBuf::from(old.get("/root")?);
    assert_eq!(old.get("/child")?, "[]", "variables the child's PHP sees");
    assert!(!root.join("cache").exists(), "the child unpacked a copy");
    assert_eq!(root.parent(), Some(deploy.join("cache").as_path()));
    assert_eq!(fs::read_dir(deploy.join("cache"))?.count(), 2);

    old.stop()?;
    assert_eq!(new.get("/")?, "new");
    new.stop()
}

/// Serves the archive at `archive`. A PHP child gets no arguments and only the
/// application's environment variables, and starts in the application's root.
#[cfg(unix)]
fn serve(archive: &Path) -> Result<(), Box<dyn Error>> {
    let id = fs::read_to_string(archive.with_file_name("app.id"))?;
    let embedded = EmbeddedApp::new(fs::read(archive)?.leak(), id.leak()).cache_dir("cache");
    let address = std::env::args().nth(1).unwrap_or_default();

    App::embedded(embedded)?
        .load_config()?
        .env_vars(EnvVars::builder().values("app", [("HOME", "/")]).build()?)
        .extensions(|| {
            ExtensionSet::default()
                .extension(RuntimeFloorExtension)
                .build()
        })
        .children(ForkBoot::autoload("Task.php").entry("Task::run"))
        .serve(address)
        .workers(1)
        .run()?;
    Ok(())
}

#[cfg(unix)]
struct Server {
    process: Child,
    address: SocketAddr,
}

#[cfg(unix)]
impl Server {
    /// Builds the release named `version` and starts its server in `deploy`.
    fn start(deploy: &Path, version: &str) -> Result<Self, Box<dyn Error>> {
        let release = deploy.join(version);
        write_release(&release, version)?;

        let address = TcpListener::bind("127.0.0.1:0")?.local_addr()?;
        let process = Command::new(release.join("server"))
            .arg(address.to_string())
            .current_dir(deploy)
            .env("HOME", deploy)
            .stdin(Stdio::null())
            .spawn()?;
        let mut server = Self { process, address };

        let deadline = Instant::now() + DEADLINE;
        while TcpStream::connect(address).is_err() {
            assert!(Instant::now() < deadline, "{version} never listened");
            assert!(server.process.try_wait()?.is_none(), "{version} exited");
            thread::sleep(Duration::from_millis(20));
        }
        Ok(server)
    }

    fn get(&self, path: &str) -> Result<String, Box<dyn Error>> {
        let mut stream = TcpStream::connect(self.address)?;
        stream.set_read_timeout(Some(DEADLINE))?;
        write!(stream, "GET {path} HTTP/1.0\r\nHost: localhost\r\n\r\n")?;

        let mut response = String::new();
        stream.read_to_string(&mut response)?;
        let (_, body) = response.split_once("\r\n\r\n").ok_or("no body")?;
        Ok(body.to_owned())
    }

    fn stop(mut self) -> Result<(), Box<dyn Error>> {
        // SAFETY: `kill` reads only its two integers; the pid is this test's child.
        let sent = unsafe { libc::kill(self.process.id().try_into()?, libc::SIGTERM) };
        assert_eq!(sent, 0, "{}", io::Error::last_os_error());
        assert!(self.process.wait()?.success());
        Ok(())
    }
}

#[cfg(unix)]
impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

#[cfg(unix)]
fn write_release(release: &Path, version: &str) -> Result<(), Box<dyn Error>> {
    let app = tempfile::tempdir()?;
    fs::create_dir(app.path().join("public"))?;
    for (name, source) in [
        ("composer.json", "{}".to_owned()),
        ("late.php", format!("<?php return 'late {version}';")),
        (
            "public/index.php",
            format!(
                r#"<?php
echo match ($_SERVER['REQUEST_URI']) {{
    '/' => '{version}',
    '/late' => require __DIR__ . '/../late.php',
    '/root' => dirname(__DIR__),
    '/child' => (function () {{
        $child = ripht_process_run();
        if (!$child['ok']) {{
            return json_encode($child);
        }}
        $reply = ripht_fd_read($child['handle'], 4096)['data'] ?? '';
        $ended = ripht_process_reap($child['pid']);
        return $reply ?: "exit {{$ended['exit']}}";
    }})(),
}};
"#
            ),
        ),
        (
            "Task.php",
            r#"<?php
final class Task
{
    public static function run(): int
    {
        $names = preg_grep('/^RIPHT_FORK_(?!CHILD_HANDLE$)/', array_keys(getenv()));
        ripht_fd_write((int) getenv('RIPHT_FORK_CHILD_HANDLE'), json_encode(array_values($names)));
        return 0;
    }
}
"#
            .to_owned(),
        ),
    ] {
        fs::write(app.path().join(name), source)?;
    }

    fs::create_dir(release)?;
    fs::copy(std::env::current_exe()?, release.join("server"))?;
    let limits = ApplicationBundleLimits {
        max_entries: 100,
        max_depth: 8,
        max_file_bytes: 1 << 20,
        max_total_bytes: 1 << 20,
    };
    let bundle = ApplicationBundleBuilder::new(app.path(), "public/index.php", limits)
        .write_to(fs::File::create(release.join("app.bundle"))?)?;
    fs::write(release.join("app.id"), bundle.id().as_str())?;
    Ok(())
}
