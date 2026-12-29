use super::*;

/// Executable, arguments, environment, and identity checks used to spawn one
/// PHP worker process.
///
/// Workers always start with a **cleared environment** so stray shell variables
/// never leak into PHP; pass everything the worker needs (such as `PHPRC` for a
/// custom `php.ini`) via [`Self::env`] or [`Self::overlay_envs`].
///
/// [`HostRuntime::start`](crate::HostRuntime::start) and
/// [`ServerBuilder`](crate::ServerBuilder) expect one `WorkerCommand` per
/// worker slot. Under [`WorkerCount::Fixed`](crate::WorkerCount::Fixed), the
/// list length must match the fixed worker count; under
/// [`WorkerCount::Auto`](crate::WorkerCount::Auto), the list length determines
/// the worker count. To trace only part of a pool, call
/// [`Self::function_tracing`] with `true` on only a subset of the commands.
#[derive(Clone)]
pub struct WorkerCommand {
    /// Worker executable.
    pub(super) program: PathBuf,
    #[cfg(target_os = "macos")]
    executable_identity: Option<(u64, u64)>,
    /// Worker-mode command arguments.
    pub(super) args: Vec<OsString>,
    #[cfg(unix)]
    arg0: Option<OsString>,
    /// Explicit environment passed to the worker.
    pub(super) env: BTreeMap<OsString, OsString>,
    /// Optional application working directory.
    pub(super) current_dir: Option<PathBuf>,
    /// Optional PHP runtime identity required during the worker handshake.
    pub(super) runtime: Option<WorkerRuntimeIdentity>,
    /// Engine-extension fingerprint the worker must report; empty for none.
    pub(super) extension_fingerprint: String,
    /// The template this command's workers fork from; none executes each one.
    #[cfg(unix)]
    pub(super) template: Option<Arc<WorkerTemplate>>,
    pub(super) process_faults: ProcessFaults,
}

#[derive(Clone, Default)]
pub(super) struct ProcessFaults {
    #[cfg(test)]
    try_wait: Arc<AtomicUsize>,
    #[cfg(test)]
    kill: Arc<AtomicUsize>,
    #[cfg(test)]
    wait: Arc<AtomicUsize>,
    #[cfg(test)]
    wait_attempts: Arc<AtomicUsize>,
    #[cfg(test)]
    kill_block: Arc<ProcessBlock>,
}

#[cfg(unix)]
pub(super) struct WorkerApplicationStdout {
    pub(super) descriptor: OwnedFd,
}

#[cfg(unix)]
impl WorkerApplicationStdout {
    pub(super) fn current() -> Result<Self, std::io::Error> {
        let stdout = std::io::stdout();

        Self::duplicate(stdout.as_fd())
    }

    pub(super) fn duplicate(stdout: BorrowedFd<'_>) -> Result<Self, std::io::Error> {
        let descriptor = stdout.try_clone_to_owned()?;

        if descriptor.as_raw_fd() != WORKER_APPLICATION_STDOUT_FD {
            return Ok(Self { descriptor });
        }

        let replacement = descriptor.as_fd().try_clone_to_owned()?;

        Ok(Self {
            descriptor: replacement,
        })
    }

    pub(super) fn spawn(self, command: &mut Command) -> Result<Child, std::io::Error> {
        let source = self.descriptor.as_raw_fd();
        let mut descriptors = ChildDescriptors::prepare();

        debug_assert_ne!(source, WORKER_APPLICATION_STDOUT_FD);

        // SAFETY: the callback runs after fork and before exec. It captures
        // integer descriptors and a buffer allocated before fork, and makes only
        // system calls that do not allocate.
        unsafe {
            command.pre_exec(move || {
                install_worker_application_stdout(source)?;
                descriptors.close_on_exec_above(WORKER_APPLICATION_STDOUT_FD);
                restore_ignored_hangup();
                restore_open_file_limit();
                Ok(())
            });
        }

        command.spawn()
    }
}

