//! Rust-managed PHP child spawning (`ripht_process_run`) and child bootstrap.
//!
//! ```text
//! parent  ripht_process_run
//!         -> create socket pair; write binary preamble to parent end
//!         -> spawn its own program with stdin=null, RIPHT_CHILD_PROCESS=1, RIPHT_CHILD_FD=<fd>
//!         -> return (handle, pid) to PHP
//! child   EngineProcess::enter / worker dispatch sees RIPHT_CHILD_PROCESS=1
//!         -> remove these variables from the environment
//!         -> validate inherited socket & read exact preamble (5 s timeout)
//!         -> install floor tables, HMAC secret, and inherited PHP INI; start PHP
//!         -> require auto_prepend_file (if set), autoloader, and optional bootstrap
//!         -> signal readiness (if prespawned), then run child entry and exit
//! ```
//!
//! The channel is an `AF_UNIX` socketpair on Unix and a peer-verified loopback
//! TCP socket on Windows. Children inherit only stdin (`null`), stdout, stderr,
//! and their single control socket (`children/unix.rs`, `children/windows.rs`).
//!
//! The binary preamble (`[u32-BE len]["RPF"][version=7][autoload][bootstrap][entry][u32-BE max_active][secret][InheritedIni]`)
//! transfers boot paths, HMAC secret, and startup INI settings without exposing
//! them in `argv` or environment variables. Children read the exact preamble
//! bytes so any subsequent PHP task frame stays intact on the socket. Invalid
//! preambles exit with [`BOOT_REFUSED`] (`98`) before PHP starts.

use std::env;
use std::fmt;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use ripht_php_sapi::native::{class_name_problem, is_php_identifier};
use ripht_php_sapi::{CliRequest, Engine, SapiConfig};

use super::Floor;
#[cfg(feature = "serve")]
use super::ProcessFacts;
use super::mac::{self, FingerprintSecret, FingerprintState};
use super::process;
use super::reactor::Reactor;
use crate::command::stdout::ChunkStdout;
use crate::extension::RegisteredExtensions;

#[cfg(feature = "serve")]
mod ready;
pub(super) mod running;
#[cfg(unix)]
mod unix;
#[cfg(unix)]
use unix as platform;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
use windows as platform;

/// Set to `1` on a spawned PHP child, so its `EngineProcess::enter` boots the
/// child instead of returning. Stripped from the child's environment at once.
pub(crate) const CHILD_PROCESS_ENV: &str = "RIPHT_CHILD_PROCESS";

/// The inherited socket's descriptor number (Unix) or `SOCKET` value (Windows), for
/// the child's Rust only. Stripped from the child's environment at once.
pub(crate) const CHILD_SOCKET_ENV: &str = "RIPHT_CHILD_FD";

/// The child's opaque reactor handle, passed to its PHP as request environment.
pub(crate) const CHILD_HANDLE_ENV: &str = "RIPHT_CHILD_HANDLE";

/// The directory the parent unpacked its embedded application under, for the child's
/// Rust only. Stripped from the child's environment at once.
pub(crate) const CHILD_EMBEDDED_CACHE_ENV: &str = "RIPHT_CHILD_EMBEDDED_CACHE";

/// The parent's process id: a Unix child ends once another process is its parent.
/// Stripped from the child's environment at once.
const CHILD_OWNER_ENV: &str = "RIPHT_CHILD_OWNER";

/// `1` on a child started ahead of its task. Stripped from the child's environment at
/// once.
const CHILD_SPARE_ENV: &str = "RIPHT_CHILD_SPARE";

/// The process id of the host that ends this child's worker, or empty when a
/// shutdown signal ends the child. Stripped from the child's environment at once.
const CHILD_HOST_ENV: &str = "RIPHT_CHILD_HOST";

/// Every variable that tells a PHP child how to start.
pub(crate) const CHILD_ENV: [&str; 7] = [
    CHILD_PROCESS_ENV,
    CHILD_SOCKET_ENV,
    CHILD_HANDLE_ENV,
    CHILD_EMBEDDED_CACHE_ENV,
    CHILD_OWNER_ENV,
    CHILD_SPARE_ENV,
    CHILD_HOST_ENV,
];

/// The preamble's leading bytes.
const MAGIC: &[u8; 3] = b"RPF";

/// The preamble layout this build writes and accepts.
const VERSION: u8 = 7;

/// The longest autoload path a preamble carries, in bytes.
pub(crate) const MAX_AUTOLOAD_LENGTH: usize = 4096;

/// The longest key a preamble carries, in bytes.
const MAX_SECRET_LENGTH: usize = mac::MAX_TRANSFER_LENGTH;

/// The longest INI section a preamble carries, in bytes.
///
/// The preamble is written to the socketpair before the child exists, so it must fit
/// the socket's send buffer (8 KiB on macOS). With the autoload path and key at their
/// bounds the whole frame stays under 6.7 KiB. A host whose INI encodes larger
/// refuses `child_ini_too_large` at spawn instead of having a child boot with a
/// truncated set.
pub(crate) const MAX_INI_LENGTH: usize = 2048;

/// The longest fully qualified child entry, including the static method name.
const MAX_ENTRY_LENGTH: usize = 256;

/// Magic, version, four length prefixes, and the limit on running children.
const FIXED_BODY_LENGTH: usize = MAGIC.len() + 1 + 4 * 4 + 4 + MIN_INI_LENGTH;

/// The smallest INI section: flags, five empty strings, and two zero counts.
const MIN_INI_LENGTH: usize = 1 + 5 * 4 + 4 + 4;

/// The longest preamble body a child accepts.
const MAX_BODY_LENGTH: usize = FIXED_BODY_LENGTH - MIN_INI_LENGTH
    + MAX_AUTOLOAD_LENGTH
    + MAX_ENTRY_LENGTH
    + MAX_SECRET_LENGTH
    + MAX_INI_LENGTH;

/// Flag bit: the host ignores the system `php.ini`.
const FLAG_IGNORE_PHP_INI: u8 = 1;

/// Flag bit: the host ignores a `php.ini` in the working directory.
const FLAG_IGNORE_CWD_INI: u8 = 2;

/// Flag bit: the host registers php-cli's own functions.
const FLAG_CLI_FUNCTIONS: u8 = 4;

/// Flag bit: the host leaves `fastcgi_finish_request()` out.
const FLAG_NO_FASTCGI_FINISH_REQUEST: u8 = 8;

/// Flag bit: the host starts PHP even if it cannot read an INI entry.
const FLAG_IGNORE_INI_ERRORS: u8 = 16;

/// Every flag bit this build defines.
const KNOWN_FLAGS: u8 = FLAG_IGNORE_PHP_INI
    | FLAG_IGNORE_CWD_INI
    | FLAG_CLI_FUNCTIONS
    | FLAG_NO_FASTCGI_FINISH_REQUEST
    | FLAG_IGNORE_INI_ERRORS;

/// How long a child waits for its whole preamble.
const PREAMBLE_TIMEOUT: Duration = Duration::from_secs(5);

/// The child's exit status when it refuses to boot: a bad descriptor, a bad
/// preamble, an engine that would not start, or a child entry that is not
/// callable after loading the autoload file.
pub(crate) const BOOT_REFUSED: i32 = 98;

/// The child's exit status when its PHP could not be executed at all.
const EXECUTION_FAILED: i32 = 97;

