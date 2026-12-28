//! [`crate::terminal::Viewport::of`] reads the process environment every time it is called. That is fine
//! on the thread that owns the environment and a data race anywhere else: `getenv` on one thread while
//! another calls `setenv` is undefined behavior in the C library, and an embedded PHP engine calls
//! `setenv` whenever a script calls `putenv()`. So a renderer on a foreign thread never reads the
//! environment. The owning thread copies the values it needs into an
//! [`EnvSnapshot`](crate::profile::EnvSnapshot), and [`TerminalProfile`](crate::profile::TerminalProfile) resolves them here
//! with the same rules the environment-reading path uses.

use std::ffi::OsString;

use crate::terminal::width_from;
use crate::theme::{Depth, Glyphs, Ground, depth_from, glyphs_from, ground_from};

/// The environment variables a terminal's facts are resolved from, and the only ones a snapshot holds.
///
/// `CI` is intentionally omitted: even when `CI` is set, these facts leave color off if `TERM`
/// does not advertise color. A terminal session under a CI runner with a colorless `TERM` is the
/// only case that differs from `anstream`.
// anstream-1.0.0/src/auto.rs:211-214 enables color on CI when TERM lacks color.
pub const ENV_NAMES: [&str; 11] = [
    "TERM",
    "COLORTERM",
    "COLORFGBG",
    "NO_COLOR",
    "CLICOLOR",
    "CLICOLOR_FORCE",
    "COLUMNS",
    "LC_ALL",
    "LC_CTYPE",
    "LANG",
    "RIPHT_THEME",
];

/// The values of [`ENV_NAMES`], as read by whoever owns the environment. `None` means unset.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct EnvSnapshot {
    values: [Option<String>; ENV_NAMES.len()],
}

impl EnvSnapshot {
    /// A snapshot holding `lookup(name)` for every name in [`ENV_NAMES`].
    pub fn from_lookup(mut lookup: impl FnMut(&'static str) -> Option<String>) -> Self {
        Self {
            values: ENV_NAMES.map(&mut lookup),
        }
    }

    /// The value held for `name`, or `None` when it was unset or is not one of [`ENV_NAMES`].
    pub fn get(&self, name: &str) -> Option<&str> {
        let index = ENV_NAMES.iter().position(|known| *known == name)?;

        self.values[index].as_deref()
    }

    fn os(&self, name: &str) -> Option<OsString> {
        self.get(name).map(OsString::from)
    }
}

/// Everything a viewport needs about a terminal except its live width.
///
/// Build one via [`TerminalProfile::resolve`] from an [`EnvSnapshot`] captured on the
/// thread that owns the environment, then turn it into a
/// [`Viewport`](crate::terminal::Viewport) with
/// [`Viewport::from_profile`](crate::terminal::Viewport::from_profile).
///
/// # Examples
///
/// ```rust
/// use ripht_console::profile::{EnvSnapshot, TerminalProfile};
/// use ripht_console::theme::{Depth, Glyphs, Ground};
///
/// let env = EnvSnapshot::from_lookup(|name| match name {
///     "TERM" => Some("xterm-256color".into()),
///     "LANG" => Some("en_US.UTF-8".into()),
///     "COLORFGBG" => Some("0;15".into()),
///     "COLUMNS" => Some("100".into()),
///     _ => None,
/// });
///
/// let profile = TerminalProfile::resolve(&env, true);
/// assert_eq!(profile.depth, Depth::Indexed);
/// assert_eq!(profile.glyphs, Glyphs::Unicode);
/// assert_eq!(profile.ground, Ground::Light);
/// assert!(profile.color);
/// assert_eq!(profile.columns, Some(100));
/// ```
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TerminalProfile {
    /// The color depth the terminal reports.
    pub depth: Depth,
    /// The glyph set the locale allows.
    pub glyphs: Glyphs,
    /// Which way the background runs.
    pub ground: Ground,
    /// Whether to style output at all.
    pub color: bool,
    /// A declared `COLUMNS`, which wins over the measured width.
    pub columns: Option<usize>,
}

impl TerminalProfile {
    /// The profile for a terminal the snapshot describes. `is_terminal` is whether the destination
    /// is a terminal; a console session only ever draws on one.
    pub fn resolve(env: &EnvSnapshot, is_terminal: bool) -> Self {
        let term = env.get("TERM");

        Self {
            depth: depth_from(
                term_supports_color(term),
                is_nonempty(env.get("CLICOLOR_FORCE")),
                env.os("COLORTERM"),
                env.os("TERM"),
            ),
            glyphs: glyphs_from(
                ["LC_ALL", "LC_CTYPE", "LANG"].map(|name| env.get(name).map(str::to_string)),
            ),
            ground: ground_from(env.os("RIPHT_THEME"), env.os("COLORFGBG")),
            color: is_color_enabled(env, is_terminal),
            columns: width_from(env.os("COLUMNS").as_deref()),
        }
    }
}

/// Whether to style output, following `anstream`'s automatic precedence minus `CI` (see [`ENV_NAMES`]):
///
/// 1. `NO_COLOR` non-empty → off
/// 2. `CLICOLOR_FORCE` non-empty → on
/// 3. `CLICOLOR` set to `"0"` → off
/// 4. a terminal, and `TERM` supports color or `CLICOLOR` is set to something other than `"0"` → on
/// 5. otherwise off
// Matches anstream-1.0.0/src/auto.rs:198-222 (ColorChoice::Auto) and anstyle-query-1.1.5/src/lib.rs:23-55.
fn is_color_enabled(env: &EnvSnapshot, is_terminal: bool) -> bool {
    let clicolor = env.get("CLICOLOR").map(|value| value != "0");

    if is_nonempty(env.get("NO_COLOR")) {
        false
    } else if is_nonempty(env.get("CLICOLOR_FORCE")) {
        true
    } else if clicolor == Some(false) {
        false
    } else {
        is_terminal && (term_supports_color(env.get("TERM")) || clicolor == Some(true))
    }
}

// anstyle-query-1.1.5/src/lib.rs:55: `dumb` supports no color, and neither does an unset TERM outside
// Windows, whose consoles set none.
fn term_supports_color(term: Option<&str>) -> bool {
    term.map_or(cfg!(windows), |term| term != "dumb")
}

// anstyle-query-1.1.5/src/lib.rs:137: set and not empty.
fn is_nonempty(value: Option<&str>) -> bool {
    value.is_some_and(|value| !value.is_empty())
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::process::Command;

    use super::*;

    const ORACLE: &str = "RIPHT_COLOR_ORACLE";

    fn env(pairs: &[(&str, &str)]) -> EnvSnapshot {
        EnvSnapshot::from_lookup(|name| {
            pairs
                .iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| (*value).to_string())
        })
    }