#[cfg(unix)]
fn install_worker_application_stdout(source: RawFd) -> Result<(), std::io::Error> {
    // SAFETY: `source` is a live duplicated descriptor owned by the parent at
    // fork, and dup2 atomically replaces the child-only fixed descriptor.
    if unsafe { dup2(source, WORKER_APPLICATION_STDOUT_FD) } == -1 {
        return Err(std::io::Error::last_os_error());
    }

    // SAFETY: the successful dup2 above created the child-owned destination;
    // this closes only the now-redundant child copy of `source`.
    if unsafe { close(source) } == -1 {
        return Err(std::io::Error::last_os_error());
    }

    Ok(())
}

#[cfg(unix)]
unsafe extern "C" {
    fn dup2(old_descriptor: std::ffi::c_int, new_descriptor: std::ffi::c_int) -> std::ffi::c_int;
    fn close(descriptor: std::ffi::c_int) -> std::ffi::c_int;
}

#[cfg(test)]
struct ProcessBlock {
    enabled: AtomicBool,
    entered: Semaphore,
    release: Semaphore,
}

#[cfg(test)]
impl Default for ProcessBlock {
    fn default() -> Self {
        Self {
            enabled: AtomicBool::new(false),
            entered: Semaphore::new(0),
            release: Semaphore::new(0),
        }
    }
}

#[cfg(test)]
impl ProcessBlock {
    async fn enter_if_enabled(&self) {
        if !self.enabled.swap(false, Ordering::SeqCst) {
            return;
        }
        self.entered.add_permits(1);
        if let Ok(permit) = self.release.acquire().await {
            permit.forget();
        }
    }

    #[cfg(all(test, unix))]
    fn drain(semaphore: &Semaphore) {
        while let Ok(permit) = semaphore.try_acquire() {
            permit.forget();
        }
    }
}

/// A worker's process: a child the host executed, one its template forked, or
/// on Windows one the host started in its own job object.
pub(super) enum WorkerProcess {
    #[cfg(unix)]
    Exec(Child),
    #[cfg(unix)]
    Forked(ForkedWorker),
    #[cfg(windows)]
    Job(JobProcess),
}

impl WorkerProcess {
    pub(super) fn id(&self) -> Option<u32> {
        match self {
            #[cfg(unix)]
            Self::Exec(child) => child.id(),
            #[cfg(unix)]
            Self::Forked(worker) => Some(worker.id()),
            #[cfg(windows)]
            Self::Job(process) => Some(process.id()),
        }
    }

    pub(super) fn try_wait(&mut self) -> std::io::Result<Option<ExitStatus>> {
        match self {
            #[cfg(unix)]
            Self::Exec(child) => child.try_wait(),
            #[cfg(unix)]
            Self::Forked(worker) => Ok(worker.try_wait()),
            #[cfg(windows)]
            Self::Job(process) => process.try_wait(),
        }
    }

    pub(super) async fn kill(&mut self) -> std::io::Result<()> {
        match self {
            #[cfg(unix)]
            Self::Exec(child) => child.kill().await,
            #[cfg(unix)]
            Self::Forked(worker) => {
                worker.kill().await;
                Ok(())
            }
            #[cfg(windows)]
            Self::Job(process) => process.kill(),
        }
    }

    pub(super) async fn wait(&mut self) -> std::io::Result<ExitStatus> {
        match self {
            #[cfg(unix)]
            Self::Exec(child) => child.wait().await,
            #[cfg(unix)]
            Self::Forked(worker) => Ok(worker.wait().await),
            #[cfg(windows)]
            Self::Job(process) => process.wait().await,
        }
    }
}

/// A worker's response stream: an executed child's stdout, or the pipe a
/// forked worker writes.
pub(super) type WorkerStdout = Box<dyn AsyncRead + Send + Unpin>;

/// A started worker process and its streams, before its handshake.
pub(super) struct Launch<T> {
    pub(super) child: WorkerProcess,
    pub(super) stdin: Box<dyn AsyncWrite + Send + Unpin>,
    pub(super) stdout: WorkerStdout,
    /// The init frame's payload; a forked worker takes none.
    pub(super) init: Option<T>,
}