/// What this process starts its PHP children with.
#[derive(Default)]
pub(crate) struct ChildProcessState {
    environment: OnceLock<std::sync::Arc<Environment>>,
    embedded_cache: OnceLock<PathBuf>,
    boot: OnceLock<Program>,
    origin: OnceLock<Origin>,
    ini: OnceLock<InheritedIni>,
    #[cfg(feature = "serve")]
    ready: OnceLock<ready::Pool>,
}

/// What this process was started as, which every child starts as too.
#[derive(Clone)]
struct Origin {
    /// Where every child starts, whatever directory a script has moved this
    /// process to. A process whose directory was deleted has none, and a child
    /// then starts where its parent is.
    directory: Option<PathBuf>,
    program: platform::OwnProgram,
}

impl Origin {
    fn of_this_process() -> Self {
        Self {
            directory: env::current_dir().ok(),
            program: platform::OwnProgram::of_this_process(),
        }
    }
}

impl fmt::Debug for ChildProcessState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ChildProcessState")
            .field("configured", &self.boot.get().is_some())
            .finish_non_exhaustive()
    }
}

/// Whether a child boot is set.
pub(crate) fn boot_is_set(state: &ChildProcessState) -> bool {
    state.boot.get().is_some()
}

/// Whether the INI recorded so far, if any, fits the preamble.
pub(crate) fn recorded_ini_fits(state: &ChildProcessState) -> bool {
    state.ini.get().is_none_or(InheritedIni::fits)
}

/// Whether the process started PHP with compile transforms.
pub(crate) fn recorded_compile_transforms(state: &ChildProcessState) -> bool {
    state
        .ini
        .get()
        .is_some_and(|ini| !ini.compile_transforms.is_empty())
}

/// Records what children inherit from the PHP that starts now: the INI in
/// `config`, and the [`Origin`]. The first call wins.
pub(super) fn set_start(state: &ChildProcessState, config: &SapiConfig) {
    let _ = state.ini.set(InheritedIni::of(config));
    let _ = state.origin.set(Origin::of_this_process());
}

#[derive(Debug, Default, PartialEq, Eq, Clone)]
struct Program {
    autoload: Vec<u8>,
    bootstrap: Vec<u8>,
    entry: String,
    /// How many children may run at once, here and in each child. `None` sets no
    /// limit.
    max_active: Option<usize>,
}

/// `entry` without its optional leading `\`, or why no child can call it.
pub(super) fn checked_entry(entry: &str) -> Result<&str, &'static str> {
    let entry = entry.strip_prefix('\\').unwrap_or(entry);
    let (class, method) = entry.split_once("::").ok_or("it has no `::`")?;

    if let Some(problem) = class_name_problem(class.as_bytes()) {
        return Err(problem);
    }
    if !is_php_identifier(method.as_bytes()) {
        return Err("the method name is not a PHP identifier");
    }
    if entry.len() > MAX_ENTRY_LENGTH {
        return Err("it is too long");
    }

    Ok(entry)
}

/// Why `ripht_process_run` started no child.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ChildRefusal {
    /// No [`ChildBoot`](process::ChildBoot) names what a child runs.
    BootUnavailable,
    /// The limit of running children is reached.
    Capacity,
    /// A step of the start failed.
    Failed(String),
}

impl From<String> for ChildRefusal {
    fn from(reason: String) -> Self {
        Self::Failed(reason)
    }
}

impl ChildRefusal {
    /// The `reason` PHP reads.
    pub(crate) fn reason(&self) -> &str {
        match self {
            Self::BootUnavailable => "child_boot_unavailable",
            Self::Capacity => "child_capacity",
            Self::Failed(reason) => reason,
        }
    }

    /// What the program's author can do about it, where the reason does not say.
    pub(crate) fn message(&self) -> Option<&'static str> {
        match self {
            Self::BootUnavailable => Some(
                "no method is set for PHP children to run: pass --child-entry 'Namespace\\Class::method' to ripht, or pass ChildBoot::new(autoload, \"Namespace\\\\Class::method\") to App::children() or EngineProcess::child_boot()",
            ),
            Self::Capacity | Self::Failed(_) => None,
        }
    }
}

pub(crate) fn set_boot(state: &ChildProcessState, boot: process::ChildBoot) -> bool {
    fn bytes(path: &Path) -> Vec<u8> {
        path.as_os_str().as_encoded_bytes().to_vec()
    }
    let program = Program {
        autoload: bytes(&boot.autoload),
        bootstrap: boot.bootstrap.as_deref().map(bytes).unwrap_or_default(),
        entry: boot.entry,
        max_active: boot.max_active,
    };
    if state.boot.set(program).is_err() {
        return false;
    }
    if let Some(cache) = boot.embedded_cache {
        let _ = state.embedded_cache.set(cache);
    }
    #[cfg(feature = "serve")]
    if boot.prespawn > 0 {
        let _ = state.ready.set(ready::Pool::new(boot.prespawn));
    }
    true
}

/// Whether this process was spawned by [`spawn_child`].
pub(crate) fn is_php_child() -> bool {
    env::var_os(CHILD_PROCESS_ENV).is_some_and(|marker| marker == "1")
}

/// Spawns the child behind `ripht_process_run` and returns its parent-end handle
/// and pid, or a refusal reason.
///
/// Refuses `child_boot_unavailable` until a child boot is set, and `child_capacity`
/// while the limit of children runs. The child runs this process's own program, even
/// after an update of its file, so it links the same static PHP and extensions; macOS
/// cannot start a program whose file was replaced, and refuses the child. It holds
/// exactly stdin on `/dev/null`, the inherited stdout and stderr, and its socket: no
/// other descriptor reaches it, even one another thread opened without `CLOEXEC` during
/// the spawn. The pid is recorded in the table of running children before it is
/// returned, so `ripht_process_kill` and `ripht_process_reap` accept it; PHP reaps it
/// through that table.
///
/// A child that boots ahead of its task is waited for, at most until `deadline` and
/// for `run_left`, the time PHP and the host leave the caller. A new child starts
/// when that time is over.
pub(crate) fn spawn_child(
    state: &ChildProcessState,
    fingerprints: &FingerprintState,
    reactor: &Reactor,
    deadline: Option<Instant>,
    run_left: Option<Duration>,
    control: Option<std::sync::Weak<ripht_php_sapi::ExecutionControl>>,
) -> Result<(u64, i64), ChildRefusal> {
    let program = state.boot.get().ok_or(ChildRefusal::BootUnavailable)?;

    if program
        .max_active
        .is_some_and(|limit| running::active() >= limit)
    {
        return Err(ChildRefusal::Capacity);
    }
    reactor.open()?;
    let child = match ready_child(state, deadline, run_left) {
        Some(child) => child,
        None => launch(
            &preamble(state, fingerprints, program)?,
            false,
            &state
                .environment
                .get()
                .cloned()
                .unwrap_or_else(|| std::sync::Arc::new(environment(state))),
            state.origin.get_or_init(Origin::of_this_process),
        )?,
    };
    let pid = child.pid;
    let handle = reactor.adopt(child.socket).inspect_err(|_| {
        discard(pid);
    })?;
    if let Err(reason) = running::track(pid, deadline, control) {
        let _ = reactor.close(handle);
        discard(pid);
        return Err(reason.into());
    }
    Ok((handle, i64::from(pid)))
}

/// A ready child, waited for as [`spawn_child`] says.
#[cfg(feature = "serve")]
fn ready_child(
    state: &ChildProcessState,
    deadline: Option<Instant>,
    run_left: Option<Duration>,
) -> Option<Child> {
    let task_left = deadline.map(|at| at.saturating_duration_since(Instant::now()));
    let time_left = [task_left, run_left].into_iter().flatten().min();

    state.ready.get()?.take(time_left)
}

