//! Packing an application from a build script.

use std::env;
use std::fmt;
use std::fs::{self, File};
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};

use ripht_app::{ConfigBuilder, ConfigError, DiscoveryError, Project};
use ripht_build::{ApplicationBundleBuilder, ApplicationBundleError};

use super::LIMITS;

/// Puts the PHP application in `dir` inside the executable being built.
///
/// Call it from `build.rs`, and pass `ripht::include_app!` to `App::embedded`
/// in the program. The build script needs `ripht` with the `build` feature
/// alone, which links no PHP:
///
/// ```toml
/// [build-dependencies]
/// ripht = { version = "<latest>", default-features = false, features = ["build"] }
/// ```
///
/// ```no_run
/// // build.rs
/// fn main() -> Result<(), Box<dyn std::error::Error>> {
///     ripht::build::embed_app("hello")?;
///     Ok(())
/// }
/// ```
///
/// [`AppEmbedder`] describes what is embedded, and can leave paths out.
///
/// # Errors
///
/// Returns the same errors as [`AppEmbedder::write`].
///
/// # Panics
///
/// Panics outside a build script, where Cargo sets no `OUT_DIR`.
pub fn embed_app(dir: impl Into<PathBuf>) -> Result<(), EmbedError> {
    AppEmbedder::new(dir).write()
}

/// Builder for the PHP application a build script puts inside its executable.
///
/// ```no_run
/// // build.rs
/// use ripht::build::AppEmbedder;
///
/// fn main() -> Result<(), Box<dyn std::error::Error>> {
///     AppEmbedder::new("hello")
///         .exclude(".env")
///         .exclude("public/storage")
///         .write()?;
///     Ok(())
/// }
/// ```
///
/// Everything in the directory is embedded except `vendor/bin` and every
/// `.git`. Anyone who has the executable can read it, so leave out keys and
/// development dependencies too. The build fails on `.env`, on `.env.*` other
/// than `.example` and `.dist`, and on the `auth.json` beside a `composer.json`,
/// until [`exclude`](Self::exclude) or [`include`](Self::include) names the file.
///
/// Cargo runs the build script again when a file's modification time changes.
/// `chmod +x` does not change it, and neither does replacing the directory with
/// one whose files are older: touch a file in the directory after either.
#[derive(Clone, Debug)]
#[must_use = "`write` embeds the application"]
pub struct AppEmbedder {
    dir: PathBuf,
    excluded: Vec<String>,
    included: Vec<String>,
}

