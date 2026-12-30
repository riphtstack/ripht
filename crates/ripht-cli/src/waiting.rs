//! Tells the user that a command waits for another `ripht` that changes PHP builds.

use std::fs::{File, TryLockError};
use std::io::{self, Write};
use std::path::Path;
use std::sync::Once;

/// The file in a build store that a command locks to change its builds.
pub(crate) const STORE_LOCK: &str = ".publication.lock";

/// Says so when another command is changing the builds in `store`. Call it right
/// before a change, which waits for that command.
pub(crate) fn announce_store_wait(store: &Path) {
    if let Ok(lock) = File::open(store.join(STORE_LOCK))
        && matches!(lock.try_lock_shared(), Err(TryLockError::WouldBlock))
    {
        announce();
    }
}

/// Locks `file`. When another command holds it, `announces` says whether to tell
/// the user. Windows waits forever for a lock that `file` already holds, so this
/// takes it once.
pub(crate) fn lock(file: &File, announces: bool) -> io::Result<()> {
    match file.try_lock() {
        Ok(()) => Ok(()),
        Err(TryLockError::WouldBlock) => {
            if announces {
                announce();
            }
            file.lock()
        }
        Err(TryLockError::Error(error)) => Err(error),
    }
}

fn announce() {
    /// Whether the line is written: once, however often this command waits.
    /// It mirrors the process's one stderr.
    static ANNOUNCED: Once = Once::new();

    ANNOUNCED.call_once(|| {
        let _ = writeln!(
            io::stderr().lock(),
            "Waiting for another Ripht command to finish changing your PHP builds..."
        );
    });
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;
    use std::thread;
    use std::time::Duration;

    use super::lock;

    #[test]
    fn a_free_lock_is_taken_without_waiting() {
        let (taken, waiting) = mpsc::channel();
        thread::spawn(move || {
            let file = tempfile::tempfile().unwrap();
            taken.send(lock(&file, true).is_ok()).unwrap();
        });

        assert_eq!(waiting.recv_timeout(Duration::from_secs(10)), Ok(true));
    }
}