/// Only a worker starts children ahead of their tasks.
#[cfg(not(feature = "serve"))]
fn ready_child(_: &ChildProcessState, _: Option<Instant>, _: Option<Duration>) -> Option<Child> {
    None
}

#[cfg(feature = "serve")]
pub(super) fn prespawn(facts: &ProcessFacts, reporter: ripht_php_worker::WorkerReporter) {
    if boot_is_set(&facts.children) {
        if let Some(pool) = facts.children.ready.get() {
            pool.report_to(reporter);
        }
        // A linked child inherits the worker environment before PHP handles any request.
        let _ = facts
            .children
            .environment
            .set(std::sync::Arc::new(environment(&facts.children)));
        refill(facts);
    }
}

#[cfg(feature = "serve")]
pub(super) fn refill(facts: &ProcessFacts) {
    let state = &facts.children;
    if let Some(pool) = state.ready.get()
        && let Some(program) = state.boot.get()
        && let Some(env) = state.environment.get()
        && let Ok(bytes) = preamble(state, &facts.fingerprints, program)
    {
        let env = std::sync::Arc::clone(env);
        let origin = state.origin.get_or_init(Origin::of_this_process).clone();

        pool.refill(move || launch(&bytes, true, &env, &origin));
    }
}

/// Kills and reaps a child PHP never got, and returns how it ended.
fn discard(pid: u32) -> Option<running::Exit> {
    let _ = running::kill(i64::from(pid));

    running::reap(i64::from(pid)).ok()
}

#[cfg(feature = "serve")]
pub(super) fn shutdown(state: &ChildProcessState) {
    if let Some(pool) = state.ready.get() {
        pool.shutdown();
    }
}

fn preamble(
    state: &ChildProcessState,
    fingerprints: &FingerprintState,
    program: &Program,
) -> Result<Vec<u8>, String> {
    let Some(ini) = state.ini.get() else {
        return Err("child_ini_unavailable".to_string());
    };
    encode_program(program, fingerprints.transfer_key().as_deref(), ini)
}

#[derive(Debug)]
struct Child {
    socket: super::sys::Owned,
    pid: u32,
}

type Environment = Vec<(std::ffi::OsString, std::ffi::OsString)>;

fn environment(state: &ChildProcessState) -> Environment {
    let cache = state
        .embedded_cache
        .get()
        .map(|cache| (CHILD_EMBEDDED_CACHE_ENV.into(), cache.into()));

    env::vars_os()
        .filter(|(name, _)| !crate::process_env::is_one_of(name, &CHILD_ENV))
        .chain(cache)
        .collect()
}

/// The host this process leaves Ctrl-C, `SIGTERM` and a closing console to. Only a
/// worker that drains, and its children, have one.
fn shutdown_host() -> Option<u32> {
    #[cfg(feature = "serve")]
    return ripht_php_worker::shutdown_host();
    #[cfg(not(feature = "serve"))]
    None
}

/// Starts a child. A `prespawned` one boots and then waits for the byte that hands it
/// to a task.
fn launch(
    preamble: &[u8],
    prespawned: bool,
    inherited: &Environment,
    origin: &Origin,
) -> Result<Child, String> {
    let program = origin.program.path()?;
    let (socket, child_end) = Reactor::child_sockets(preamble)?;
    let owner = std::process::id().to_string();
    let host = shutdown_host().map_or_else(String::new, |host| host.to_string());
    let spawned = platform::spawn(
        &program,
        &[],
        origin.directory.as_deref(),
        inherited,
        &[
            (CHILD_PROCESS_ENV, "1"),
            (CHILD_OWNER_ENV, &owner),
            (CHILD_SPARE_ENV, if prespawned { "1" } else { "0" }),
            (CHILD_HOST_ENV, &host),
        ],
        &child_end,
    );

    // The parent's copy of the child end closes here on both paths, leaving the
    // child as the only holder: a child that dies before replying reaches the
    // parent's read as EOF or a reset, never a hang.
    drop(child_end);

    let pid = match spawned {
        #[cfg(unix)]
        Ok(pid) => {
            running::record(pid, true);

            pid
        }
        #[cfg(windows)]
        Ok((pid, process)) => {
            running::record(pid, process);

            pid
        }
        Err(error) => {
            // `/proc/self/exe` names no program to a reader.
            #[cfg(target_os = "linux")]
            let program = env::current_exe().unwrap_or(program);
            let directory = origin.directory.as_deref().unwrap_or(Path::new("."));

            return Err(format!(
                "spawn {} in {}: {error}",
                program.display(),
                directory.display()
            ));
        }
    };
    Ok(Child { pid, socket })
}

/// The parts of the host's `SapiConfig` a PHP child starts with.
///
/// A child is a new process, so nothing of the parent's engine reaches it unless it
/// is sent. Inherited: every entry of `SapiConfig::ini_entries` and
/// `SapiConfig::ini_defaults` (the defaults and the host's, in order); the three settings that choose which `php.ini` files load
/// (`ignore_php_ini`, `ignore_cwd_ini`, `ini_path`); whether an entry PHP cannot read
/// stops it (`ignore_ini_errors`); and the three identity strings
/// `executable_location` (`PHP_BINARY`), `pretty_name` (`phpinfo()`'s Server API) and
/// `server_software` (`SERVER_SOFTWARE`); and which compatibility functions it
/// registers (`cli_functions`, `fastcgi_finish_request_compatibility`). Not
/// inherited: values a script changed at run time with `ini_set`, which belong to
/// that request; the tracing settings; and the SAPI name, since a child is always
/// `cli`.
///
/// Compile transforms are Rust, so a child registers its own; their identity
/// crosses for it to compare, and it refuses to boot with others.
///
/// Wire layout, inside the preamble body: `[u8 flags]`, then five
/// `[u32-BE len][bytes]` strings (`ini_path`, `executable_location`, `pretty_name`,
/// `server_software`, the compile transforms' identity; the first two and the last
/// are empty when unset), then the entries and
/// then the defaults, each as `[u32-BE count]` and `count` pairs of
/// `[u32-BE len][key][u32-BE len][value]`. The whole section is at most
/// [`MAX_INI_LENGTH`] bytes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct InheritedIni {
    entries: Vec<(String, String)>,
    defaults: Vec<(String, String)>,
    ignore_php_ini: bool,
    ignore_cwd_ini: bool,
    ignore_ini_errors: bool,
    cli_functions: bool,
    fastcgi_finish_request: bool,
    ini_path: Option<String>,
    executable_location: Option<String>,
    pretty_name: String,
    server_software: String,
    compile_transforms: String,
}

impl InheritedIni {
    pub(crate) fn of(config: &SapiConfig) -> Self {
        Self {
            entries: config.ini_entries.clone(),
            defaults: config.ini_defaults.clone(),
            ignore_php_ini: config.ignore_php_ini,
            ignore_cwd_ini: config.ignore_cwd_ini,
            ignore_ini_errors: config.ignore_ini_errors,
            cli_functions: config.cli_functions,
            fastcgi_finish_request: config.fastcgi_finish_request_compatibility,
            ini_path: config.ini_path.clone(),
            executable_location: config.executable_location.clone(),
            pretty_name: config.pretty_name.clone(),
            server_software: config.server_software.clone(),
            compile_transforms: config.compile_transform_identity().unwrap_or_default(),
        }
    }

