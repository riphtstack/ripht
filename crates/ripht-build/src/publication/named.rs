//! Managing named PHP builds (`names.toml`) and the default selection
//! (`selection.toml`).
//!
//! A writer holds the store's publication lock. It writes to a temporary file,
//! calls `sync_all`, and atomically renames it into place, so a reader sees
//! either the previous record or the new one and needs no lock. A lookup reads
//! its record again once it holds the lease, and starts over when the record
//! names another build by then.

#[cfg_attr(
    windows,
    allow(unused_imports, reason = "only the Unix removal lock uses `fs`")
)]
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::Path;

use cap_fs_ext::{FollowSymlinks, MetadataExt as _, OpenOptionsFollowExt};
#[cfg(unix)]
use cap_std::fs::OpenOptionsExt as _;
use cap_std::fs::{Dir, OpenOptions};
use ripht_runtime_manifest::{
    BuildNames as Names, NAMES_FILE, PhpRelease, RECORD_BYTE_LIMIT, SELECTION_FILE,
    format_build_names, format_build_selection, parse_build_names, parse_build_selection,
    php_version, resolve_build_name,
};
use toml_edit::DocumentMut;

use super::lease::{self, is_not_found};
use super::reader::{classify_generation, open_optional_child, open_root};
use super::store::{BuildLease, BuildName, BuildSelection, BuildState, BuildStoreError};
use super::{
    BuildId, BuildPublicationStoreError, BuildPublisher, GENERATIONS_DIRECTORY, LockWait,
    PublicationLock, io_error, open_child_directory, sync_cap_directory, unsafe_path,
    verify_new_file,
};
#[cfg(unix)]
use crate::directory_sync;
#[cfg(windows)]
use crate::windows_file;

pub(super) fn list<E>(root: &Path) -> Result<Names, BuildStoreError<E>> {
    let Some(directory) = open_root(root)? else {
        return Ok(Names::new());
    };
    Ok(read_names(root, &directory)?)
}

pub(super) fn default_build<E>(root: &Path) -> Result<Option<BuildSelection>, BuildStoreError<E>> {
    let Some(directory) = open_root(root)? else {
        return Ok(None);
    };
    Ok(read_selection(root, &directory)?)
}

pub(super) fn read_names(
    root: &Path,
    directory: &Dir,
) -> Result<Names, BuildPublicationStoreError> {
    let Some(doc) = read_record(root, directory, NAMES_FILE)? else {
        return Ok(Names::new());
    };
    parse_build_names(&doc).map_err(|error| invalid_record(&root.join(NAMES_FILE), error))
}

pub(super) fn read_selection(
    root: &Path,
    directory: &Dir,
) -> Result<Option<BuildSelection>, BuildPublicationStoreError> {
    let Some(doc) = read_record(root, directory, SELECTION_FILE)? else {
        return Ok(None);
    };
    parse_build_selection(&doc)
        .map(Some)
        .map_err(|error| invalid_record(&root.join(SELECTION_FILE), error))
}

pub(super) fn register<E>(
    root: &Path,
    name: &BuildName,
    id: &BuildId,
) -> Result<(), BuildStoreError<E>> {
    ensure_concrete_name(name)?;
    let Some(writer) = RecordWriter::open(root)? else {
        return Err(BuildStoreError::BuildMissing {
            build_id: id.clone(),
        });
    };
    let mut names = read_names(root, &writer.directory)?;
    if let Some(existing) = names.get(name)
        && existing != id
    {
        return Err(BuildStoreError::BuildNameTaken { name: name.clone() });
    }
    ensure_ready(root, &writer.directory, id)?;
    let prefix = root
        .join(GENERATIONS_DIRECTORY)
        .join(id.as_str())
        .join("prefix");
    ensure_name_matches_version(name, &prefix)?;
    if names.get(name) == Some(id) {
        return Ok(());
    }
    names.insert(name.clone(), id.clone());
    writer.write_names(&names)?;
    Ok(())
}