impl ProcessFaults {
    #[cfg(test)]
    fn consume(counter: &AtomicUsize) -> bool {
        counter
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |remaining| {
                if remaining == usize::MAX {
                    Some(usize::MAX)
                } else {
                    remaining.checked_sub(1)
                }
            })
            .is_ok()
    }

    pub(super) fn try_wait(
        &self,
        child: &mut WorkerProcess,
    ) -> std::io::Result<Option<ExitStatus>> {
        #[cfg(test)]
        if Self::consume(&self.try_wait) {
            return Err(injected_process_error("try_wait"));
        }
        child.try_wait()
    }

    pub(super) async fn kill(&self, child: &mut WorkerProcess) -> std::io::Result<()> {
        #[cfg(test)]
        self.kill_block.enter_if_enabled().await;
        #[cfg(test)]
        if Self::consume(&self.kill) {
            return Err(injected_process_error("kill"));
        }
        child.kill().await
    }

    pub(super) async fn wait(&self, child: &mut WorkerProcess) -> std::io::Result<ExitStatus> {
        #[cfg(test)]
        self.wait_attempts.fetch_add(1, Ordering::SeqCst);
        #[cfg(test)]
        if Self::consume(&self.wait) {
            return Err(injected_process_error("wait"));
        }
        child.wait().await
    }
}

#[cfg(all(test, unix))]
#[derive(Clone, Default)]
pub(crate) struct ProcessFaultControl(pub(super) ProcessFaults);

#[cfg(all(test, unix))]
pub(crate) struct ProcessKillBlockGuard {
    block: Arc<ProcessBlock>,
    released: bool,
}

#[cfg(all(test, unix))]
impl ProcessKillBlockGuard {
    pub(crate) async fn wait_until_blocked(&self) {
        if let Ok(permit) = self.block.entered.acquire().await {
            permit.forget();
        }
    }

    pub(crate) fn release(mut self) {
        self.release_once();
    }

    fn release_once(&mut self) {
        if self.released {
            return;
        }
        self.block.enabled.store(false, Ordering::SeqCst);
        self.block.release.add_permits(1);
        self.released = true;
    }
}

#[cfg(all(test, unix))]
impl Drop for ProcessKillBlockGuard {
    fn drop(&mut self) {
        self.release_once();
    }
}

#[cfg(all(test, unix))]
impl ProcessFaultControl {
    pub(crate) fn block_next_kill(&self) -> ProcessKillBlockGuard {
        ProcessBlock::drain(&self.0.kill_block.entered);
        ProcessBlock::drain(&self.0.kill_block.release);
        self.0.kill_block.enabled.store(true, Ordering::SeqCst);
        ProcessKillBlockGuard {
            block: Arc::clone(&self.0.kill_block),
            released: false,
        }
    }

    pub(crate) fn fail_persistently(&self, try_wait: bool, kill: bool, wait: bool) {
        self.0
            .try_wait
            .store(if try_wait { usize::MAX } else { 0 }, Ordering::SeqCst);
        self.0
            .kill
            .store(if kill { usize::MAX } else { 0 }, Ordering::SeqCst);
        self.0
            .wait
            .store(if wait { usize::MAX } else { 0 }, Ordering::SeqCst);
    }

    pub(crate) fn release(&self) {
        self.0.try_wait.store(0, Ordering::SeqCst);
        self.0.kill.store(0, Ordering::SeqCst);
        self.0.wait.store(0, Ordering::SeqCst);
    }

    pub(crate) fn wait_attempts(&self) -> usize {
        self.0.wait_attempts.load(Ordering::SeqCst)
    }
}

#[cfg(test)]
fn injected_process_error(operation: &str) -> std::io::Error {
    std::io::Error::other(format!("injected process {operation} failure"))
}