    /// Whether the encoded section fits [`MAX_INI_LENGTH`].
    pub(crate) fn fits(&self) -> bool {
        self.encoded_length() <= MAX_INI_LENGTH
    }

    /// `config` as a child starts with it.
    ///
    /// A child runs with a startup `max_execution_time` of `0` unless the host set
    /// one itself, in which case the host's value is the startup value. A CLI
    /// request still overrides it to `0` for its own run.
    fn child_config(self, config: SapiConfig) -> SapiConfig {
        let sets_time_limit = self
            .entries
            .iter()
            .any(|(key, _)| key == "max_execution_time");
        let mut config = config
            .sapi_name("cli")
            .pretty_name(self.pretty_name)
            .server_software(self.server_software)
            .ini_entries(self.entries)
            .ini_defaults(self.defaults)
            .ignore_php_ini(self.ignore_php_ini)
            .ignore_cwd_ini(self.ignore_cwd_ini)
            .ignore_ini_errors(self.ignore_ini_errors)
            .cli_functions(self.cli_functions)
            .fastcgi_finish_request_compatibility(self.fastcgi_finish_request);

        if let Some(path) = self.ini_path {
            config = config.ini_path(path);
        }

        if let Some(location) = self.executable_location {
            config = config.executable_location(location);
        }

        if sets_time_limit {
            config
        } else {
            config.ini_entry("max_execution_time", "0")
        }
    }

    fn encoded_length(&self) -> usize {
        MIN_INI_LENGTH
            + self.ini_path.as_deref().map_or(0, str::len)
            + self.executable_location.as_deref().map_or(0, str::len)
            + self.pretty_name.len()
            + self.server_software.len()
            + self.compile_transforms.len()
            + self
                .entries
                .iter()
                .chain(&self.defaults)
                .map(|(key, value)| 8 + key.len() + value.len())
                .sum::<usize>()
    }

    fn encode(&self, frame: &mut Vec<u8>) -> Result<(), String> {
        if !self.fits() {
            return Err("child_ini_too_large".to_string());
        }

        let mut flags = 0;

        if self.ignore_php_ini {
            flags |= FLAG_IGNORE_PHP_INI;
        }

        if self.ignore_cwd_ini {
            flags |= FLAG_IGNORE_CWD_INI;
        }

        if self.cli_functions {
            flags |= FLAG_CLI_FUNCTIONS;
        }

        if !self.fastcgi_finish_request {
            flags |= FLAG_NO_FASTCGI_FINISH_REQUEST;
        }

        if self.ignore_ini_errors {
            flags |= FLAG_IGNORE_INI_ERRORS;
        }

        frame.push(flags);

        for field in [
            self.ini_path.as_deref().unwrap_or_default(),
            self.executable_location.as_deref().unwrap_or_default(),
            &self.pretty_name,
            &self.server_software,
            &self.compile_transforms,
        ] {
            frame.extend_from_slice(&length_prefix(field.len()));
            frame.extend_from_slice(field.as_bytes());
        }

        encode_pairs(&self.entries, frame);
        encode_pairs(&self.defaults, frame);

        Ok(())
    }

    fn parse(input: &[u8]) -> Result<(Self, &[u8]), PreambleError> {
        let (&flags, rest) = input.split_first().ok_or(PreambleError::Layout)?;

        if flags & !KNOWN_FLAGS != 0 {
            return Err(PreambleError::Layout);
        }

        let (path, rest) = take_field(rest, MAX_INI_LENGTH)?;
        let (location, rest) = take_field(rest, MAX_INI_LENGTH)?;
        let (pretty_name, rest) = take_field(rest, MAX_INI_LENGTH)?;
        let (server_software, rest) = take_field(rest, MAX_INI_LENGTH)?;
        let (compile_transforms, rest) = take_field(rest, MAX_INI_LENGTH)?;
        let (entries, rest) = take_pairs(rest)?;
        let (defaults, rest) = take_pairs(rest)?;

        let ini = Self {
            entries,
            defaults,
            ignore_php_ini: flags & FLAG_IGNORE_PHP_INI != 0,
            ignore_cwd_ini: flags & FLAG_IGNORE_CWD_INI != 0,
            ignore_ini_errors: flags & FLAG_IGNORE_INI_ERRORS != 0,
            cli_functions: flags & FLAG_CLI_FUNCTIONS != 0,
            fastcgi_finish_request: flags & FLAG_NO_FASTCGI_FINISH_REQUEST == 0,
            ini_path: (!path.is_empty()).then(|| text(path)).transpose()?,
            executable_location: (!location.is_empty()).then(|| text(location)).transpose()?,
            pretty_name: text(pretty_name)?,
            server_software: text(server_software)?,
            compile_transforms: text(compile_transforms)?,
        };

        Ok((ini, rest))
    }
}

fn encode_pairs(pairs: &[(String, String)], frame: &mut Vec<u8>) {
    frame.extend_from_slice(&length_prefix(pairs.len()));

    for (key, value) in pairs {
        frame.extend_from_slice(&length_prefix(key.len()));
        frame.extend_from_slice(key.as_bytes());
        frame.extend_from_slice(&length_prefix(value.len()));
        frame.extend_from_slice(value.as_bytes());
    }
}

type Pairs = Vec<(String, String)>;

fn take_pairs(input: &[u8]) -> Result<(Pairs, &[u8]), PreambleError> {
    let (count, mut rest) = input
        .split_first_chunk::<4>()
        .ok_or(PreambleError::Layout)?;
    let count = u32::from_be_bytes(*count) as usize;

    // Every pair costs at least its two length prefixes.
    if count > rest.len() / 8 {
        return Err(PreambleError::Layout);
    }

    let mut pairs = Vec::with_capacity(count);

    for _ in 0..count {
        let (key, after_key) = take_field(rest, MAX_INI_LENGTH)?;
        let (value, after_value) = take_field(after_key, MAX_INI_LENGTH)?;

        pairs.push((text(key)?, text(value)?));
        rest = after_value;
    }

    Ok((pairs, rest))
}

fn text(bytes: &[u8]) -> Result<String, PreambleError> {
    String::from_utf8(bytes.to_vec()).map_err(|_| PreambleError::Layout)
}

/// Builds the preamble frame.
///
/// # Errors
///
/// Returns `child_preamble_too_large` when the autoload path or key exceeds its bound,
/// which the setters already prevent, and `child_ini_too_large` when the INI section
/// exceeds [`MAX_INI_LENGTH`].
fn encode_program(
    program: &Program,
    secret: Option<&[u8]>,
    ini: &InheritedIni,
) -> Result<Vec<u8>, String> {
    let secret = secret.unwrap_or_default();

    let Program {
        autoload,
        bootstrap,
        entry,
        max_active,
    } = program;
    if autoload.len() + bootstrap.len() > MAX_AUTOLOAD_LENGTH
        || entry.len() > MAX_ENTRY_LENGTH
        || secret.len() > MAX_SECRET_LENGTH
    {
        return Err("child_preamble_too_large".to_string());
    }

    let body_length = FIXED_BODY_LENGTH - MIN_INI_LENGTH
        + autoload.len()
        + bootstrap.len()
        + entry.len()
        + secret.len()
        + ini.encoded_length();
    let mut frame = Vec::with_capacity(4 + body_length);

    frame.extend_from_slice(&length_prefix(body_length));
    frame.extend_from_slice(MAGIC);
    frame.push(VERSION);
    frame.extend_from_slice(&length_prefix(autoload.len()));
    frame.extend_from_slice(autoload);
    frame.extend_from_slice(&length_prefix(bootstrap.len()));
    frame.extend_from_slice(bootstrap);
    frame.extend_from_slice(&length_prefix(entry.len()));
    frame.extend_from_slice(entry.as_bytes());
    frame.extend_from_slice(&length_prefix(max_active.unwrap_or(0)));
    frame.extend_from_slice(&length_prefix(secret.len()));
    frame.extend_from_slice(secret);
    ini.encode(&mut frame)?;

    Ok(frame)
}

