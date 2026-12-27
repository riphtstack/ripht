//! Startup PHP INI entries applied before an application's PHP engine boots.

use ripht_app::RiphtConfig;
use ripht_php_sapi::{Engine, SapiConfig};

use super::AppRequestError;
use crate::command::define_value;

/// One startup PHP INI entry together with the layer that defined it.
#[derive(Clone, Debug)]
#[cfg_attr(feature = "serve", derive(serde::Serialize, serde::Deserialize))]
pub(crate) struct PhpIniEntry {
    name: String,
    value: String,
    origin: String,
}

/// Merges `[php.ini]` entries from `config` with `App::php_ini` overrides,
/// keeping `App::php_ini` on top for any repeated directive.
pub(crate) fn entries(config: Option<&RiphtConfig>, app: &[(String, String)]) -> Vec<PhpIniEntry> {
    let mut entries = config
        .into_iter()
        .flat_map(RiphtConfig::php_ini)
        .map(|(name, value, origin)| PhpIniEntry {
            name: name.to_owned(),
            value: value.to_owned(),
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
        config.ini_entry(&entry.name, define_value(&entry.value))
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

/// Verifies that PHP recognizes every startup INI directive; call after PHP starts.
pub(crate) fn check_known(entries: &[PhpIniEntry]) -> Result<(), AppRequestError> {
    match entries
        .iter()
        .find(|entry| Engine::get_ini(&entry.name).is_none())
    {
        Some(entry) => Err(AppRequestError::UnknownIniDirective {
            directive: entry.name.clone(),
            origin: entry.origin.clone(),
        }),
        None => Ok(()),
    }
}
