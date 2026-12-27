//! Atomic file replacement helpers with Windows sharing-violation retries and
//! Unix parent-directory fsync.

use std::fs::File;
use std::io;
use std::path::Path;

use tempfile::NamedTempFile;

/// Moves `stage` over `target`.
#[cfg(unix)]
pub(crate) fn persist(stage: NamedTempFile, target: &Path) -> io::Result<()> {
    stage.persist(target)?;
    Ok(())
}

/// Moves `stage` over `target`. Windows refuses the move while another program,
/// such as a virus scanner or the indexer, holds `target` open, so it is tried
/// again for up to two seconds.
#[cfg(windows)]
pub(crate) fn persist(mut stage: NamedTempFile, target: &Path) -> io::Result<()> {
    for _ in 0..20 {
        match stage.persist(target) {
            Ok(_) => return Ok(()),
            Err(error) if is_held_open(&error.error) => {
                stage = error.file;
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            Err(error) => return Err(error.error),
        }
    }
    stage.persist(target)?;
    Ok(())
}

/// Whether Windows refused a file operation because another handle holds the file:
/// `ERROR_ACCESS_DENIED` or `ERROR_SHARING_VIOLATION`.
#[cfg(windows)]
pub(crate) fn is_held_open(error: &io::Error) -> bool {
    matches!(error.raw_os_error(), Some(5 | 32))
}

/// Makes a rename inside the directory `lock` holds survive a crash. On Unix the
/// lock is the directory itself; Windows has no directory sync.
pub(crate) fn sync_directory(lock: &File) -> io::Result<()> {
    #[cfg(unix)]
    lock.sync_all()?;
    #[cfg(windows)]
    let _ = lock;
    Ok(())
}
