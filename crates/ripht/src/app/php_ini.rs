//! The engine-start INI entries an app's PHP starts with.

use ripht_app::RiphtConfig;
use ripht_php_sapi::{Engine, SapiConfig};

use super::AppRequestError;

/// One engine-start INI entry and the setting that chose it.
#[derive(Clone, Debug)]
#[cfg_attr(feature = "serve", derive(serde::Serialize, serde::Deserialize))]
pub(crate) struct PhpIniEntry {
    name: String,
    value: String,
    origin: String,
}

/// The entries of `config`'s INI map, in its order, with each of the app's
/// `App::php_ini` entries replacing the one for its directive.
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

/// `config` with `entries` after its own entries, so they win.
pub(crate) fn apply(config: SapiConfig, entries: &[PhpIniEntry]) -> SapiConfig {
    entries.iter().fold(config, |config, entry| {
        config.ini_entry(&entry.name, &entry.value)
    })
}

/// The first directive one set gives a value the other does not, if any.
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

/// Refuses an entry PHP does not know; call once PHP has started.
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
