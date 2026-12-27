//! Unpacking the application an executable carries.

use std::env;
use std::fmt;
use std::path::PathBuf;

use ripht_build::{
    ApplicationBundleError, ApplicationBundleId, ApplicationCache, ApplicationManifest,
    ExtractionDisposition,
};

use super::LIMITS;
use crate::App;

/// Reads the application that `ripht::build::embed_app` put in this executable.
///
/// Expands to an [`EmbeddedApp`](crate::app::EmbeddedApp) for
/// [`App::embedded`](crate::App::embedded). The package's `build.rs` must call
/// `ripht::build::embed_app`.
#[macro_export]
macro_rules! include_app {
    () => {
        $crate::app::EmbeddedApp::new(
            ::core::include_bytes!(::core::concat!(
                ::core::env!("OUT_DIR"),
                "/ripht-app.bundle"
            )),
            ::core::include_str!(::core::concat!(::core::env!("OUT_DIR"), "/ripht-app.id")),
        )
    };
}

/// An application carried inside the executable, made by
/// [`include_app!`](crate::include_app).
#[derive(Clone)]
pub struct EmbeddedApp {
    archive: &'static [u8],
    id: &'static str,
    cache_dir: Option<PathBuf>,
    verify_on_start: bool,
}

impl EmbeddedApp {
    #[doc(hidden)]
    pub const fn new(archive: &'static [u8], id: &'static str) -> Self {
        Self {
            archive,
            id,
            cache_dir: None,
            verify_on_start: false,
        }
    }

    /// Unpacks the application under `path` instead of the user's cache.
    ///
    /// The directory is created when it is missing. It must belong to the
    /// current user and be writable by nobody else. An application that uses
    /// `App::children` sets an absolute path here: each child runs `main` again
    /// from another directory, with the application's environment variables only.
    #[must_use]
    pub fn cache_dir(mut self, path: impl Into<PathBuf>) -> Self {
        self.cache_dir = Some(path.into());
        self
    }

    /// Reads every unpacked file on each start and refuses to run when one
    /// changed since it was unpacked.
    ///
    /// Off by default, since the check grows with the application's size and
    /// runs in every PHP worker.
    #[must_use]
    pub fn verify_on_start(mut self, verify: bool) -> Self {
        self.verify_on_start = verify;
        self
    }

    /// The directory holding the application's files, unpacked on first use.
    fn unpack(self) -> Result<PathBuf, EmbeddedAppError> {
        let id = ApplicationBundleId::parse(self.id).expect("`embed_app` writes a valid identity");
        let cache = open_cache(self.cache_dir)?;
        let unpacked = cache.extract_expecting(&id, self.archive)?;
        let root = unpacked.root().to_owned();

        if self.verify_on_start && unpacked.disposition() == ExtractionDisposition::Reused {
            ApplicationManifest::from_archive(self.archive)
                .and_then(|manifest| cache.verify(&id, &manifest))
                .map_err(|source| EmbeddedAppError::Verify {
                    path: root.clone(),
                    source,
                })?;
        }

        Ok(root)
    }
}

impl fmt::Debug for EmbeddedApp {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("EmbeddedApp")
            .field("id", &self.id)
            .field("cache_dir", &self.cache_dir)
            .field("verify_on_start", &self.verify_on_start)
            .finish_non_exhaustive()
    }
}

/// An embedded application's files could not be used.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum EmbeddedAppError {
    /// The files could not be unpacked, or the directory they belong in is
    /// refused.
    #[error("cannot unpack the embedded application: {0}")]
    Unpack(#[from] ApplicationBundleError),
    /// The files unpacked earlier failed the check
    /// [`EmbeddedApp::verify_on_start`] asks for.
    #[error(
        "cannot verify the application files in {path}: {source}; delete that directory to unpack them again"
    )]
    Verify {
        /// The directory holding the files.
        path: PathBuf,
        /// What the check found.
        source: ApplicationBundleError,
    },
}