impl WorkerCommand {
    /// Creates a hermetic worker command for a nonempty absolute executable path.
    ///
    /// Workers inherit no ambient environment, except that a Windows worker
    /// keeps the host's `SystemRoot`, without which PHP's curl extension fails to
    /// start. Callers must add every other required environment value explicitly
    /// with [`Self::env`].
    ///
    /// # Errors
    ///
    /// - [`RuntimeError::MissingProgram`] — `program` is empty.
    /// - [`RuntimeError::ProgramMustBeAbsolute`] — `program` is a relative
    ///   path. Workers spawn with a cleared environment and possibly a
    ///   changed working directory, so only absolute paths are accepted.
    pub fn new(program: PathBuf) -> Result<Self, RuntimeError> {
        if program.as_os_str().is_empty() {
            return Err(RuntimeError::MissingProgram);
        }

        if !program.is_absolute() {
            return Err(RuntimeError::ProgramMustBeAbsolute);
        }

        #[cfg(not(windows))]
        let env = BTreeMap::new();
        #[cfg(windows)]
        let env = std::env::var_os("SystemRoot")
            .map(|root| ("SystemRoot".into(), root))
            .into_iter()
            .collect();

        Ok(Self {
            program,
            #[cfg(target_os = "macos")]
            executable_identity: None,
            args: Vec::new(),
            #[cfg(unix)]
            arg0: None,
            env,
            current_dir: None,
            runtime: None,
            extension_fingerprint: String::new(),
            #[cfg(unix)]
            template: None,
            process_faults: ProcessFaults::default(),
        })
    }

    /// Refuses to start another worker if the executable path changes identity.
    #[cfg(target_os = "macos")]
    pub fn pin_executable(mut self) -> Result<Self, RuntimeError> {
        use std::os::unix::fs::MetadataExt;
        let metadata = self.program.metadata().map_err(RuntimeError::Io)?;
        self.executable_identity = Some((metadata.dev(), metadata.ino()));
        Ok(self)
    }