/// A length already bounded far below `u32::MAX`, as big-endian bytes.
fn length_prefix(length: usize) -> [u8; 4] {
    u32::try_from(length).unwrap_or(u32::MAX).to_be_bytes()
}

/// What a child's preamble carries.
#[derive(Debug, PartialEq, Eq)]
struct Preamble {
    program: Program,
    secret: Option<Vec<u8>>,
    ini: InheritedIni,
}

/// Why a child refused its preamble.
#[derive(Debug)]
enum PreambleError {
    /// The stream ended, timed out, or failed before the frame was complete.
    Read(io::Error),
    /// The body length is outside the accepted range.
    Length(usize),
    /// The body does not start with the magic bytes.
    Magic,
    /// The body names a layout this build does not know.
    Version(u8),
    /// A field length overruns the body or its bound, or bytes are left over.
    Layout,
}

impl fmt::Display for PreambleError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Read(error) => write!(formatter, "preamble unreadable: {error}"),
            Self::Length(length) => write!(formatter, "preamble body length {length} refused"),
            Self::Magic => formatter.write_str("preamble magic mismatch"),
            Self::Version(version) => write!(formatter, "preamble version {version} unsupported"),
            Self::Layout => formatter.write_str("preamble fields malformed"),
        }
    }
}

/// Reads exactly one preamble frame from `stream` and never a byte past it.
fn read_preamble(stream: &mut impl Read) -> Result<Preamble, PreambleError> {
    let mut prefix = [0_u8; 4];

    stream
        .read_exact(&mut prefix)
        .map_err(PreambleError::Read)?;

    let length = u32::from_be_bytes(prefix) as usize;

    if !(FIXED_BODY_LENGTH..=MAX_BODY_LENGTH).contains(&length) {
        return Err(PreambleError::Length(length));
    }

    let mut body = vec![0_u8; length];

    stream.read_exact(&mut body).map_err(PreambleError::Read)?;

    parse_body(&body)
}

fn parse_body(body: &[u8]) -> Result<Preamble, PreambleError> {
    let (magic, rest) = body.split_first_chunk::<3>().ok_or(PreambleError::Layout)?;

    if magic != MAGIC {
        return Err(PreambleError::Magic);
    }

    let (&version, rest) = rest.split_first().ok_or(PreambleError::Layout)?;

    if version != VERSION {
        return Err(PreambleError::Version(version));
    }

    let (autoload, rest) = take_field(rest, MAX_AUTOLOAD_LENGTH)?;
    let (bootstrap, rest) = take_field(rest, MAX_AUTOLOAD_LENGTH - autoload.len())?;
    let (entry, rest) = take_field(rest, MAX_ENTRY_LENGTH)?;
    let entry = text(entry)?;
    if checked_entry(&entry).is_err() {
        return Err(PreambleError::Layout);
    }
    let (max_active, rest) = rest.split_first_chunk::<4>().ok_or(PreambleError::Layout)?;
    let max_active = u32::from_be_bytes(*max_active) as usize;
    let (secret, rest) = take_field(rest, MAX_SECRET_LENGTH)?;
    let (ini, rest) = InheritedIni::parse(rest)?;

    if autoload.is_empty() || !rest.is_empty() {
        return Err(PreambleError::Layout);
    }

    Ok(Preamble {
        program: Program {
            autoload: autoload.to_vec(),
            bootstrap: bootstrap.to_vec(),
            entry,
            max_active: (max_active != 0).then_some(max_active),
        },
        secret: (!secret.is_empty()).then(|| secret.to_vec()),
        ini,
    })
}

/// Splits one `[u32-BE len][bytes]` field of at most `bound` bytes off `input`.
fn take_field(input: &[u8], bound: usize) -> Result<(&[u8], &[u8]), PreambleError> {
    let (prefix, rest) = input
        .split_first_chunk::<4>()
        .ok_or(PreambleError::Layout)?;
    let length = u32::from_be_bytes(*prefix) as usize;

    if length > bound || length > rest.len() {
        return Err(PreambleError::Layout);
    }

    Ok(rest.split_at(length))
}

/// Why a child did not reach its PHP.
#[derive(Debug)]
enum ChildBootError {
    Environment(crate::process_env::OtherThreads),
    Descriptor(String),
    Preamble(PreambleError),
    CompileTransforms {
        child: String,
        parent: String,
    },
    #[cfg(feature = "serve")]
    Shutdown(String),
    Engine(String),
    Reactor(String),
    #[cfg(unix)]
    Capabilities(String),
}

impl fmt::Display for ChildBootError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Environment(error) => error.fmt(formatter),
            Self::Descriptor(reason) => write!(formatter, "inherited descriptor: {reason}"),
            Self::Preamble(error) => error.fmt(formatter),
            Self::CompileTransforms { child, parent } => write!(
                formatter,
                "compile transforms: this child has [{}], and the process that started it [{}]",
                child.replace('\0', ", "),
                parent.replace('\0', ", ")
            ),
            #[cfg(feature = "serve")]
            Self::Shutdown(reason) => write!(formatter, "shutdown signals: {reason}"),
            Self::Engine(reason) => write!(formatter, "engine: {reason}"),
            Self::Reactor(reason) => write!(formatter, "reactor: {reason}"),
            #[cfg(unix)]
            Self::Capabilities(reason) => write!(formatter, "capabilities: {reason}"),
        }
    }
}

/// Boots this PHP child and exits with its PHP's status. Never returns.
///
/// The engine entry or linked dispatch calls this before starting a runtime. The child
/// refuses to boot when another thread already runs, since it removes its
/// markers from the process environment. The child's own floor, taken from `registered`
/// like a root process's, is reset before every exit, which restores any standard
/// descriptor flags the child's PHP changed.
pub(crate) fn run_child(
    registered: RegisteredExtensions,
    floor: Option<Floor>,
    config: SapiConfig,
    functions: Vec<ripht_php_sapi::native::OwnedFunction>,
    classes: Vec<ripht_php_sapi::native::OwnedClass>,
) -> ! {
    let told = ChildEnv {
        socket: env::var_os(CHILD_SOCKET_ENV),
        embedded_cache: env::var_os(CHILD_EMBEDDED_CACHE_ENV).map(PathBuf::from),
        prespawned: env::var_os(CHILD_SPARE_ENV).is_some_and(|v| v == "1"),
    };
    #[cfg(unix)]
    let owner = process_id(CHILD_OWNER_ENV);
    let deferred = defer_shutdown();

    let booted = crate::process_env::remove_while_single_threaded(&CHILD_ENV)
        .map(|()| {
            // For `cli_set_process_title()` in a host that registers it.
            // SAFETY: the process still runs one thread, and a child takes
            // its arguments from the preamble, never from `std::env::args`.
            unsafe { ripht_php_sapi::capture_process_title() };
        })
        .map_err(ChildBootError::Environment)
        .and(deferred)
        .and_then(|()| {
            #[cfg(unix)]
            if let Some(owner) = owner {
                super::sys::spawn_masked(
                    std::thread::Builder::new().name("ripht-child-owner".into()),
                    move || loop {
                        // SAFETY: getppid has no arguments and returns the current parent.
                        if unsafe { libc::getppid() }.unsigned_abs() != owner {
                            // SAFETY: the worker is gone. Stop even if PHP is spinning.
                            unsafe { libc::_exit(137) }
                        }
                        std::thread::sleep(Duration::from_millis(50));
                    },
                )
                .map_err(|error| ChildBootError::Reactor(error.to_string()))?;
            }
            boot_child(
                told,
                &registered,
                floor.as_ref(),
                config,
                functions,
                classes,
            )
        });
    let status = match booted {
        Ok(status) => status,
        Err(error) => {
            let _ = writeln!(io::stderr(), "ripht: PHP child refused to boot: {error}");

            BOOT_REFUSED
        }
    };

    if let Some(floor) = &floor {
        floor.reset();
    }

    std::process::exit(status);
}

