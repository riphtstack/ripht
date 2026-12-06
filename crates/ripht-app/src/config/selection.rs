use std::ffi::OsStr;
use std::path::PathBuf;

use super::{ConfigError, ConfigKey, ConfigSource, ConfigSourceSite, RiphtConfig, invalid};

/// The PHP build to use and the setting that selected it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PhpSelection<T> {
    /// PHP linked into the running executable.
    Builtin {
        /// The environment explicitly requested the built-in PHP.
        explicit: bool,
    },
    /// A build requested through `RIPHT_PHP_BUILD`.
    Environment(T),
    /// A build pinned in the application's configuration file.
    Project {
        /// The configuration file containing the pin.
        file: PathBuf,
        /// The build resolved from the pin.
        build: T,
    },
    /// The per-user default build.
    GlobalDefault(T),
}

impl<T> PhpSelection<T> {
    /// Resolves an explicit override, project pin, per-user default, or built-in PHP.
    ///
    /// `resolve_build` resolves a named build or an exact ID. `default_build`
    /// returns `None` when no per-user default is configured.
    pub fn resolve<E: From<ConfigError>>(
        config: &RiphtConfig,
        environment: Option<&OsStr>,
        resolve_build: impl FnOnce(&str) -> Result<T, E>,
        default_build: impl FnOnce() -> Result<Option<T>, E>,
    ) -> Result<Self, E> {
        if let Some(value) = environment {
            let site = ConfigSourceSite::new(ConfigSource::Environment);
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