impl AppEmbedder {
    /// Embeds the Composer project in `dir`, which is relative to the package.
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self {
            dir: dir.into(),
            excluded: Vec::new(),
            included: Vec::new(),
        }
    }

    /// Leaves `path` and everything under it out of the executable.
    ///
    /// `path` is relative to the application, such as `"public/storage"`.
    /// Nothing under it is read, so it can be a symlink or hold one. A file
    /// whose name is not ASCII is left out with the directory it is in.
    pub fn exclude(mut self, path: impl Into<String>) -> Self {
        self.excluded.push(path.into());
        self
    }

    /// Embeds `path`, a file that the build otherwise refuses because it usually
    /// holds secrets.
    ///
    /// `path` is relative to the application, such as `".env"`.
    pub fn include(mut self, path: impl Into<String>) -> Self {
        self.included.push(path.into());
        self
    }

    /// Writes the application where `ripht::include_app!` reads it.
    ///
    /// # Errors
    ///
    /// Returns [`EmbedError`] when the directory has no valid `composer.json`
    /// or nothing to run, when it holds a file that usually has secrets, and when
    /// `exclude` or `include` names a path it cannot apply to. A symlink, a file
    /// with several hard links, a non-ASCII name and a path over 255 bytes are
    /// refused, and so are more than 100,000 entries, 256 MiB in one file or
    /// 2 GiB in all.
    ///
    /// # Panics
    ///
    /// Panics outside a build script, where Cargo sets no `OUT_DIR`.
    pub fn write(self) -> Result<(), EmbedError> {
        let out_dir = env::var_os("OUT_DIR").expect("Cargo sets OUT_DIR for a build script");

        self.pack(Path::new(&out_dir), io::stdout())
    }

    /// Writes the files `include_app!` reads, and `cargo`'s instructions.
    fn pack(&self, out_dir: &Path, mut cargo: impl Write) -> Result<(), EmbedError> {
        writeln!(cargo, "cargo:rerun-if-changed={}", self.dir.display())
            .map_err(|error| io_error(Path::new("stdout"), error))?;

        let app = Project::at(&self.dir)?;
        let left_out = self.left_out()?;
        let entrypoint = self.entrypoint(&app, &left_out)?;

        let archive = out_dir.join("ripht-app.bundle");
        let file = File::create(&archive).map_err(|error| io_error(&archive, error))?;
        let bundle = left_out
            .into_iter()
            .fold(
                ApplicationBundleBuilder::new(&self.dir, entrypoint, LIMITS),
                ApplicationBundleBuilder::exclude,
            )
            .write_to(BufWriter::new(file))?;

        let id = out_dir.join("ripht-app.id");
        fs::write(&id, bundle.id().as_str()).map_err(|error| io_error(&id, error))
    }

    /// Every path to leave out, once `exclude` and `include` have each found
    /// theirs and nothing else usually holds secrets.
    fn left_out(&self) -> Result<Vec<String>, EmbedError> {
        let mut left_out = Vec::new();
        let mut included = Vec::new();
        let mut pending = vec![String::new()];

        while let Some(parent) = pending.pop() {
            let directory = self.dir.join(&parent);

            for (name, is_directory) in sorted_entries(&directory)? {
                let path = match parent.as_str() {
                    "" => name.clone(),
                    parent => format!("{parent}/{name}"),
                };

                if name == ".git" || path == "vendor/bin" || self.excluded.contains(&path) {
                    left_out.push(path);
                    continue;
                }

                if holds_secrets(&directory, &name) {
                    if !self.included.contains(&path) {
                        return Err(EmbedError::Secrets {
                            dir: self.dir.clone(),
                            path,
                        });
                    }

                    included.push(path.clone());
                }

                if is_directory {
                    pending.push(path);
                }
            }
        }

        for path in &self.excluded {
            let around = left_out.iter().find(|found| {
                path.strip_prefix(found.as_str())
                    .is_some_and(|below| below.starts_with('/'))
            });
            let reason = match around {
                _ if path == "composer.json" => "App::embedded reads it".to_owned(),
                _ if left_out.contains(path) => continue,
                Some(directory) => format!("it is already left out with {directory:?}"),
                None => {
                    "the application has no such path; paths look like \"vendor/bin\"".to_owned()
                }
            };

            return Err(EmbedError::Exclude {
                path: path.clone(),
                reason,
            });
        }

        match self.included.iter().find(|path| !included.contains(path)) {
            Some(path) => Err(EmbedError::Include { path: path.clone() }),
            None => Ok(left_out),
        }
    }

    /// The file that shows the application can run: its web front controller,
    /// or its console script.
    fn entrypoint(&self, app: &Project, left_out: &[String]) -> Result<String, EmbedError> {
        let embedded = |path: &&Path| !left_out.iter().any(|left_out| path.starts_with(left_out));
        let nothing_to_run = || EmbedError::NothingToRun {
            dir: self.dir.clone(),
        };
        let found = app.entrypoints();
        let front_controller = found.web().map(|web| web.front_controller().declared());
        let script = found.console().map(|console| console.script().declared());

        if let Some(entrypoint) = front_controller.into_iter().chain(script).find(embedded) {
            return Ok(entrypoint.to_string_lossy().into_owned());
        }

        if !embedded(&Path::new("ripht.toml")) {
            return Err(nothing_to_run());
        }
        let config = ConfigBuilder::new(&self.dir, ".").build()?;

        Some(config.front_controller())
            .filter(embedded)
            .filter(|path| self.dir.join(path).is_file())
            .map(|path| path.to_string_lossy().into_owned())
            .ok_or_else(nothing_to_run)
    }
}

/// Each name in `directory`, and whether it is a directory itself.
fn sorted_entries(directory: &Path) -> Result<Vec<(String, bool)>, EmbedError> {
    let mut entries = fs::read_dir(directory)
        .and_then(|entries| {
            entries
                .map(|entry| {
                    let entry = entry?;
                    let name = entry.file_name().to_string_lossy().into_owned();
                    Ok((name, entry.file_type()?.is_dir()))
                })
                .collect::<io::Result<Vec<_>>>()
        })
        .map_err(|error| io_error(directory, error))?;

    entries.sort();
    Ok(entries)
}

/// Whether the file `name` in `directory` usually holds secrets.
fn holds_secrets(directory: &Path, name: &str) -> bool {
    match name {
        ".env" => true,
        "auth.json" => directory.join("composer.json").is_file(),
        _ => name.starts_with(".env.") && !name.ends_with(".example") && !name.ends_with(".dist"),
    }
}