/// Leaves shutdown to the host that ends this child's worker, when it has one.
fn defer_shutdown() -> Result<(), ChildBootError> {
    #[cfg(feature = "serve")]
    if let Some(host) = process_id(CHILD_HOST_ENV) {
        ripht_php_worker::defer_shutdown_to(host)
            .map_err(|error| ChildBootError::Shutdown(error.to_string()))?;
        #[cfg(unix)]
        platform::unblock_shutdown_signals();
    }

    Ok(())
}

/// The process id in the variable `name`.
fn process_id(name: &str) -> Option<u32> {
    env::var(name).ok()?.parse().ok()
}

/// What this child's environment said before its variables were removed.
struct ChildEnv {
    socket: Option<std::ffi::OsString>,
    embedded_cache: Option<PathBuf>,
    prespawned: bool,
}

fn boot_child(
    told: ChildEnv,
    registered: &RegisteredExtensions,
    floor: Option<&Floor>,
    config: SapiConfig,
    functions: Vec<ripht_php_sapi::native::OwnedFunction>,
    classes: Vec<ripht_php_sapi::native::OwnedClass>,
) -> Result<i32, ChildBootError> {
    let socket = platform::inherited_socket(told.socket.as_deref())?;
    let (socket, preamble) = platform::consume_preamble(socket)?;
    let transforms = config.compile_transform_identity().unwrap_or_default();
    if transforms != preamble.ini.compile_transforms {
        return Err(ChildBootError::CompileTransforms {
            child: transforms,
            parent: preamble.ini.compile_transforms,
        });
    }
    let floor =
        floor.ok_or_else(|| ChildBootError::Reactor("the set has no runtime floor".to_string()))?;
    let facts = floor.facts();

    // A nested child gets the same program, limit, INI and embedded files.
    floor.install(registered);
    let _ = facts.children.boot.set(preamble.program.clone());
    if let Some(cache) = told.embedded_cache {
        let _ = facts.children.embedded_cache.set(cache);
    }

    if let Some(secret) = preamble.secret {
        let _ = facts
            .fingerprints
            .install(FingerprintSecret::from_transferred(secret));
    }

    // The same INI the host started with, so a child sees what its parent sees:
    // `auto_prepend_file` names a virtual file the host's compile hook (installed
    // at MINIT by the host's `main`, which a child re-runs) resolves.
    let _ = facts.children.ini.set(preamble.ini.clone());
    let _ = facts.children.origin.set(Origin::of_this_process());
    let config = preamble.ini.clone().child_config(config);

    process::configure_engine_with(config, registered, functions, classes)
        .map_err(|error| ChildBootError::Engine(error.to_string()))?;
    Engine::start().map_err(|error| ChildBootError::Engine(error.to_string()))?;
    #[cfg(unix)]
    process::ignore_sigpipe();

    let reactor = floor.reactor();

    reactor.open().map_err(ChildBootError::Reactor)?;
    let handle = reactor.adopt(socket).map_err(ChildBootError::Reactor)?;
    #[cfg(unix)]
    let _capabilities = facts
        .capabilities
        .enter()
        .map_err(|error| ChildBootError::Capabilities(error.to_string()))?;

    Ok(run_boot_php(&preamble.program, handle, told.prespawned))
}

/// Runs the boot PHP and returns the process exit status. Each piece of PHP output
/// reaches the inherited stdout before PHP goes on, because the child entry may end
/// the process without returning. The task responds over its socket, so it goes on
/// when nobody reads its stdout any more.
fn run_boot_php(program: &Program, handle: u64, prespawned: bool) -> i32 {
    let command = CliRequest::new()
        .env(CHILD_HANDLE_ENV, handle.to_string())
        .build_inline(boot_code(program, prespawned));

    let mut stdout = ChunkStdout::new().ok();
    let executed = Engine::execute_cli_streaming(command, move |chunk| {
        let written = stdout
            .as_mut()
            .map_or(Ok(()), |stdout| stdout.write_all(chunk));
        if let Err(error) = written {
            stdout = None;
            if error.kind() != io::ErrorKind::BrokenPipe {
                let _ = writeln!(io::stderr(), "ripht: PHP child output truncated: {error}");
            }
        }
    });

    match executed {
        Ok(result) => i32::from(crate::command::exit_code(&result)),
        Err(error) => {
            let _ = writeln!(io::stderr(), "ripht: PHP child failed to execute: {error}");

            EXECUTION_FAILED
        }
    }
}

/// The PHP a child runs: it requires `auto_prepend_file`, the autoload file and the
/// bootstrap file, then calls the entry and exits with what it returns, or 0 for
/// nothing.
///
/// PHP runs `auto_prepend_file` only around a primary script, never around inline
/// code, and a child boots inline. The child therefore asks the engine for the value
/// it resolved, whether it came from a host entry or a `php.ini` the child loaded,
/// and requires it first, so it sees what the host's scripts see. The snippet binds
/// no variable, so the prepend runs in a global scope with nothing of the child's in
/// it. A virtual name (one a compile hook resolves) is required as a name, never
/// opened as a file by Rust. A prepend that cannot be opened or that throws is fatal,
/// as for a primary script: the child exits (255 for a fatal error) before calling
/// the child entry, so the parent's channel reads end-of-file.
/// `auto_append_file` is not replayed.
///
/// Without the autoload file, the entry's class or its method, the child writes one
/// line that names all of them to stderr and exits [`BOOT_REFUSED`]. A parse error or
/// an uncaught throw in the autoload stays PHP's fatal error.
fn boot_code(program: &Program, prespawned: bool) -> Vec<u8> {
    let entry = &program.entry;
    let (class, method) = entry.split_once("::").unwrap_or((entry, ""));
    let autoload = String::from_utf8_lossy(&program.autoload);
    let mut code = Vec::with_capacity(6 * program.autoload.len() + 1024);

    code.extend_from_slice(
        b"if ((string) ini_get('auto_prepend_file') !== '') { require (string) ini_get('auto_prepend_file'); } if (!is_file(",
    );
    push_php_literal(&mut code, &program.autoload);
    code.extend_from_slice(b")) ");
    push_refusal(
        &mut code,
        entry,
        &format!("autoload file {autoload} does not exist"),
    );
    code.extend_from_slice(b"include_once ");
    push_php_literal(&mut code, &program.autoload);
    if !program.bootstrap.is_empty() {
        code.extend_from_slice(b"; require ");
        push_php_literal(&mut code, &program.bootstrap);
    }
    code.extend_from_slice(b"; if (!is_callable(");
    push_php_literal(&mut code, entry.as_bytes());
    code.extend_from_slice(b")) { if (!class_exists(");
    push_php_literal(&mut code, class.as_bytes());
    code.extend_from_slice(b") && !interface_exists(");
    push_php_literal(&mut code, class.as_bytes());
    code.extend_from_slice(b", false) && !trait_exists(");
    push_php_literal(&mut code, class.as_bytes());
    code.extend_from_slice(b", false)) ");
    push_refusal(
        &mut code,
        entry,
        &format!("class {class} not found (autoload file: {autoload})"),
    );
    push_refusal(
        &mut code,
        entry,
        &format!("class {class} has no public static method {method} (autoload file: {autoload})"),
    );
    code.extend_from_slice(b"} ");
    if prespawned {
        code.extend_from_slice(
            b"ripht_fd_write((int) getenv('RIPHT_CHILD_HANDLE'), 'R'); if ((ripht_fd_read((int) getenv('RIPHT_CHILD_HANDLE'), 1)['data'] ?? '') !== 'L') { exit(98); } ",
        );
    }
    code.extend_from_slice(b"exit((");
    push_php_literal(&mut code, entry.as_bytes());
    code.extend_from_slice(b")() ?? 0);");

    code
}