pub(super) fn replace<E>(
    root: &Path,
    name: &BuildName,
    expected: &BuildId,
    replacement: &BuildId,
) -> Result<bool, BuildStoreError<E>> {
    ensure_concrete_name(name)?;
    let Some(writer) = RecordWriter::open(root)? else {
        return Err(build_not_found(name));
    };
    let mut names = read_names(root, &writer.directory)?;
    match names.get(name) {
        Some(id) if id == expected => {}
        Some(_) => return Err(BuildStoreError::BuildChanged { name: name.clone() }),
        None => return Err(build_not_found(name)),
    }
    ensure_ready(root, &writer.directory, replacement)?;
    let prefix = root
        .join(GENERATIONS_DIRECTORY)
        .join(replacement.as_str())
        .join("prefix");
    ensure_name_matches_version(name, &prefix)?;
    let selected =
        read_selection(root, &writer.directory)?.filter(|selection| &selection.name == name);
    let follows = match selected.as_ref().map(|selection| &selection.build_id) {
        Some(build) if build == replacement => true,
        Some(build) if build == expected => {
            // The default can read the replacement before the name is published.
            let selection = BuildSelection {
                name: name.clone(),
                build_id: replacement.clone(),
            };
            writer.replace(SELECTION_FILE, &format_build_selection(&selection), || {
                Ok(())
            })?;
            true
        }
        _ => false,
    };
    names.insert(name.clone(), replacement.clone());
    writer.write_names(&names)?;
    Ok(follows)
}

pub(super) fn ensure_concrete_name<E>(name: &BuildName) -> Result<(), BuildStoreError<E>> {
    if PhpRelease::parse(&format!("{name}.0")).is_some() {
        return Err(BuildStoreError::BuildNameReserved { name: name.clone() });
    }
    Ok(())
}

pub(super) fn ensure_name_matches_version<E>(
    name: &BuildName,
    prefix: &Path,
) -> Result<(), BuildStoreError<E>> {
    if PhpRelease::parse(name.as_str()).is_some() {
        let version = php_version(prefix);
        if version.as_deref() != Some(name.as_str()) {
            return Err(BuildStoreError::BuildNameVersionMismatch {
                name: name.clone(),
                version,
            });
        }
    }
    Ok(())
}

pub(super) fn write_under_publisher<V>(
    publisher: &BuildPublisher<V>,
    names: &Names,
) -> Result<(), BuildPublicationStoreError> {
    replace_record(
        &publisher.root,
        &publisher.directory,
        &publisher.lock,
        NAMES_FILE,
        &format_build_names(names),
        || Ok(()),
    )
}

pub(super) fn remove<E>(root: &Path, name: &BuildName) -> Result<BuildId, BuildStoreError<E>> {
    let Some(writer) = RecordWriter::open(root)? else {
        return Err(build_not_found(name));
    };
    let mut names = read_names(root, &writer.directory)?;
    let id = names.remove(name).ok_or_else(|| build_not_found(name))?;
    if read_selection(root, &writer.directory)?.is_some_and(|selection| &selection.name == name) {
        return Err(BuildStoreError::BuildIsDefault { name: name.clone() });
    }

    let _generation_lock = lock_for_removal(root, &writer.directory, &id)?;
    writer.write_names(&names)?;
    Ok(id)
}

pub(super) fn select<E>(
    root: &Path,
    name: &BuildName,
    expected: &BuildId,
    if_unset: bool,
) -> Result<(BuildSelection, bool), BuildStoreError<E>> {
    let Some(writer) = RecordWriter::open(root)? else {
        return Err(build_not_found(name));
    };
    let current = match read_selection(root, &writer.directory) {
        Ok(current) => current,
        Err(error) if if_unset => return Err(error.into()),
        Err(_) => None,
    };
    if if_unset && let Some(selection) = current {
        return Ok((selection, false));
    }
    let names = read_names(root, &writer.directory)?;
    let (concrete, id) = resolve_build_name(&names, name).ok_or_else(|| build_not_found(name))?;
    if id != expected {
        return Err(BuildStoreError::BuildChanged { name: name.clone() });
    }
    ensure_ready(root, &writer.directory, id)?;

    let selection = BuildSelection {
        name: concrete.clone(),
        build_id: id.clone(),
    };
    if current.as_ref() == Some(&selection) {
        return Ok((selection, false));
    }
    writer.replace(SELECTION_FILE, &format_build_selection(&selection), || {
        Ok(())
    })?;
    Ok((selection, true))
}

