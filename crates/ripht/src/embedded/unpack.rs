//! Unpacking the application an executable carries.

use std::env;
use std::error::Error;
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
/// `ripht::build::embed_app` or `ripht::build::AppEmbedder`.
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
    /// Set it for a server, to a directory that nothing else cleans up. The
    /// directory is created when it is missing. It must belong to the current
    /// user and be writable by nobody else. Once it holds the application, a
    /// start needs no write access to it.
    #[must_use]
    pub fn cache_dir(mut self, path: impl Into<PathBuf>) -> Self {
        self.cache_dir = Some(path.into());
        self
    }

    /// Reads every unpacked file on each start and refuses to run when one
    /// changed since it was unpacked.
    ///
    /// Off by default: the check grows with the application's size, and every
    /// process that runs `main` repeats it, each PHP child included.
    #[must_use]
    pub fn verify_on_start(mut self, verify: bool) -> Self {
        self.verify_on_start = verify;
        self
    }

    /// The application's files, unpacked on first use.
    fn open(self) -> Result<ripht_app::Project, EmbeddedAppError> {
        let id = ApplicationBundleId::parse(self.id).expect("`embed_app` writes a valid identity");
        let manifest = ApplicationManifest::from_archive(self.archive)?;
        let (preferred, fallback) = match parent_cache().or(self.cache_dir) {
            Some(chosen) => (chosen, None),
            None => default_caches(
                env::var_os("XDG_CACHE_HOME").map(PathBuf::from),
                env::home_dir(),
            ),
        };
        let cache = open_cache(&id, preferred, fallback)?;
        let unpacked = cache.extract_expecting(&id, self.archive)?;
        let root = unpacked.root();
        let damaged = |reason: Box<dyn Error + Send + Sync>| EmbeddedAppError::Damaged {
            path: root.to_owned(),
            reason,
        };

        if self.verify_on_start && unpacked.disposition() == ExtractionDisposition::Reused {
            cache
                .ensure_valid(&id, &manifest)
                .map_err(|error| damaged(error.into()))?;
        }

        let entrypoint = manifest.entrypoint();
        if !root.join(entrypoint).is_file() {
            return Err(damaged(format!("{entrypoint} is missing").into()));
        }

        ripht_app::Project::at(root).map_err(|error| damaged(error.into()))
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
    #[error(
        "cannot unpack the embedded application: {0}; EmbeddedApp::cache_dir picks another directory"
    )]
    Unpack(ApplicationBundleError),
    /// The files unpacked earlier are incomplete, or failed the check
    /// [`EmbeddedApp::verify_on_start`] asks for.
    #[error(
        "the embedded application's files in {path} are damaged: {reason}; stop the processes that use them, delete that directory and start again to unpack them"
    )]
    Damaged {
        /// The directory holding the files.
        path: PathBuf,
        /// What is wrong with them.
        reason: Box<dyn Error + Send + Sync>,
    },
}

impl From<ApplicationBundleError> for EmbeddedAppError {
    fn from(error: ApplicationBundleError) -> Self {
        Self::Unpack(error)
    }
}

impl App {
    /// Opens the application carried inside this executable, on macOS and Linux.
    ///
    /// ```ignore
    /// use ripht::App;
    ///
    /// fn main() -> ripht::Result<()> {
    ///     let app = App::embedded(ripht::include_app!().cache_dir("/var/lib/hello"))?;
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
    /// directory. The system deletes old files there, and may delete some of the
    /// application's while a server runs, so a server sets
    /// [`EmbeddedApp::cache_dir`].
    ///
    /// Every process that runs the same release shares the files, so an
    /// application writes its logs, uploads and caches somewhere else. The files
    /// never change, so `opcache.validate_timestamps=0` is safe.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Embedded`](crate::Error::Embedded) when the files cannot
    /// be unpacked, and when `composer.json` or the entrypoint is gone from the
    /// files unpacked earlier or they fail [`EmbeddedApp::verify_on_start`].
    pub fn embedded(app: EmbeddedApp) -> crate::Result<Self> {
        let mut embedded = Self::from_project(app.open()?);
        embedded.embedded = true;

        Ok(embedded)
    }
}

/// Where the process that started this PHP child unpacked its application.
#[cfg(all(feature = "serve", feature = "native"))]
fn parent_cache() -> Option<PathBuf> {
    use crate::extension::floor;

    crate::process_env::is_php_child()
        .then(|| env::var_os(floor::CHILD_EMBEDDED_CACHE_ENV))?
        .map(PathBuf::from)
}

#[cfg(not(all(feature = "serve", feature = "native")))]
fn parent_cache() -> Option<PathBuf> {
    None
}

/// Opens `preferred`, or `fallback` when `preferred` is unusable. A cache that
/// already holds the application needs no write access.
fn open_cache(
    id: &ApplicationBundleId,
    preferred: PathBuf,
    fallback: Option<PathBuf>,
) -> Result<ApplicationCache, ApplicationBundleError> {
    if let Some(cache) = ApplicationCache::open_published(&preferred, id, LIMITS)? {
        return Ok(cache);
    }

    match fallback {
        Some(fallback) => ApplicationCache::open_with_fallback(preferred, fallback, LIMITS),
        None => ApplicationCache::open(preferred, LIMITS),
    }
}

/// The current user's cache with its fallback, or the fallback alone when the
/// user has none.
fn default_caches(xdg_cache: Option<PathBuf>, home: Option<PathBuf>) -> (PathBuf, Option<PathBuf>) {
    let home_cache = if cfg!(target_os = "macos") {
        "Library/Caches"
    } else {
        ".cache"
    };
    let user_cache = xdg_cache
        .filter(|path| path.is_absolute())
        .or_else(|| Some(home.filter(|path| path.is_absolute())?.join(home_cache)));

    match user_cache {
        Some(cache) => (cache.join("ripht/apps"), Some(temporary_cache())),
        None => (temporary_cache(), None),
    }
}

/// Users share the temporary directory on Linux, so each one has a name in it.
fn temporary_cache() -> PathBuf {
    // SAFETY: `geteuid` takes no arguments, reads no caller memory, and cannot
    // fail.
    let user = unsafe { libc::geteuid() };

    env::temp_dir().join(format!("ripht-apps-{user}"))
}

#[cfg(test)]
mod tests {
    use std::fs;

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
                default_caches(xdg_cache.map(PathBuf::from), home.map(PathBuf::from)),
                match expected {
                    Some(path) => (path.into(), Some(temporary_cache())),
                    None => (temporary_cache(), None),
                },
                "{xdg_cache:?} {home:?}"
            );
        }
    }

    #[test]
    fn an_unusable_cache_gives_way_to_the_fallback() {
        let scratch = tempfile::tempdir().unwrap();
        let file = scratch.path().join("file");
        fs::write(&file, "").unwrap();
        let id = ApplicationBundleId::parse("a".repeat(64)).unwrap();
        let fallback = scratch.path().join("fallback");

        let cache = open_cache(&id, file.join("apps"), Some(fallback.clone())).unwrap();

        assert_eq!(cache.root(), fallback);
    }
}