/// A PHP block that writes why `entry` cannot run to stderr and exits
/// [`BOOT_REFUSED`].
fn push_refusal(code: &mut Vec<u8>, entry: &str, missing: &str) {
    code.extend_from_slice(b"{ file_put_contents('php://stderr', ");
    push_php_literal(
        code,
        format!("ripht: cannot run the PHP child entry {entry}: {missing}").as_bytes(),
    );
    code.extend_from_slice(format!(".PHP_EOL); exit({BOOT_REFUSED}); }} ").as_bytes());
}

fn push_php_literal(code: &mut Vec<u8>, text: &[u8]) {
    code.push(b'\'');

    for &byte in text {
        if byte == b'\\' || byte == b'\'' {
            code.push(b'\\');
        }

        code.push(byte);
    }

    code.push(b'\'');
}

#[cfg(test)]
mod tests {
    use std::io::{Cursor, Read};

    use super::*;

    const AUTOLOAD: &[u8] = b"/app/vendor/autoload.php";
    const ENTRY: &str = "App\\Child::main";

    fn encode_preamble(
        autoload: &[u8],
        secret: Option<&[u8]>,
        ini: &InheritedIni,
    ) -> Result<Vec<u8>, String> {
        encode_program(
            &Program {
                autoload: autoload.to_vec(),
                entry: ENTRY.to_string(),
                ..Program::default()
            },
            secret,
            ini,
        )
    }

    fn defaults() -> InheritedIni {
        InheritedIni::of(&SapiConfig::new())
    }

    fn body_with(version: u8) -> Vec<u8> {
        let mut frame = encode_preamble(AUTOLOAD, None, &defaults()).expect("bounded");

        frame[7] = version;
        frame
    }

    #[test]
    fn a_preamble_round_trips() {
        let frame = encode_preamble(AUTOLOAD, Some(b"key-bytes"), &defaults()).expect("bounded");
        let preamble = read_preamble(&mut Cursor::new(frame)).expect("valid");

        assert_eq!(
            preamble,
            Preamble {
                program: Program {
                    autoload: AUTOLOAD.to_vec(),
                    entry: ENTRY.to_string(),
                    ..Program::default()
                },
                secret: Some(b"key-bytes".to_vec()),
                ini: defaults(),
            }
        );
    }

    #[test]
    fn no_secret_crosses_as_an_empty_field() {
        let frame = encode_preamble(AUTOLOAD, None, &defaults()).expect("bounded");

        assert_eq!(
            read_preamble(&mut Cursor::new(frame))
                .expect("valid")
                .secret,
            None
        );
    }

    /// The init frame PHP writes after the preamble must still be in the stream.
    #[test]
    fn reading_the_preamble_leaves_the_next_frame_unread() {
        let mut stream = encode_preamble(AUTOLOAD, None, &defaults()).expect("bounded");

        stream.extend_from_slice(b"\0\0\0\x04init");

        let mut cursor = Cursor::new(stream);
        read_preamble(&mut cursor).expect("valid");
        let mut rest = Vec::new();
        cursor.read_to_end(&mut rest).expect("read rest");

        assert_eq!(rest, b"\0\0\0\x04init");
    }

    #[test]
    fn a_wrong_version_is_refused() {
        assert!(matches!(
            read_preamble(&mut Cursor::new(body_with(VERSION + 1))),
            Err(PreambleError::Version(version)) if version == VERSION + 1
        ));
    }

    #[test]
    fn a_wrong_magic_is_refused() {
        let mut frame = encode_preamble(AUTOLOAD, None, &defaults()).expect("bounded");

        frame[4] = b'X';

        assert!(matches!(
            read_preamble(&mut Cursor::new(frame)),
            Err(PreambleError::Magic)
        ));
    }

    #[test]
    fn an_over_long_body_is_refused_before_it_is_read() {
        let frame = u32::try_from(MAX_BODY_LENGTH + 1)
            .expect("small")
            .to_be_bytes();

        assert!(matches!(
            read_preamble(&mut Cursor::new(frame)),
            Err(PreambleError::Length(_))
        ));
    }

    #[test]
    fn a_truncated_or_padded_body_is_refused() {
        let mut truncated = encode_preamble(AUTOLOAD, None, &defaults()).expect("bounded");

        truncated.pop();

        assert!(matches!(
            read_preamble(&mut Cursor::new(truncated)),
            Err(PreambleError::Read(_))
        ));

        let mut padded = encode_preamble(AUTOLOAD, None, &defaults()).expect("bounded");
        let length = u32::from_be_bytes(padded[..4].try_into().expect("prefix")) + 1;

        padded[..4].copy_from_slice(&length.to_be_bytes());
        padded.push(0);

        assert!(matches!(
            read_preamble(&mut Cursor::new(padded)),
            Err(PreambleError::Layout)
        ));
    }

    #[test]
    fn an_empty_stream_is_refused() {
        assert!(matches!(
            read_preamble(&mut Cursor::new(Vec::new())),
            Err(PreambleError::Read(_))
        ));
    }

    #[test]
    fn an_over_bound_field_is_not_encoded() {
        assert!(encode_preamble(&[b'a'; MAX_AUTOLOAD_LENGTH + 1], None, &defaults()).is_err());
        assert!(encode_preamble(AUTOLOAD, Some(&[0; MAX_SECRET_LENGTH + 1]), &defaults()).is_err());
    }

    #[test]
    fn the_boot_code_quotes_the_path_as_a_php_literal() {
        let code = String::from_utf8(boot_code(
            &Program {
                autoload: br"/a'b\c/autoload.php".to_vec(),
                entry: ENTRY.to_string(),
                ..Program::default()
            },
            false,
        ))
        .expect("utf-8");

        assert!(code.contains(r"include_once '/a\'b\\c/autoload.php';"));
        assert!(code.contains(r"is_callable('App\\Child::main')"));
        assert!(code.contains(r"('App\\Child::main')()"));
    }