pub(super) fn acquire<E>(
    root: &Path,
    name: &BuildName,
    check: lease::LeaseCheck,
) -> Result<BuildLease, BuildStoreError<E>> {
    let Some(directory) = open_root(root)? else {
        return Err(build_not_found(name));
    };

    lease::acquire_from(
        root,
        &directory,
        |directory, root| {
            let names = read_names(root, directory)?;
            let (_, id) = resolve_build_name(&names, name).ok_or_else(|| build_not_found(name))?;
            Ok(id.clone())
        },
        check,
        &mut |_| {},
    )
}

pub(super) fn acquire_default<E>(
    root: &Path,
    check: lease::LeaseCheck,
) -> Result<Option<BuildLease>, BuildStoreError<E>> {
    let Some(directory) = open_root(root)? else {
        return Ok(None);
    };

    let lease = lease::acquire_from(
        root,
        &directory,
        |directory, root| {
            read_selection(root, directory)?
                .map(|selection| selection.build_id)
                .ok_or(BuildStoreError::NoCurrentBuild)
        },
        check,
        &mut |_| {},
    );
    match lease {
        Err(BuildStoreError::NoCurrentBuild) => Ok(None),
        lease => lease.map(Some),
    }
}

fn build_not_found<E>(name: &BuildName) -> BuildStoreError<E> {
    BuildStoreError::BuildNotFound { name: name.clone() }
}

fn ensure_ready<E>(root: &Path, directory: &Dir, id: &BuildId) -> Result<(), BuildStoreError<E>> {
    let generations_path = root.join(GENERATIONS_DIRECTORY);
    let Some(generations) =
        open_optional_child(directory, GENERATIONS_DIRECTORY, &generations_path)?
    else {
        return Err(BuildStoreError::BuildMissing {
            build_id: id.clone(),
        });
    };
    match classify_generation(
        &generations,
        id.as_str().as_ref(),
        &generations_path.join(id.as_str()),
    )? {
        Some(BuildState::Ready) => Ok(()),
        Some(state) => Err(BuildStoreError::BuildNotReady {
            build_id: id.clone(),
            state,
        }),
        None => Err(BuildStoreError::BuildMissing {
            build_id: id.clone(),
        }),
    }
}

#[cfg(unix)]
fn lock_for_removal<E>(
    root: &Path,
    directory: &Dir,
    id: &BuildId,
) -> Result<Option<File>, BuildStoreError<E>> {
    let generations_path = root.join(GENERATIONS_DIRECTORY);
    let Some(generations) =
        open_optional_child(directory, GENERATIONS_DIRECTORY, &generations_path)?
    else {
        return Ok(None);
    };
    let path = generations_path.join(id.as_str());
    let generation = match open_child_directory(&generations, id.as_str().as_ref(), &path) {
        Ok(generation) => generation,
        Err(error) if is_not_found(&error) => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let lock = directory_sync::readable_directory(&generation)
        .map_err(|source| io_error("open generation directory", &path, source))?;
    lease::ensure_local_filesystem(&lock, &path)?;
    match lock.try_lock() {
        Ok(()) => Ok(Some(lock)),
        Err(fs::TryLockError::WouldBlock) => Err(BuildStoreError::LeaseContended),
        Err(fs::TryLockError::Error(source)) => {
            Err(io_error("lock generation directory", &path, source).into())
        }
    }
}

/// Holds `generations/<id>` for deletion, which Windows refuses while a lease
/// or another program holds the directory.
#[cfg(windows)]
fn lock_for_removal<E>(
    root: &Path,
    directory: &Dir,
    id: &BuildId,
) -> Result<Option<File>, BuildStoreError<E>> {
    let generations_path = root.join(GENERATIONS_DIRECTORY);
    let Some(generations) =
        open_optional_child(directory, GENERATIONS_DIRECTORY, &generations_path)?
    else {
        return Ok(None);
    };
    let name = std::ffi::OsStr::new(id.as_str());
    let path = generations_path.join(id.as_str());
    match open_child_directory(&generations, name, &path) {
        Ok(_) => {}
        Err(error) if is_not_found(&error) => return Ok(None),
        Err(error) => return Err(error.into()),
    }
    match lease::lock_exclusive(&generations, name, &path)? {
        lease::ExclusiveLock::Held(lock) => {
            lease::ensure_local_filesystem(&lock, &path)?;
            Ok(Some(lock))
        }
        lease::ExclusiveLock::InUse => Err(BuildStoreError::LeaseContended),
        lease::ExclusiveLock::Vanished => Ok(None),
    }
}

fn read_record(
    root: &Path,
    directory: &Dir,
    name: &str,
) -> Result<Option<DocumentMut>, BuildPublicationStoreError> {
    let path = root.join(name);
    let file = match open_record(directory, name, &path) {
        Ok(file) => file,
        Err(error) if is_not_found(&error) => return Ok(None),
        Err(error) => return Err(error),
    };
    let mut contents = String::new();

    file.take(RECORD_BYTE_LIMIT + 1)
        .read_to_string(&mut contents)
        .map_err(|source| io_error("read build record", &path, source))?;
    if contents.len() as u64 > RECORD_BYTE_LIMIT {
        return Err(invalid_record(&path, "build record exceeds the size limit"));
    }

    let doc = contents
        .parse()
        .map_err(|error| invalid_record(&path, error))?;
    Ok(Some(doc))
}

/// Opens a record that a writer may replace at any moment.
///
/// The checks are on the opened file alone: a replacement takes its name and
/// leaves it with no link.
fn open_record(
    directory: &Dir,
    name: &str,
    path: &Path,
) -> Result<File, BuildPublicationStoreError> {
    let mut options = OpenOptions::new();
    options.read(true).follow(FollowSymlinks::No);
    #[cfg(unix)]
    options.custom_flags(libc::O_NONBLOCK);

    #[cfg(unix)]
    let opened = directory.open_with(name, &options);
    #[cfg(windows)]
    let opened = windows_file::retry_while_held(|| directory.open_with(name, &options));

    let file = opened.map_err(|source| io_error("open build record", path, source))?;
    let metadata = file
        .metadata()
        .map_err(|source| io_error("inspect build record", path, source))?;
    if !metadata.is_file() || metadata.nlink() > 1 {
        return Err(unsafe_path(
            path,
            "build record must be one non-symlink regular file",
        ));
    }

    Ok(file.into_std())
}

fn invalid_record(path: &Path, reason: impl ToString) -> BuildPublicationStoreError {
    io_error(
        "parse build record",
        path,
        io::Error::new(io::ErrorKind::InvalidData, reason.to_string()),
    )
}

struct RecordWriter<'a> {
    root: &'a Path,
    directory: Dir,
    lock: PublicationLock,
}