/// Why a build script could not embed an application.
///
/// `Debug` shows the message too, since that is what Cargo prints when `main`
/// returns the error.
#[derive(thiserror::Error)]
#[non_exhaustive]
pub enum EmbedError {
    /// The directory is not a Composer project, or its `composer.json` is
    /// invalid.
    #[error(transparent)]
    Project(#[from] DiscoveryError),
    /// The application's `ripht.toml` is invalid.
    #[error(transparent)]
    Config(#[from] ConfigError),
    /// The application has no web front controller and no console script.
    #[error(
        "{dir} has nothing to run: no public/index.php, no console script such as bin/console, and no front controller that its ripht.toml names"
    )]
    NothingToRun {
        /// The application's directory.
        dir: PathBuf,
    },
    /// A file that usually holds secrets is neither excluded nor included.
    #[error(
        "{path:?} usually holds secrets, and anyone who has the executable could read them: leave it out with AppEmbedder::new({dir:?}).exclude({path:?}).write(), or embed it with .include({path:?})"
    )]
    Secrets {
        /// The application's directory.
        dir: PathBuf,
        /// The file, relative to that directory.
        path: String,
    },
    /// [`AppEmbedder::exclude`] cannot leave the path out.
    #[error("AppEmbedder::exclude({path:?}): {reason}")]
    Exclude {
        /// The path as it was given.
        path: String,
        /// Why it cannot be left out.
        reason: String,
    },
    /// [`AppEmbedder::include`] names something the build does not refuse.
    #[error(
        "AppEmbedder::include({path:?}): the build does not stop at this path; include takes only a .env, .env.* or auth.json file it would stop at"
    )]
    Include {
        /// The path as it was given.
        path: String,
    },
    /// The application cannot be packed.
    #[error("{0}{hint}", hint = exclusion_hint(.0))]
    Bundle(ApplicationBundleError),
    /// Reading the application or writing the packed files failed.
    #[error("{path}: {error}")]
    Io {
        /// The path of the failed operation.
        path: PathBuf,
        /// The underlying error.
        error: io::Error,
    },
}

impl From<ApplicationBundleError> for EmbedError {
    fn from(error: ApplicationBundleError) -> Self {
        Self::Bundle(error)
    }
}

impl fmt::Debug for EmbedError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, formatter)
    }
}

fn exclusion_hint(error: &ApplicationBundleError) -> &'static str {
    match error {
        ApplicationBundleError::Tree(_) => "; AppEmbedder::exclude leaves a path out",
        _ => "",
    }
}