    #[test]
    fn the_boot_code_requires_the_resolved_prepend_before_the_autoload() {
        let code = String::from_utf8(boot_code(
            &Program {
                autoload: b"/app/autoload.php".to_vec(),
                entry: ENTRY.to_string(),
                ..Program::default()
            },
            false,
        ))
        .expect("utf-8");
        let prepend = code.find("require (string)").expect("prepend required");
        let autoload = code
            .find("include_once '/app/autoload.php'")
            .expect("autoload");

        assert!(code.starts_with("if ((string) ini_get('auto_prepend_file') !== '')"));
        assert!(prepend < autoload);
        assert!(
            !code.contains('$'),
            "the boot snippet must bind no variable"
        );
    }

    #[test]
    fn an_older_frame_is_refused() {
        for version in 1..VERSION {
            assert!(matches!(
                read_preamble(&mut Cursor::new(body_with(version))),
                Err(PreambleError::Version(older)) if older == version
            ));
        }
    }

    #[test]
    fn the_host_identity_crosses_and_reaches_the_child_config() {
        let ini = InheritedIni::of(
            &SapiConfig::new()
                .executable_location("/opt/host/bin/host")
                .pretty_name("Host CLI")
                .server_software("host/1"),
        );
        let frame = encode_preamble(AUTOLOAD, None, &ini).expect("bounded");
        let received = read_preamble(&mut Cursor::new(frame)).expect("valid").ini;

        assert_eq!(received, ini);

        let config = received.child_config(SapiConfig::new());

        assert_eq!(
            config.executable_location.as_deref(),
            Some("/opt/host/bin/host")
        );
        assert_eq!(config.pretty_name, "Host CLI");
        assert_eq!(config.server_software, "host/1");
    }

    #[test]
    fn an_unset_executable_location_stays_unset() {
        assert_eq!(
            defaults()
                .child_config(SapiConfig::new())
                .executable_location,
            None
        );
    }

    fn host_ini() -> InheritedIni {
        InheritedIni::of(
            &SapiConfig::new()
                .ini_entry("auto_prepend_file", "app://vocabulary.php")
                .ini_entry("memory_limit", "-1")
                .ini_defaults(vec![("precision".into(), "5".into())])
                .ignore_php_ini(true)
                .ignore_ini_errors(true)
                .ini_path("/etc/host"),
        )
    }

    #[test]
    fn host_ini_round_trips_through_the_preamble() {
        let ini = host_ini();
        let frame = encode_preamble(AUTOLOAD, None, &ini).expect("bounded");

        assert_eq!(
            read_preamble(&mut Cursor::new(frame)).expect("valid").ini,
            ini
        );
    }

    #[test]
    fn a_child_config_keeps_every_host_entry_and_adds_no_time_limit() {
        let config = host_ini().child_config(SapiConfig::new());

        assert_eq!(config.sapi_name, "cli");
        assert!(config.ignore_php_ini);
        assert!(config.ignore_ini_errors);
        assert_eq!(config.ini_path.as_deref(), Some("/etc/host"));
        assert!(
            config
                .ini_entries
                .contains(&("memory_limit".into(), "-1".into()))
        );
        assert!(
            config
                .ini_entries
                .contains(&("auto_prepend_file".into(), "app://vocabulary.php".into()))
        );
        assert_eq!(
            config.ini_entries.last(),
            Some(&("max_execution_time".into(), "0".into()))
        );
        // The host's defaults below php.ini, cleared or replaced, cross as well.
        assert_eq!(config.ini_defaults, [("precision".into(), "5".into())]);
    }

    #[test]
    fn a_child_registers_the_hosts_compatibility_functions() {
        for (cli_functions, fastcgi_finish_request) in
            [(false, true), (true, false), (true, true), (false, false)]
        {
            let ini = InheritedIni::of(
                &SapiConfig::new()
                    .cli_functions(cli_functions)
                    .fastcgi_finish_request_compatibility(fastcgi_finish_request),
            );
            let frame = encode_preamble(AUTOLOAD, None, &ini).expect("bounded");
            let config = read_preamble(&mut Cursor::new(frame))
                .expect("valid")
                .ini
                .child_config(SapiConfig::new());

            assert_eq!(config.cli_functions, cli_functions);
            assert_eq!(
                config.fastcgi_finish_request_compatibility,
                fastcgi_finish_request
            );
        }
    }

    #[test]
    fn a_host_time_limit_is_not_overridden() {
        let config = InheritedIni::of(&SapiConfig::new().ini_entry("max_execution_time", "7"))
            .child_config(SapiConfig::new());
        let limits: Vec<_> = config
            .ini_entries
            .iter()
            .filter(|(key, _)| key == "max_execution_time")
            .collect();

        assert_eq!(
            limits,
            [&("max_execution_time".to_string(), "7".to_string())]
        );
    }

    #[test]
    fn ini_past_the_bound_is_not_encoded() {
        let ini = InheritedIni::of(&SapiConfig::new().ini_entry("k", "v".repeat(MAX_INI_LENGTH)));

        assert_eq!(
            encode_preamble(AUTOLOAD, None, &ini).expect_err("over bound"),
            "child_ini_too_large"
        );
    }

    #[test]
    fn a_count_that_overruns_the_body_is_refused() {
        let mut frame = encode_preamble(
            AUTOLOAD,
            None,
            &InheritedIni::of(&SapiConfig::new().ini_entries(Vec::new())),
        )
        .expect("bounded");
        let count_at = frame.len() - 4;

        frame[count_at..].copy_from_slice(&u32::MAX.to_be_bytes());

        assert!(matches!(
            read_preamble(&mut Cursor::new(frame)),
            Err(PreambleError::Layout)
        ));
    }

    #[test]
    fn an_unknown_flag_bit_is_refused() {
        let mut frame = encode_preamble(AUTOLOAD, None, &defaults()).expect("bounded");
        let flags_at = 4 + FIXED_BODY_LENGTH - MIN_INI_LENGTH + AUTOLOAD.len() + ENTRY.len();

        frame[flags_at] = 0x80;

        assert!(matches!(
            read_preamble(&mut Cursor::new(frame)),
            Err(PreambleError::Layout)
        ));
    }

    /// A preamble at every bound is written before any child reads, so it must fit a
    /// socket's send buffer on its own (8 KiB on macOS).
    #[cfg(unix)]
    #[test]
    fn a_preamble_at_every_bound_fits_an_unread_socket() {
        use std::io::Write;
        use std::os::unix::net::UnixStream;

        let base = InheritedIni::of(&SapiConfig::new().ini_entries(Vec::new())).encoded_length();
        let entry = "x".repeat(MAX_INI_LENGTH - base - 8 - 1);
        let ini = InheritedIni::of(&SapiConfig::new().ini_entries(vec![("k".into(), entry)]));
        let program = Program {
            autoload: vec![b'a'; MAX_AUTOLOAD_LENGTH - 1],
            bootstrap: vec![b'b'],
            entry: format!("Task::{}", "x".repeat(MAX_ENTRY_LENGTH - 6)),
            max_active: Some(8),
        };
        let frame = encode_program(&program, Some(&[1; MAX_SECRET_LENGTH]), &ini)
            .expect("every field at its bound");
        assert_eq!(frame.len(), 4 + MAX_BODY_LENGTH);
        assert_eq!(parse_body(&frame[4..]).expect("program").program, program);
        let (mut writer, _reader) = UnixStream::pair().expect("pair");

        writer.set_nonblocking(true).expect("nonblocking");
        writer
            .write_all(&frame)
            .expect("the whole frame is buffered without a reader");
    }
}
