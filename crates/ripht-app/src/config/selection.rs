//! Selecting which PHP build to run from `RIPHT_PHP_BUILD`, `[php] build` in
//! `ripht.toml`, the per-user default, or the built-in PHP.

use std::ffi::OsStr;
use std::path::PathBuf;

use super::{ConfigError, ConfigKey, ConfigSourceSite, RiphtConfig, invalid};

/// Which PHP build will run an application and which layer selected it.
///
/// Produced by [`PhpSelection::resolve`], which checks sources in precedence
/// order:
/// 1. `RIPHT_PHP_BUILD` environment variable ([`PhpSelection::Environment`],
///    or [`PhpSelection::Builtin`] with `explicit: true` when set to
///    `"builtin"`).
/// 2. `[php] build` pinned in `ripht.toml` ([`PhpSelection::Project`]).
/// 3. The user's global default build ([`PhpSelection::GlobalDefault`]).
/// 4. The PHP linked directly into the running binary
///    ([`PhpSelection::Builtin`] with `explicit: false`).
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PhpSelection<T> {
    /// The PHP runtime linked directly into the running executable.
    Builtin {
        /// `true` when `RIPHT_PHP_BUILD=builtin` explicitly asked for it;
        /// `false` when it was chosen as the fallback.
        explicit: bool,
    },
    /// A PHP build selected by the `RIPHT_PHP_BUILD` environment variable.
    Environment(T),
    /// A PHP build pinned under `[php] build` in `ripht.toml`.
    Project {
        /// Path to the `ripht.toml` file that pinned the build.
        file: PathBuf,
        /// The resolved build value returned by `resolve_build`.
        build: T,
    },
    /// The per-user default PHP build returned by `default_build`.
    GlobalDefault(T),
}

impl<T> PhpSelection<T> {
    /// Chooses a PHP build using Ripht's selection precedence:
    /// `RIPHT_PHP_BUILD` > `[php] build` in `config` > `default_build` >
    /// built-in PHP.
    ///
    /// Pass `std::env::var_os("RIPHT_PHP_BUILD").as_deref()` (or an explicit
    /// test value) as `environment`. `resolve_build` maps a build name or ID to
    /// `T`; `default_build` returns `Ok(None)` when no per-user default exists.
    ///
    /// # Examples
    ///
    /// ```rust
    /// use std::ffi::OsStr;
    /// use ripht_app::{ConfigBuilder, ConfigError, PhpSelection};
    ///
    /// # fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// let dir = tempfile::tempdir()?;
    /// let config = ConfigBuilder::new(dir.path(), dir.path()).build()?;
    ///
    /// // Explicit "builtin" via RIPHT_PHP_BUILD bypasses project and global defaults:
    /// let selected = PhpSelection::resolve(
    ///     &config,
    ///     Some(OsStr::new("builtin")),
    ///     |id| Ok::<_, ConfigError>(id.to_owned()),
    ///     || Ok(Some(String::from("8.5-default"))),
    /// )?;
    /// assert_eq!(selected, PhpSelection::Builtin { explicit: true });
    ///
    /// // Without RIPHT_PHP_BUILD or a project pin, the per-user default wins:
    /// let selected = PhpSelection::resolve(
    ///     &config,
    ///     None,
    ///     |id| Ok::<_, ConfigError>(id.to_owned()),
    ///     || Ok(Some(String::from("8.5-default"))),
    /// )?;
    /// assert_eq!(selected, PhpSelection::GlobalDefault(String::from("8.5-default")));
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    ///
    /// Returns [`ConfigError::InvalidValue`] (converted into `E`) if
    /// `environment` is empty, whitespace-only, or not valid UTF-8, or returns
    /// any error produced by `resolve_build` or `default_build`.
    pub fn resolve<E: From<ConfigError>>(
        config: &RiphtConfig,
        environment: Option<&OsStr>,
        resolve_build: impl FnOnce(&str) -> Result<T, E>,
        default_build: impl FnOnce() -> Result<Option<T>, E>,
    ) -> Result<Self, E> {
        if let Some(value) = environment {
            let site = ConfigSourceSite::environment("RIPHT_PHP_BUILD");
            let requested = value
                .to_str()
                .filter(|build| !build.trim().is_empty())
                .ok_or_else(|| invalid(ConfigKey::PhpBuild, &site))?;
            if requested == "builtin" {
                return Ok(Self::Builtin { explicit: true });
            }
            return resolve_build(requested).map(Self::Environment);
        }
        let pin = &config.php_build;
        if let Some(requested) = &pin.value {
            let file = pin
                .origin
                .winner
                .file
                .clone()
                .expect("a PHP pin has a configuration file");
            return Ok(Self::Project {
                file,
                build: resolve_build(requested)?,
            });
        }
        Ok(match default_build()? {
            Some(build) => Self::GlobalDefault(build),
            None => Self::Builtin { explicit: false },
        })
    }
}