impl<'a> RecordWriter<'a> {
    fn open(root: &'a Path) -> Result<Option<Self>, BuildPublicationStoreError> {
        let Some(directory) = open_root(root)? else {
            return Ok(None);
        };
        let lock = PublicationLock::acquire(root, &directory, LockWait::UntilFree)?;

        Ok(Some(Self {
            root,
            directory,
            lock,
        }))
    }

    fn write_names(&self, names: &Names) -> Result<(), BuildPublicationStoreError> {
        self.replace(NAMES_FILE, &format_build_names(names), || Ok(()))
    }

    fn replace(
        &self,
        name: &str,
        contents: &str,
        before_rename: impl FnOnce() -> io::Result<()>,
    ) -> Result<(), BuildPublicationStoreError> {
        replace_record(
            self.root,
            &self.directory,
            &self.lock,
            name,
            contents,
            before_rename,
        )
    }
}

fn replace_record(
    root: &Path,
    directory: &Dir,
    lock: &PublicationLock,
    name: &str,
    contents: &str,
    before_rename: impl FnOnce() -> io::Result<()>,
) -> Result<(), BuildPublicationStoreError> {
    let path = root.join(name);
    if contents.len() as u64 > RECORD_BYTE_LIMIT {
        return Err(invalid_record(&path, "build record exceeds the size limit"));
    }

    // A killed writer can leave this file without publishing the record.
    let stage = format!(".{name}.tmp");
    let staging_path = root.join(&stage);
    match directory.remove_file(&stage) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(source) => {
            return Err(io_error(
                "discard staged build record",
                &staging_path,
                source,
            ));
        }
    }

    let mut options = OpenOptions::new();
    options
        .write(true)
        .create_new(true)
        .follow(FollowSymlinks::No);
    let mut file = directory
        .open_with(&stage, &options)
        .map(cap_std::fs::File::into_std)
        .map_err(|source| io_error("stage build record", &staging_path, source))?;
    file.write_all(contents.as_bytes())
        .map_err(|source| io_error("write build record", &staging_path, source))?;
    file.sync_all()
        .map_err(|source| io_error("sync build record", &staging_path, source))?;
    before_rename()
        .map_err(|source| io_error("finish staged build record", &staging_path, source))?;

    verify_new_file(
        directory,
        stage.as_ref(),
        &staging_path,
        &file,
        "staged build record",
    )?;
    lock.verify(root, directory)?;

    let rename = || directory.rename(&stage, directory, name);
    #[cfg(unix)]
    let renamed = rename();
    // Another program, such as a virus scanner, can hold either file.
    #[cfg(windows)]
    let renamed = windows_file::retry_while_held(rename);
    renamed.map_err(|source| io_error("replace build record", &path, source))?;

    sync_cap_directory(directory, root)
}

