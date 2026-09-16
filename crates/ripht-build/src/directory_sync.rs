use std::fs::{File, OpenOptions};
use std::io;
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

pub(crate) fn open_syncable_directory(path: &Path) -> io::Result<File> {
    #[cfg(unix)]
    {
        OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(path)
    }

    #[cfg(not(unix))]
    {
        File::open(path)
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::symlink;
    use std::sync::mpsc;
    use std::time::Duration;

    use tempfile::tempdir;

    use super::*;

    #[test]
    fn open_directory_rejects_a_symlink() {
        let root = tempdir().unwrap();
        let directory = root.path().join("directory");
        std::fs::create_dir(&directory).unwrap();
        let alias = root.path().join("alias");
        symlink(&directory, &alias).unwrap();

        assert!(open_syncable_directory(&alias).is_err());
    }

    #[test]
    fn open_directory_rejects_a_fifo_without_blocking() {
        let root = tempdir().unwrap();
        let fifo = root.path().join("fifo");
        let fifo_name = CString::new(fifo.as_os_str().as_bytes()).unwrap();
        // SAFETY: `fifo_name` is a live, NUL-terminated path and the mode is valid.
        let created = unsafe { libc::mkfifo(fifo_name.as_ptr(), 0o600) };
        assert_eq!(created, 0);

        let (sender, receiver) = mpsc::channel();
        let thread =
            std::thread::spawn(move || sender.send(open_syncable_directory(&fifo)).unwrap());
        let result = receiver
            .recv_timeout(Duration::from_secs(1))
            .expect("a directory-only open must not block on a FIFO");

        assert!(result.is_err());
        thread.join().unwrap();
    }
}
