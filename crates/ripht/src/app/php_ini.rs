//! Startup PHP INI entries applied before an application's PHP engine boots.

use std::error::Error;

#[cfg(feature = "native")]
use crate::extension::floor::EngineProcessError;
use ripht_app::{Config, ConfigSource};
use ripht_php_sapi::{Engine, SapiConfig, SapiError};

use super::RequestError;
use crate::command::define_value;

/// One startup PHP INI entry together with the layer that defined it.
#[derive(Clone, Debug)]
#[cfg_attr(feature = "serve", derive(serde::Serialize, serde::Deserialize))]
pub(crate) struct PhpIniEntry {
    name: String,
    value: String,
    origin: String,
}

/// Merges the INI entries of `config` with `App::php_ini` overrides, keeping
/// `App::php_ini` on top for any repeated directive. A value from the command
/// line is written as `php -d` writes it.
pub(crate) fn entries(config: Option<&Config>, app: &[(String, String)]) -> Vec<PhpIniEntry> {
    let mut entries = config
        .into_iter()
        .flat_map(Config::php_ini)
        .map(|(name, value, origin)| PhpIniEntry {
            name: name.to_owned(),
            value: match origin.winner().source {
                ConfigSource::Cli => define_value(value).into_owned(),
                ConfigSource::Default
                | ConfigSource::File
                | ConfigSource::Environment
                | ConfigSource::Builder => value.to_owned(),
            },
            origin: origin.winner().to_string(),
        })
        .collect::<Vec<_>>();
    for (name, value) in app {
        let entry = PhpIniEntry {
            name: name.clone(),
            value: value.clone(),
            origin: "App::php_ini".to_owned(),
        };
        match entries.iter_mut().find(|known| known.name == *name) {
            Some(known) => *known = entry,
            None => entries.push(entry),
        }
    }
    entries
}

/// Appends `entries` to `config` so they take precedence over earlier INI entries.
pub(crate) fn apply(config: SapiConfig, entries: &[PhpIniEntry]) -> SapiConfig {
    entries.iter().fold(config, |config, entry| {
        config.ini_entry(&entry.name, &entry.value)
    })
}

/// Returns the first directive name where `left` and `right` disagree, if any.
pub(crate) fn first_difference<'a>(
    left: &'a [PhpIniEntry],
    right: &'a [PhpIniEntry],
) -> Option<&'a str> {
    let missing = |from: &'a [PhpIniEntry], other: &[PhpIniEntry]| {
        from.iter()
            .find(|entry| {
                !other
                    .iter()
                    .any(|known| known.name == entry.name && known.value == entry.value)
            })
            .map(|entry| entry.name.as_str())
    };
    missing(left, right).or_else(|| missing(right, left))
}

/// Names the first of `entries` that PHP cannot read or does not know, once PHP
/// has `started` with them. Any other startup error is the caller's to return.
pub(crate) fn check<E: Error + 'static>(
    entries: &[PhpIniEntry],
    started: &Result<(), E>,
) -> Result<(), RequestError> {
    match started {
        Ok(()) => ensure_known(entries),
        Err(error) => unreadable(entries, error).map_or(Ok(()), Err),
    }
}

/// The one of `entries` whose value PHP cannot read, when that caused `error`.
pub(crate) fn unreadable(
    entries: &[PhpIniEntry],
    error: &(dyn Error + 'static),
) -> Option<RequestError> {
    #[cfg(feature = "native")]
    let error = match error.downcast_ref() {
        Some(EngineProcessError::Engine(engine)) => engine,
        _ => error,
    };
    let Some(SapiError::UnreadableIniDirective(directive)) = error.downcast_ref() else {
        return None;
    };
    let entry = entries.iter().find(|entry| entry.name == *directive)?;
    Some(RequestError::UnreadableIniDirective {
        directive: entry.name.clone(),
        origin: entry.origin.clone(),
    })
}

/// PHP reads `extension` and `zend_extension` as it starts and registers neither.
fn ensure_known(entries: &[PhpIniEntry]) -> Result<(), RequestError> {
    match entries
        .iter()
        .filter(|entry| !matches!(entry.name.as_str(), "extension" | "zend_extension"))
        .find(|entry| Engine::get_ini(&entry.name).is_none())
    {
        Some(entry) => Err(RequestError::UnknownIniDirective {
            directive: entry.name.clone(),
            origin: entry.origin.clone(),
        }),
        None => Ok(()),
    }
}