    /// Creates a hermetic worker command from a validated PHP build.
    ///
    /// The PHP build owns path and digest validation; callers cannot substitute
    /// an arbitrary worker path while retaining the profile identity.
    #[cfg(all(
        feature = "php-build",
        any(target_os = "macos", target_os = "linux", windows)
    ))]
    pub fn from_php_build(bundle: &crate::PhpBuild) -> Result<Self, RuntimeError> {
        let profile = bundle.metadata();
        let program = bundle.root().join(profile.artifacts().worker().as_str());
        let runtime_identity = WorkerRuntimeIdentity::try_new(
            profile.runtime_fingerprint(),
            profile.php_version(),
            profile
                .extensions()
                .iter()
                .map(|extension| extension.name().to_string())
                .collect(),
        )
        .expect("validated runtime profile must produce a canonical worker identity");
        Ok(Self::new(program)?
            .current_dir(bundle.root().to_path_buf())
            .runtime_identity(runtime_identity))
    }

    /// Appends one worker-mode argument.
    pub fn arg(mut self, arg: impl Into<OsString>) -> Self {
        self.args.push(arg.into());
        self
    }

    /// Sets the argument the worker sees as the program name.
    #[cfg(unix)]
    pub fn arg0(mut self, arg0: impl Into<OsString>) -> Self {
        self.arg0 = Some(arg0.into());
        self
    }

    /// The environment this command will spawn with.
    ///
    /// Workers spawn with a cleared environment, so this map is the whole of
    /// what a worker process will see.
    #[must_use]
    pub fn environment(&self) -> &BTreeMap<OsString, OsString> {
        &self.env
    }

    /// Adds one explicit worker environment value.
    pub fn env(mut self, name: impl Into<OsString>, value: impl Into<OsString>) -> Self {
        insert_environment(&mut self.env, name.into(), value.into());
        self
    }

    /// Requests function-observer registration before the worker starts PHP.
    ///
    /// The worker bootstrap must honor
    /// `ripht_php_worker::is_trace_observer_requested` while constructing its
    /// `ripht_php_sapi::SapiConfig`. A worker that does not honor the request
    /// stays serviceable and reports a typed refusal when it receives a trace
    /// selection.
    pub fn function_tracing(mut self, enabled: bool) -> Self {
        if enabled {
            insert_environment(
                &mut self.env,
                ripht_php_protocol::WORKER_TRACE_ENV.into(),
                ripht_php_protocol::WORKER_TRACE_TOKEN.into(),
            );
        } else {
            self.env
                .remove(std::ffi::OsStr::new(ripht_php_protocol::WORKER_TRACE_ENV));
        }

        self
    }

    /// Whether the worker starts PHP with the function observer.
    pub(crate) fn traces(&self) -> bool {
        self.env
            .contains_key(std::ffi::OsStr::new(ripht_php_protocol::WORKER_TRACE_ENV))
    }

    /// Replaces the complete worker environment, including the `SystemRoot` that
    /// [`Self::new`] keeps on Windows.
    pub fn replace_envs<I, K, V>(mut self, values: I) -> Self
    where
        I: IntoIterator<Item = (K, V)>,
        K: Into<OsString>,
        V: Into<OsString>,
    {
        self.env.clear();

        for (name, value) in values {
            insert_environment(&mut self.env, name.into(), value.into());
        }

        self
    }

    /// Overlays explicit worker environment values.
    pub fn overlay_envs<I, K, V>(mut self, values: I) -> Self
    where
        I: IntoIterator<Item = (K, V)>,
        K: Into<OsString>,
        V: Into<OsString>,
    {
        for (name, value) in values {
            insert_environment(&mut self.env, name.into(), value.into());
        }

        self
    }

    /// Sets the worker application directory.
    pub fn current_dir(mut self, path: PathBuf) -> Self {
        self.current_dir = Some(path);
        self
    }

    /// Requires the worker to report an exact static PHP runtime identity.
    pub fn runtime_identity(mut self, identity: WorkerRuntimeIdentity) -> Self {
        self.runtime = Some(identity);
        self
    }

    /// Requires the worker to report exactly this engine-extension fingerprint.
    ///
    /// The worker announces its fingerprint in the handshake
    /// (`WorkerReady::extension_fingerprint`), and the host compares it byte for byte with
    /// this value before the worker serves a request. A worker whose
    /// fingerprint differs is stopped and reaped, and the spawn fails with
    /// [`RuntimeError::ExtensionMismatch`]. The string is opaque to the host:
    /// its form belongs to whatever produced it on both sides. The default,
    /// an empty string, requires a worker that links no extensions, which is
    /// what a worker that never sets a fingerprint announces.
    pub fn extension_fingerprint(mut self, fingerprint: impl Into<String>) -> Self {
        self.extension_fingerprint = fingerprint.into();
        self
    }

    /// The engine-extension fingerprint this command requires of its worker.
    ///
    /// Empty when the command requires a worker with no extensions.
    #[must_use]
    pub fn expected_extension_fingerprint(&self) -> &str {
        &self.extension_fingerprint
    }

    #[cfg(all(test, unix))]
    pub(crate) fn with_process_failures(self, try_wait: usize, kill: usize, wait: usize) -> Self {
        self.process_faults
            .try_wait
            .store(try_wait, Ordering::SeqCst);
        self.process_faults.kill.store(kill, Ordering::SeqCst);
        self.process_faults.wait.store(wait, Ordering::SeqCst);
        self
    }

    /// Forks this command's workers from `template`.
    #[cfg(unix)]
    pub(crate) fn fork_from(mut self, template: Arc<WorkerTemplate>) -> Self {
        self.template = Some(template);
        self
    }

    /// Refuses a pinned executable that was replaced since the command pinned
    /// it.
    pub(crate) fn ensure_executable_unchanged(&self) -> Result<(), RuntimeError> {
        #[cfg(target_os = "macos")]
        if let Some(expected) = self.executable_identity {
            use std::os::unix::fs::MetadataExt;
            if !self
                .program
                .metadata()
                .is_ok_and(|metadata| (metadata.dev(), metadata.ino()) == expected)
            {
                return Err(RuntimeError::WorkerExecutableChanged(self.program.clone()));
            }
        }

        Ok(())
    }

    /// Why the process of this command did not start.
    pub(crate) fn not_started(&self, source: std::io::Error) -> RuntimeError {
        RuntimeError::WorkerNotStarted {
            program: self.program.clone(),
            missing_dir: self.current_dir.clone().filter(|dir| !dir.is_dir()),
            source,
        }
    }

    /// The template this command's workers fork from, if any.
    #[cfg(unix)]
    pub(crate) fn template(&self) -> Option<&Arc<WorkerTemplate>> {
        self.template.as_ref()
    }

    /// Reports whether both commands start the same process, so their workers
    /// can fork from one template.
    #[cfg(unix)]
    pub(crate) fn starts_like(&self, other: &Self) -> bool {
        self.program == other.program
            && self.args == other.args
            && self.arg0 == other.arg0
            && self.env == other.env
            && self.current_dir == other.current_dir
    }

    /// The process this command starts, before its standard streams are set.
    #[cfg(unix)]
    pub(crate) fn process(&self) -> Command {
        let mut process = Command::new(&self.program);
        process
            .args(&self.args)
            .env_clear()
            .envs(&self.env)
            .kill_on_drop(true)
            .stderr(Stdio::inherit());

        if let Some(arg0) = &self.arg0 {
            process.arg0(arg0);
        }

        if let Some(current_dir) = self.current_dir.as_ref() {
            process.current_dir(current_dir);
        }

        process
    }

    #[cfg(all(test, unix))]
    pub(crate) fn with_process_fault_control(mut self, control: &ProcessFaultControl) -> Self {
        self.process_faults = control.0.clone();
        self
    }
}