#[cfg(unix)]
#[cfg(test)]
mod tests {
    use std::io::{BufRead, BufReader};
    use std::os::unix::process::ExitStatusExt;
    use std::path::PathBuf;
    use std::process::{Command, Stdio};
    use std::sync::mpsc;
    use std::thread;
    use std::time::Duration;

    use super::*;

    const WRITER_ROOT: &str = "RIPHT_TEST_SELECTION_WRITER_ROOT";
    const WRITER_READY: &str = "selection fsynced";

    fn record(name: &str, id: char) -> String {
        let generation = id.to_string().repeat(64);
        format!("name = \"{name}\"\ngeneration = \"{generation}\"\n")
    }

    #[test]
    fn a_record_that_links_to_another_file_is_refused() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("builds");
        let elsewhere = temp.path().join("elsewhere.toml");
        let selection = root.join(SELECTION_FILE);
        fs::create_dir(&root).unwrap();
        fs::write(&elsewhere, record("stable", 'a')).unwrap();

        std::os::unix::fs::symlink(&elsewhere, &selection).unwrap();
        default_build::<io::Error>(&root).unwrap_err();

        fs::remove_file(&selection).unwrap();
        fs::hard_link(&elsewhere, &selection).unwrap();
        default_build::<io::Error>(&root).unwrap_err();
    }

    #[test]
    fn a_writer_killed_before_rename_leaves_the_previous_default_readable() {
        if let Some(root) = std::env::var_os(WRITER_ROOT) {
            let root = PathBuf::from(root);
            let writer = RecordWriter::open(&root).unwrap().unwrap();
            let result = writer.replace(SELECTION_FILE, &record("next", 'b'), || {
                writeln!(io::stdout(), "{WRITER_READY}")?;
                io::stdout().flush()?;
                io::stdin().read_line(&mut String::new())?;
                Err(io::Error::other(
                    "selection writer's test parent closed stdin",
                ))
            });
            assert!(result.is_err());
            return;
        }

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let previous = record("stable", 'a');
        let writer = RecordWriter::open(root).unwrap().unwrap();
        writer
            .replace(SELECTION_FILE, &previous, || Ok(()))
            .unwrap();
        drop(writer);

        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "publication::named::tests::a_writer_killed_before_rename_leaves_the_previous_default_readable",
                "--nocapture",
            ])
            .env(WRITER_ROOT, root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let stdout = child.stdout.take().unwrap();
        let (ready_tx, ready_rx) = mpsc::channel();
        let reader = thread::spawn(move || {
            let ready = BufReader::new(stdout)
                .lines()
                .map_while(Result::ok)
                .any(|line| line == WRITER_READY);
            let _ = ready_tx.send(ready);
        });

        let ready = ready_rx.recv_timeout(Duration::from_secs(10));
        let killed = child.kill();
        let status = child.wait().unwrap();
        reader.join().unwrap();
        assert_eq!(ready, Ok(true));
        killed.unwrap();
        assert_eq!(status.signal(), Some(libc::SIGKILL));

        let stage = root.join(".selection.toml.tmp");
        assert_eq!(fs::read_to_string(stage).unwrap(), record("next", 'b'));
        assert_eq!(
            fs::read_to_string(root.join(SELECTION_FILE)).unwrap(),
            previous
        );
        let selection = default_build::<io::Error>(root).unwrap().unwrap();
        assert_eq!(selection.name.as_str(), "stable");

        let writer = RecordWriter::open(root).unwrap().unwrap();
        writer
            .replace(SELECTION_FILE, &record("next", 'b'), || Ok(()))
            .unwrap();
        drop(writer);
        let selection = default_build::<io::Error>(root).unwrap().unwrap();
        assert_eq!(selection.name.as_str(), "next");
    }
}