    // The resolution half: `session::tests` draws a frame with these facts.
    #[test]
    fn snapshot_values_resolve_to_the_same_facts_the_environment_would() {
        let profile = TerminalProfile::resolve(
            &env(&[
                ("TERM", "xterm-256color"),
                ("LANG", "C"),
                ("COLORFGBG", "0;15"),
                ("COLUMNS", "40"),
            ]),
            true,
        );

        assert_eq!(
            profile,
            TerminalProfile {
                depth: Depth::Indexed,
                glyphs: Glyphs::Ascii,
                ground: Ground::Light,
                color: true,
                columns: Some(40),
            }
        );
    }

    /// Not a check on its own: the oracle child. Run only as a subprocess by the test below, with
    /// `RIPHT_COLOR_ORACLE` set; it reports anstream's choice for this process's stdout (a pipe).
    #[test]
    fn color_oracle_child() {
        if std::env::var_os(ORACLE).is_none() {
            return;
        }
        let choice = anstream::AutoStream::choice(&io::stdout());
        println!("ORACLE={choice:?}");
    }

    #[test]
    fn color_precedence_matches_anstream() {
        let non_terminal_rows: &[&[(&str, &str)]] = &[
            &[],
            &[("NO_COLOR", "1")],
            &[("NO_COLOR", "")],
            &[("CLICOLOR_FORCE", "1")],
            &[("CLICOLOR_FORCE", "")],
            &[("NO_COLOR", "1"), ("CLICOLOR_FORCE", "1")],
            &[("CLICOLOR", "0")],
            &[("CLICOLOR", "1")],
            &[("CLICOLOR", "0"), ("CLICOLOR_FORCE", "1")],
            &[("TERM", "xterm-256color")],
            &[("TERM", "xterm-256color"), ("CLICOLOR", "1")],
        ];

        // The oracle: anstream itself, in a child whose stdout is a pipe and whose environment holds
        // exactly the row. This process's environment is never touched.
        let exe = std::env::current_exe().expect("the test binary");
        for row in non_terminal_rows {
            let mut child = Command::new(&exe);
            child
                .args([
                    "profile::tests::color_oracle_child",
                    "--exact",
                    "--nocapture",
                ])
                .env(ORACLE, "1")
                .env_remove("CI");
            for name in ENV_NAMES {
                child.env_remove(name);
            }
            for (name, value) in *row {
                child.env(name, value);
            }
            let output = child.output().expect("the oracle child runs");
            let stdout = String::from_utf8_lossy(&output.stdout);
            let oracle = stdout
                .lines()
                .find_map(|line| line.strip_prefix("ORACLE="))
                .unwrap_or_else(|| panic!("no oracle answer for {row:?}: {stdout}"));

            assert_eq!(
                is_color_enabled(&env(row), false),
                oracle == "Always",
                "row {row:?}: anstream chose {oracle}"
            );
        }

        // Terminal rows cannot be driven without a pty; they follow the pinned source cited on
        // `is_color_enabled`.
        let terminal_rows: &[(&[(&str, &str)], bool)] = &[
            (&[("TERM", "xterm")], true),
            (&[("TERM", "dumb")], false),
            (&[], cfg!(windows)),
            (&[("TERM", "dumb"), ("CLICOLOR", "1")], true),
            (&[("TERM", "xterm"), ("CLICOLOR", "0")], false),
            (&[("TERM", "xterm"), ("NO_COLOR", "1")], false),
            (&[("TERM", "dumb"), ("CLICOLOR_FORCE", "1")], true),
        ];
        for (row, expected) in terminal_rows {
            assert_eq!(
                is_color_enabled(&env(row), true),
                *expected,
                "terminal row {row:?}"
            );
        }
    }

    #[test]
    fn a_snapshot_only_answers_for_its_own_names() {
        let snapshot = EnvSnapshot::from_lookup(|name| Some(name.to_lowercase()));

        assert_eq!(snapshot.get("TERM"), Some("term"));
        assert_eq!(snapshot.get("HOME"), None);
    }
}