fn io_error(path: &Path, error: io::Error) -> EmbedError {
    EmbedError::Io {
        path: path.to_owned(),
        error,
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::symlink;

    use ripht_build::ApplicationCache;
    use tempfile::TempDir;

    use super::*;

    fn application(files: &[&str]) -> TempDir {
        let dir = tempfile::tempdir().unwrap();
        for file in ["composer.json", "public/index.php"].iter().chain(files) {
            write(&dir, file, "{}");
        }
        dir
    }

    fn write(dir: &TempDir, file: &str, contents: &str) {
        let path = dir.path().join(file);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, contents).unwrap();
    }

    /// The files `app` embeds, or the message a build script stops with.
    fn embedded(app: &AppEmbedder) -> Result<Vec<String>, String> {
        let out_dir = tempfile::tempdir().unwrap();
        let mut cargo = Vec::new();
        let packed = app.pack(out_dir.path(), &mut cargo);

        assert_eq!(
            String::from_utf8(cargo).unwrap(),
            format!("cargo:rerun-if-changed={}\n", app.dir.display())
        );
        packed.map_err(|error| format!("{error:?}"))?;

        let archive = File::open(out_dir.path().join("ripht-app.bundle")).unwrap();
        let unpacked = ApplicationCache::open(out_dir.path().join("cache"), LIMITS)
            .unwrap()
            .extract(archive)
            .unwrap();
        assert_eq!(
            fs::read_to_string(out_dir.path().join("ripht-app.id")).unwrap(),
            unpacked.id().as_str()
        );

        let mut files = Vec::new();
        let mut pending = vec![unpacked.root().to_owned()];
        while let Some(directory) = pending.pop() {
            for (name, is_directory) in sorted_entries(&directory).unwrap() {
                let path = directory.join(name);
                match is_directory {
                    true => pending.push(path),
                    false => files.push(
                        path.strip_prefix(unpacked.root())
                            .unwrap()
                            .display()
                            .to_string(),
                    ),
                }
            }
        }
        files.sort();
        Ok(files)
    }

    #[test]
    fn everything_but_git_and_the_vendor_scripts_is_embedded() {
        let kept = [
            ".env.example",
            ".env.prod.dist",
            "lang/auth.json",
            "vendor/autoload.php",
        ];
        let dir = application(&kept);
        write(&dir, ".git/config", "");
        write(&dir, "vendor/acme/.git", "");
        write(&dir, "vendor/bin/tool", "");
        symlink("tool", dir.path().join("vendor/bin/alias")).unwrap();

        assert_eq!(
            embedded(&AppEmbedder::new(dir.path())).unwrap(),
            [
                ".env.example",
                ".env.prod.dist",
                "composer.json",
                "lang/auth.json",
                "public/index.php",
                "vendor/autoload.php",
            ]
        );
    }

    #[test]
    fn a_file_that_usually_holds_secrets_waits_for_a_choice() {
        for file in [".env", ".env.local", "auth.json", "packages/api/.env"] {
            let dir = application(&[file]);
            let app = AppEmbedder::new(dir.path());

            let message = embedded(&app).unwrap_err();
            for choice in [
                format!(".exclude({file:?}).write()"),
                format!(".include({file:?})"),
            ] {
                assert!(message.contains(&choice), "{message}");
            }

            let without = embedded(&app.clone().exclude(file)).unwrap();
            assert!(!without.iter().any(|path| path == file));
            let with = embedded(&app.include(file)).unwrap();
            assert!(with.iter().any(|path| path == file));
        }
    }

    #[test]
    fn an_excluded_symlink_does_not_stop_the_build() {
        let dir = application(&[]);
        symlink("../storage", dir.path().join("public/storage")).unwrap();
        let app = AppEmbedder::new(dir.path());

        assert_eq!(
            embedded(&app).unwrap_err(),
            "unsupported symbolic link at \"public/storage\"; AppEmbedder::exclude leaves a path out"
        );
        assert_eq!(
            embedded(&app.exclude("public/storage")).unwrap(),
            ["composer.json", "public/index.php"]
        );
    }

    #[test]
    fn an_exclusion_or_inclusion_without_effect_stops_the_build() {
        let dir = application(&["vendor/bin/tool", ".git/config"]);
        let app = AppEmbedder::new(dir.path());

        let unknown = "the application has no such path; paths look like \"vendor/bin\"";
        for (path, reason) in [
            ("./public", unknown),
            ("missing", unknown),
            ("", unknown),
            ("composer.json", "App::embedded reads it"),
            ("vendor/bin/", "it is already left out with \"vendor/bin\""),
            (
                "vendor/bin/tool",
                "it is already left out with \"vendor/bin\"",
            ),
            ("public/index.php", "it is already left out with \"public\""),
        ] {
            assert_eq!(
                embedded(&app.clone().exclude("public").exclude(path)).unwrap_err(),
                format!("AppEmbedder::exclude({path:?}): {reason}")
            );
        }
        for path in [".env", ".git", "public/index.php"] {
            let message = embedded(&app.clone().include(path)).unwrap_err();
            assert!(
                message.starts_with(&format!("AppEmbedder::include({path:?}): ")),
                "{message}"
            );
        }
    }

    #[test]
    fn an_application_that_cannot_start_stops_the_build() {
        let outer = application(&["app/public/index.php"]);
        let inner = outer.path().join("app");
        assert!(
            embedded(&AppEmbedder::new(&inner))
                .unwrap_err()
                .contains("app/composer.json")
        );

        write(&outer, "app/composer.json", "{");
        assert!(
            embedded(&AppEmbedder::new(&inner))
                .unwrap_err()
                .starts_with("invalid ")
        );

        write(&outer, "app/composer.json", "{}");
        let without_web = AppEmbedder::new(&inner).exclude("public");
        assert!(
            embedded(&without_web)
                .unwrap_err()
                .contains("has nothing to run")
        );

        write(&outer, "app/bin/console", "<?php");
        assert_eq!(
            embedded(&without_web).unwrap(),
            ["bin/console", "composer.json"]
        );

        let without_config = application(&["html/app.php"]);
        write(
            &without_config,
            "ripht.toml",
            "[app]\npublic = \"html\"\nfront_controller = \"html/app.php\"\n",
        );
        assert!(
            embedded(
                &AppEmbedder::new(without_config.path())
                    .exclude("public")
                    .exclude("ripht.toml")
            )
            .unwrap_err()
            .contains("has nothing to run")
        );
    }

    #[test]
    fn a_front_controller_that_ripht_toml_names_can_start() {
        let dir = application(&["html/app.php"]);
        write(
            &dir,
            "ripht.toml",
            "[app]\npublic = \"html\"\nfront_controller = \"html/app.php\"\n",
        );

        assert!(embedded(&AppEmbedder::new(dir.path()).exclude("public")).is_ok());
    }
}