pub(super) fn insert_environment(
    environment: &mut BTreeMap<OsString, OsString>,
    name: OsString,
    value: OsString,
) {
    #[cfg(windows)]
    if let Some(existing) = environment
        .keys()
        .find(|existing| windows_environment_names_equal(existing, &name))
        .cloned()
    {
        environment.remove(&existing);
    }

    environment.insert(name, value);
}

#[cfg(windows)]
fn windows_environment_names_equal(left: &OsString, right: &OsString) -> bool {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Globalization::{
        CSTR_EQUAL, CSTR_GREATER_THAN, CSTR_LESS_THAN, CompareStringOrdinal,
    };

    let left = left.encode_wide().collect::<Vec<_>>();
    let right = right.encode_wide().collect::<Vec<_>>();

    let (Ok(left_len), Ok(right_len)) = (i32::try_from(left.len()), i32::try_from(right.len()))
    else {
        return left == right;
    };

    // SAFETY: both pointers remain valid for the checked slice lengths, and
    // CompareStringOrdinal does not retain either pointer.
    let result =
        unsafe { CompareStringOrdinal(left.as_ptr(), left_len, right.as_ptr(), right_len, 1) };

    match result {
        CSTR_EQUAL => true,
        CSTR_LESS_THAN | CSTR_GREATER_THAN => false,
        _ => panic!(
            "comparing Windows environment names failed: {}",
            std::io::Error::last_os_error()
        ),
    }
}

#[cfg(all(test, windows))]
mod windows_environment_tests {
    use std::os::windows::ffi::OsStringExt;

    use super::*;

    #[test]
    fn a_worker_keeps_the_system_root_and_nothing_else_of_the_host() {
        let command = WorkerCommand::new(PathBuf::from(r"C:\true.exe")).expect("command");

        let system_root = std::env::var_os("SystemRoot").expect("SystemRoot");
        assert_eq!(
            command.environment().iter().collect::<Vec<_>>(),
            [(&OsString::from("SystemRoot"), &system_root)]
        );
    }

    #[test]
    fn worker_environment_uses_windows_native_name_comparison() {
        let first_surrogate = OsString::from_wide(&[0xd800, b'a' as u16]);
        let later_surrogate = OsString::from_wide(&[0xd800, b'A' as u16]);
        let command = WorkerCommand::new(PathBuf::from(r"C:\true.exe"))
            .expect("command")
            .replace_envs([("Päth", "first")])
            .env("PÄTH", "second")
            .env(first_surrogate, "first")
            .env(later_surrogate.clone(), "second");

        assert_eq!(command.environment().len(), 2);
        assert_eq!(
            command.environment().get(&later_surrogate),
            Some(&OsString::from("second"))
        );
    }
}

impl std::fmt::Debug for WorkerCommand {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("WorkerCommand")
            .field("program", &self.program)
            .field("args", &self.args)
            .field("env_keys", &self.env.keys().collect::<Vec<_>>())
            .field("current_dir", &self.current_dir)
            .field("runtime", &self.runtime)
            .finish()
    }
}