impl App {
    /// Opens the application carried inside this executable.
    ///
    /// ```ignore
    /// use ripht::App;
    ///
    /// fn main() -> ripht::Result<()> {
    ///     let app = App::embedded(ripht::include_app!())?;
    ///     app.serve("0.0.0.0:8080").workers(4).run()
    /// }
    /// ```
    ///
    /// The first start unpacks the files into a directory named by their
    /// content, and later starts use it as it is. PHP runs from those files, so
    /// `__DIR__`, `realpath()` and Composer's autoloader work as they do in a
    /// checkout. A new release unpacks into its own directory; the old one
    /// stays until someone deletes it.
    ///
    /// The directory is under `$XDG_CACHE_HOME/ripht/apps` when that variable
    /// is set, else `~/Library/Caches/ripht/apps` on macOS and
    /// `~/.cache/ripht/apps` on Linux. When that is not writable, or another
    /// user could change it, the files go under the system's temporary
    /// directory. [`EmbeddedApp::cache_dir`] picks another place.
    ///
    /// Every process that runs the same release shares the files, so an
    /// application writes its logs, uploads and caches somewhere else. The files
    /// never change, so `opcache.validate_timestamps=0` is safe.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Embedded`](crate::Error::Embedded) when the files can't
    /// be unpacked or fail [`EmbeddedApp::verify_on_start`], and always on
    /// Windows, where embedded applications are not supported. Returns
    /// [`Error::Discovery`](crate::Error::Discovery) when the files are not a
    /// Composer project.
    pub fn embedded(app: EmbeddedApp) -> crate::Result<Self> {
        Ok(Self::discover(app.unpack()?)?)
    }
}

fn open_cache(chosen: Option<PathBuf>) -> Result<ApplicationCache, ApplicationBundleError> {
    if let Some(path) = chosen {
        return ApplicationCache::open(path, LIMITS);
    }

    let xdg_cache = env::var_os("XDG_CACHE_HOME").map(PathBuf::from);

    match user_cache(xdg_cache, env::home_dir()) {
        Some(path) => ApplicationCache::open_with_fallback(path, temporary_cache(), LIMITS),
        None => ApplicationCache::open(temporary_cache(), LIMITS),
    }
}

fn user_cache(xdg_cache: Option<PathBuf>, home: Option<PathBuf>) -> Option<PathBuf> {
    let home_cache = if cfg!(target_os = "macos") {
        "Library/Caches"
    } else {
        ".cache"
    };

    xdg_cache
        .filter(|path| path.is_absolute())
        .or_else(|| Some(home.filter(|path| path.is_absolute())?.join(home_cache)))
        .map(|cache| cache.join("ripht/apps"))
}

/// Users share the temporary directory on Linux, so each one has a name in it.
#[cfg(unix)]
fn temporary_cache() -> PathBuf {
    // SAFETY: `geteuid` takes no arguments, reads no caller memory, and cannot
    // fail.
    let user = unsafe { libc::geteuid() };

    env::temp_dir().join(format!("ripht-apps-{user}"))
}

#[cfg(windows)]
fn temporary_cache() -> PathBuf {
    env::temp_dir().join("ripht-apps")
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn the_user_cache_prefers_an_absolute_xdg_directory() {
        let home_cache = if cfg!(target_os = "macos") {
            "/home/ana/Library/Caches/ripht/apps"
        } else {
            "/home/ana/.cache/ripht/apps"
        };

        for (xdg_cache, home, expected) in [
            (Some("/xdg"), Some("/home/ana"), Some("/xdg/ripht/apps")),
            (Some("xdg"), Some("/home/ana"), Some(home_cache)),
            (Some(""), Some("/home/ana"), Some(home_cache)),
            (None, Some("/home/ana"), Some(home_cache)),
            (None, Some(""), None),
            (None, None, None),
        ] {
            assert_eq!(
                user_cache(xdg_cache.map(PathBuf::from), home.map(PathBuf::from)),
                expected.map(PathBuf::from),
                "{xdg_cache:?} {home:?}"
            );
        }
    }
}
