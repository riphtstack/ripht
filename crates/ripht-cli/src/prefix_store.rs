//! Local PHP prefix store used by `ripht use` on Windows for Cargo builds.
//!
//! Unpacks each Windows release prefix zip into
//! `generations/<zip SHA-256>/prefix` with strict zip safety checks (path
//! traversal, duplicate case-insensitive paths, Windows reserved device names,
//! symlinks, and the 259-character Windows tool path limit), and maintains
//! `names.toml` and `selection.toml` for Cargo's PHP prefix discovery.

use std::collections::BTreeSet;
use std::fmt;
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use ripht::advanced::execution::php_path;
use ripht_runtime_manifest::{
    BuildId, BuildName, BuildNames, BuildSelection, NAMES_FILE, RECORD_BYTE_LIMIT, SELECTION_FILE,
    format_build_names, format_build_selection, parse_build_names, parse_build_selection,
};
use tempfile::NamedTempFile;
use toml_edit::DocumentMut;

use crate::problem::damaged_record;
use crate::waiting::STORE_LOCK;

const GENERATIONS: &str = "generations";
/// Names the zip a generation was unpacked from, with its SHA-256.
const ORIGIN: &str = "ripht-prefix.sha256";
const STAGE_PREFIX: &str = ".stage-";
const MAX_ENTRIES: usize = 32_768;
const MAX_BYTES: u64 = 4 * 1024 * 1024 * 1024;
/// The longest path Windows tools such as `cl.exe` open without long path support.
const MAX_PATH: usize = 259;
const RESERVED_NAMES: [&str; 6] = ["CON", "PRN", "AUX", "NUL", "CONIN$", "CONOUT$"];

/// Checks that an unpacked prefix is one Cargo can link.
pub(crate) type Validator = fn(&Path) -> Result<(), String>;

pub(crate) struct PrefixStore {
    root: PathBuf,
    validate: Validator,
}

impl PrefixStore {
    /// Opens the store at `root`, creating it. A store that holds builds made on
    /// macOS or Linux is refused: their generation ids are the digest of their
    /// files, which a zip's digest is not.
    pub(crate) fn open(root: &Path, validate: Validator) -> io::Result<Self> {
        let generations = root.join(GENERATIONS);
        fs::create_dir_all(&generations)?;
        let unix_build = fs::read_dir(&generations)?
            .filter_map(Result::ok)
            .any(|entry| entry.path().join("ripht-runtime.json").exists());
        if unix_build || root.join("transactions").exists() {
            return Err(invalid(format!(
                "{} holds PHP builds made on macOS or Linux. Set RIPHT_BUILD_STORE to another directory for Windows builds.",
                php_path(root).display()
            )));
        }
        Ok(Self {
            root: root.to_path_buf(),
            validate,
        })
    }

    pub(crate) fn root(&self) -> &Path {
        &self.root
    }

    /// The unpacked PHP prefix of the build `id`.
    pub(crate) fn prefix(&self, id: &BuildId) -> PathBuf {
        self.root.join(GENERATIONS).join(id.as_str()).join("prefix")
    }

    /// Whether the build `id` is unpacked and passes Cargo's checks.
    pub(crate) fn is_ready(&self, id: &BuildId) -> bool {
        (self.validate)(&self.prefix(id)).is_ok()
    }

    pub(crate) fn names(&self) -> io::Result<BuildNames> {
        match self.read_record(NAMES_FILE)? {
            Some(doc) => parse_build_names(&doc).map_err(|error| self.damaged(NAMES_FILE, &error)),
            None => Ok(BuildNames::new()),
        }
    }

    pub(crate) fn default_build(&self) -> io::Result<Option<BuildSelection>> {
        self.read_record(SELECTION_FILE)?
            .map(|doc| parse_build_selection(&doc))
            .transpose()
            .map_err(|error| self.damaged(SELECTION_FILE, &error))
    }

    /// Unpacks the prefix zip `archive`, named `origin`, as the build `id`. A build
    /// already unpacked is kept when it still passes Cargo's checks and unpacked
    /// again when it does not.
    pub(crate) fn install(&self, archive: File, id: &BuildId, origin: &str) -> io::Result<()> {
        let _lock = self.lock()?;
        let generations = self.root.join(GENERATIONS);
        self.clear_stages()?;
        let generation = generations.join(id.as_str());
        if generation.exists() {
            if self.is_ready(id) {
                return Ok(());
            }
            // Moved aside first: a removal that stops halfway would leave a
            // generation that still looks like this build.
            let aside = tempfile::Builder::new()
                .prefix(STAGE_PREFIX)
                .tempdir_in(&generations)?
                .keep();
            fs::remove_dir(&aside)?;
            rename(&generation, &aside)?;
            let _ = fs::remove_dir_all(&aside);
        }
        let root = origin
            .strip_suffix(".zip")
            .ok_or_else(|| invalid("the PHP build is not a zip"))?;
        let stage = tempfile::Builder::new()
            .prefix(STAGE_PREFIX)
            .tempdir_in(&generations)?;
        unpack(
            archive,
            root,
            &stage.path().join("prefix"),
            &self.prefix(id),
        )?;
        (self.validate)(&stage.path().join("prefix"))
            .map_err(|reason| invalid(format!("the PHP build cannot be linked: {reason}")))?;
        fs::write(stage.path().join(ORIGIN), format!("{id}  {origin}\n"))?;
        let stage = stage.keep();
        rename(&stage, &generation)
    }

    /// Names the build `id`, replacing what the name held.
    pub(crate) fn name(&self, name: &BuildName, id: &BuildId) -> io::Result<()> {
        let _lock = self.lock()?;
        let mut names = self.names()?;
        if names.get(name) == Some(id) {
            return Ok(());
        }
        names.insert(name.clone(), id.clone());
        self.write_record(NAMES_FILE, &format_build_names(&names))
    }

    /// Makes `selection` the default build.
    pub(crate) fn select(&self, selection: &BuildSelection) -> io::Result<()> {
        let _lock = self.lock()?;
        if self.default_build()?.as_ref() == Some(selection) {
            return Ok(());
        }
        self.write_record(SELECTION_FILE, &format_build_selection(selection))
    }

    fn lock(&self) -> io::Result<File> {
        let lock = File::options()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(self.root.join(STORE_LOCK))?;
        lock.lock()?;
        Ok(lock)
    }

    /// Removes what an interrupted install left behind, as far as nothing holds it
    /// open. Runs under the store lock.
    fn clear_stages(&self) -> io::Result<()> {
        for entry in fs::read_dir(self.root.join(GENERATIONS))?.filter_map(Result::ok) {
            if entry
                .file_name()
                .to_string_lossy()
                .starts_with(STAGE_PREFIX)
            {
                let _ = fs::remove_dir_all(entry.path());
            }
        }
        Ok(())
    }

    fn read_record(&self, name: &str) -> io::Result<Option<DocumentMut>> {
        let file = match File::open(self.root.join(name)) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        let mut text = String::new();
        file.take(RECORD_BYTE_LIMIT + 1)
            .read_to_string(&mut text)
            .map_err(|error| match error.kind() {
                io::ErrorKind::InvalidData => self.damaged(name, &error),
                _ => error,
            })?;
        if text.len() as u64 > RECORD_BYTE_LIMIT {
            return Err(self.damaged(name, &"it is too large"));
        }
        text.parse::<DocumentMut>()
            .map(Some)
            .map_err(|error| self.damaged(name, &error))
    }

    fn damaged(&self, record: &str, reason: &impl fmt::Display) -> io::Error {
        invalid(damaged_record(&self.root.join(record), reason))
    }

    fn write_record(&self, name: &str, text: &str) -> io::Result<()> {
        let mut stage = NamedTempFile::new_in(&self.root)?;
        io::Write::write_all(&mut stage, text.as_bytes())?;
        stage.as_file().sync_all()?;
        crate::replace::persist(stage, &self.root.join(name))
    }
}

/// Unpacks the files under the zip's single top-level directory `root` into
/// `destination`. `installed` is where they end up, for the path length check.
fn unpack(archive: File, root: &str, destination: &Path, installed: &Path) -> io::Result<()> {
    let mut zip = zip::ZipArchive::new(archive).map_err(zip_error)?;
    if zip.len() > MAX_ENTRIES {
        return Err(invalid("the archive exceeds the extraction limits"));
    }
    let mut paths = BTreeSet::new();
    let mut bytes = 0u64;
    for index in 0..zip.len() {
        let mut entry = zip.by_index(index).map_err(zip_error)?;
        if entry.encrypted() || entry.is_symlink() {
            return Err(invalid("the archive contains an unsupported entry"));
        }
        let name = entry.name().map_err(zip_error)?.into_owned();
        let Some(path) = entry_path(&name, root)? else {
            continue;
        };
        let key = path.to_string_lossy().to_ascii_lowercase();
        if !paths.insert(key) {
            return Err(invalid("the archive contains a duplicate path"));
        }
        let length = path_length(&installed.join(&path));
        if length > MAX_PATH {
            return Err(invalid(format!(
                "PHP's files would sit deeper than Windows build tools open: {length} characters, over {MAX_PATH}. Set RIPHT_BUILD_STORE to a shorter directory."
            )));
        }
        let output = destination.join(&path);
        if entry.is_dir() {
            fs::create_dir_all(output)?;
            continue;
        }
        let size = entry.size();
        bytes = bytes.saturating_add(size);
        if bytes > MAX_BYTES {
            return Err(invalid("the archive exceeds the extraction limits"));
        }
        fs::create_dir_all(
            output
                .parent()
                .expect("an archive file is below the extraction root"),
        )?;
        let mut file = File::create_new(&output)?;
        if io::copy(&mut (&mut entry).take(size + 1), &mut file)? != size {
            return Err(invalid(
                "an archive file's size does not match its contents",
            ));
        }
    }
    Ok(())
}

/// The path of the zip entry `name` below its top-level directory `root`, or
/// `None` for `root` itself. A name Windows would read as another file is refused:
/// a drive, a stream (`a:b`), a device (`CON`), or a component it trims (`a.`).
fn entry_path(name: &str, root: &str) -> io::Result<Option<PathBuf>> {
    let refused = || invalid(format!("the archive contains an invalid path: {name}"));
    let mut components = name.strip_suffix('/').unwrap_or(name).split('/');
    if components.next() != Some(root) {
        return Err(invalid("the archive has an unexpected top-level directory"));
    }
    let mut path = PathBuf::new();
    for component in components {
        let stem = component
            .split('.')
            .next()
            .unwrap_or("")
            .trim_end_matches(' ')
            .to_ascii_uppercase();
        let port = stem
            .strip_prefix("COM")
            .or_else(|| stem.strip_prefix("LPT"))
            .is_some_and(|number| {
                let mut digits = number.chars();
                digits
                    .next()
                    .is_some_and(|digit| digit.is_ascii_digit() || "¹²³".contains(digit))
                    && digits.next().is_none()
            });
        let device = RESERVED_NAMES.contains(&stem.as_str()) || port;
        if component.is_empty()
            || component == "."
            || component == ".."
            || component.ends_with(['.', ' '])
            || component
                .chars()
                .any(|character| character < ' ' || "\\:*?\"<>|".contains(character))
            || device
        {
            return Err(refused());
        }
        path.push(component);
    }
    Ok((!path.as_os_str().is_empty()).then_some(path))
}

/// Moves the unpacked stage into place.
#[cfg(not(windows))]
fn rename(stage: &Path, generation: &Path) -> io::Result<()> {
    fs::rename(stage, generation)
}

/// Moves the unpacked stage into place. Windows refuses to rename a directory
/// while a virus scanner holds a file in it, so the move is tried again for up
/// to two seconds.
#[cfg(windows)]
fn rename(stage: &Path, generation: &Path) -> io::Result<()> {
    for _ in 0..20 {
        match fs::rename(stage, generation) {
            Err(error) if crate::replace::is_held_open(&error) => {
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            result => return result,
        }
    }
    fs::rename(stage, generation)
}

/// A path's length as Windows counts it, in UTF-16 units.
fn path_length(path: &Path) -> usize {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;

        path.as_os_str().encode_wide().count()
    }
    #[cfg(not(windows))]
    {
        path.as_os_str().len()
    }
}

fn zip_error(error: zip::result::ZipError) -> io::Error {
    invalid(format!("the archive is invalid: {error}"))
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

#[cfg(test)]
mod tests {
    use std::io::{Seek, Write};

    use zip::write::SimpleFileOptions;

    use super::*;

    const ORIGIN_ZIP: &str = "ripht-prefix-0.4.0-php8.5.14-windows-x86_64.zip";
    const ROOT: &str = "ripht-prefix-0.4.0-php8.5.14-windows-x86_64";

    fn has_library(prefix: &Path) -> Result<(), String> {
        prefix
            .join("lib/php8embed.lib")
            .is_file()
            .then_some(())
            .ok_or_else(|| "no lib/php8embed.lib".to_owned())
    }

    fn id(digit: char) -> BuildId {
        BuildId::parse(digit.to_string().repeat(64)).unwrap()
    }

    fn archive(entries: &[(&str, &[u8])]) -> File {
        let mut file = tempfile::tempfile().unwrap();
        let mut writer = zip::ZipWriter::new(&mut file);
        for (name, contents) in entries {
            if name.ends_with('/') {
                writer
                    .add_directory(*name, SimpleFileOptions::default())
                    .unwrap();
            } else {
                writer
                    .start_file(*name, SimpleFileOptions::default())
                    .unwrap();
                writer.write_all(contents).unwrap();
            }
        }
        writer.finish().unwrap();
        file.rewind().unwrap();
        file
    }

    fn prefix_zip() -> File {
        archive(&[
            (&format!("{ROOT}/"), b""),
            (&format!("{ROOT}/lib/php8embed.lib"), b"library"),
            (&format!("{ROOT}/include/php/main/php_version.h"), b"header"),
        ])
    }

    #[test]
    fn an_installed_prefix_is_unpacked_under_its_id() {
        let root = tempfile::tempdir().unwrap();
        let store = PrefixStore::open(root.path(), has_library).unwrap();

        store.install(prefix_zip(), &id('a'), ORIGIN_ZIP).unwrap();

        let prefix = store.prefix(&id('a'));
        assert_eq!(
            fs::read(prefix.join("lib/php8embed.lib")).unwrap(),
            b"library"
        );
        assert!(prefix.join("include/php/main/php_version.h").is_file());
        assert_eq!(
            fs::read_to_string(
                root.path()
                    .join("generations")
                    .join("a".repeat(64))
                    .join(ORIGIN)
            )
            .unwrap(),
            format!("{}  {ORIGIN_ZIP}\n", "a".repeat(64))
        );
        assert!(store.is_ready(&id('a')));
    }

    #[test]
    fn a_broken_build_is_unpacked_again() {
        let root = tempfile::tempdir().unwrap();
        let store = PrefixStore::open(root.path(), has_library).unwrap();
        store.install(prefix_zip(), &id('a'), ORIGIN_ZIP).unwrap();
        fs::remove_file(store.prefix(&id('a')).join("lib/php8embed.lib")).unwrap();

        store.install(prefix_zip(), &id('a'), ORIGIN_ZIP).unwrap();

        assert!(store.is_ready(&id('a')));
    }

    #[test]
    fn a_prefix_the_validator_refuses_is_not_installed() {
        let root = tempfile::tempdir().unwrap();
        let store = PrefixStore::open(root.path(), has_library).unwrap();
        let zip = archive(&[(&format!("{ROOT}/include/php/main/php_version.h"), b"header")]);

        let error = store.install(zip, &id('a'), ORIGIN_ZIP).unwrap_err();

        assert!(
            error.to_string().contains("no lib/php8embed.lib"),
            "{error}"
        );
        assert!(
            !root
                .path()
                .join("generations")
                .join("a".repeat(64))
                .exists()
        );
        assert_eq!(
            fs::read_dir(root.path().join("generations"))
                .unwrap()
                .count(),
            0
        );
    }

    #[test]
    fn names_and_the_default_are_recorded() {
        let root = tempfile::tempdir().unwrap();
        let store = PrefixStore::open(root.path(), has_library).unwrap();
        let name = BuildName::parse("8.5.14").unwrap();
        let selection = BuildSelection {
            name: name.clone(),
            build_id: id('a'),
        };

        store.name(&name, &id('b')).unwrap();
        store.name(&name, &id('a')).unwrap();
        store.select(&selection).unwrap();

        assert_eq!(store.names().unwrap(), BuildNames::from([(name, id('a'))]));
        assert_eq!(store.default_build().unwrap(), Some(selection));
    }

    #[test]
    fn a_store_with_macos_or_linux_builds_is_refused() {
        let root = tempfile::tempdir().unwrap();
        let generation = root.path().join("generations").join("a".repeat(64));
        fs::create_dir_all(&generation).unwrap();
        fs::write(generation.join("ripht-runtime.json"), "{}").unwrap();

        let error = PrefixStore::open(root.path(), has_library).err().unwrap();

        assert!(
            error.to_string().contains("made on macOS or Linux"),
            "{error}"
        );
    }

    #[test]
    fn entry_paths_windows_would_misread_are_refused() {
        for name in [
            "other-root/lib/php8embed.lib",
            "ripht-prefix-0.4.0-php8.5.14-windows-x86_64/../x",
            "ripht-prefix-0.4.0-php8.5.14-windows-x86_64/lib/a:b",
            "ripht-prefix-0.4.0-php8.5.14-windows-x86_64/CON.txt",
            "ripht-prefix-0.4.0-php8.5.14-windows-x86_64/lib/com1",
            "ripht-prefix-0.4.0-php8.5.14-windows-x86_64/lib./x",
            "ripht-prefix-0.4.0-php8.5.14-windows-x86_64/lib /x",
            "ripht-prefix-0.4.0-php8.5.14-windows-x86_64/lib\\x",
            "ripht-prefix-0.4.0-php8.5.14-windows-x86_64//x",
            "ripht-prefix-0.4.0-php8.5.14-windows-x86_64/CON .txt",
            "ripht-prefix-0.4.0-php8.5.14-windows-x86_64/lib/LPT¹",
            "ripht-prefix-0.4.0-php8.5.14-windows-x86_64/conout$",
        ] {
            assert!(entry_path(name, ROOT).is_err(), "{name} was accepted");
        }
        assert_eq!(
            entry_path(&format!("{ROOT}/include/php/main/php_version.h"), ROOT).unwrap(),
            Some(PathBuf::from("include/php/main/php_version.h"))
        );
        assert_eq!(entry_path(&format!("{ROOT}/"), ROOT).unwrap(), None);
    }

    #[test]
    fn a_duplicate_path_is_refused() {
        let root = tempfile::tempdir().unwrap();
        let store = PrefixStore::open(root.path(), has_library).unwrap();
        let zip = archive(&[
            (&format!("{ROOT}/lib/php8embed.lib"), b"one"),
            (&format!("{ROOT}/LIB/php8embed.lib"), b"two"),
        ]);

        let error = store.install(zip, &id('a'), ORIGIN_ZIP).unwrap_err();

        assert!(error.to_string().contains("duplicate"), "{error}");
    }

    #[test]
    fn a_damaged_record_is_named() {
        let root = tempfile::tempdir().unwrap();
        let store = PrefixStore::open(root.path(), has_library).unwrap();

        for (record, reason) in [
            (
                &b"'8.5.14' =\n"[..],
                "TOML parse error at line 1, column 11: ",
            ),
            (b"'8.5.14' = 3\n", "expected a build ID. "),
            (b"\xff", "stream did not contain valid UTF-8. "),
        ] {
            fs::write(root.path().join(NAMES_FILE), record).unwrap();
            let error = store.names().unwrap_err().to_string();
            let start = format!(
                "The list of your PHP builds in '{}' is damaged: {reason}",
                php_path(&root.path().join(NAMES_FILE)).display()
            );
            assert!(error.starts_with(&start), "{error}");
        }

        fs::write(root.path().join(SELECTION_FILE), "name = 3\n").unwrap();
        let error = store.default_build().unwrap_err().to_string();
        assert!(
            error.starts_with("The record of your default PHP build in '"),
            "{error}"
        );
    }

    #[test]
    fn device_like_names_that_are_files_are_accepted() {
        for name in ["lib/com10.h", "lib/auxiliary", "lib/console.h"] {
            assert_eq!(
                entry_path(&format!("{ROOT}/{name}"), ROOT).unwrap(),
                Some(PathBuf::from(name))
            );
        }
    }

    #[test]
    fn a_symlink_entry_is_refused() {
        let root = tempfile::tempdir().unwrap();
        let store = PrefixStore::open(root.path(), has_library).unwrap();
        let mut file = tempfile::tempfile().unwrap();
        let mut writer = zip::ZipWriter::new(&mut file);
        writer
            .add_symlink(
                format!("{ROOT}/lib/php8embed.lib"),
                "../../outside",
                SimpleFileOptions::default(),
            )
            .unwrap();
        writer.finish().unwrap();
        file.rewind().unwrap();

        let error = store.install(file, &id('a'), ORIGIN_ZIP).unwrap_err();

        assert!(error.to_string().contains("unsupported entry"), "{error}");
    }

    #[test]
    fn files_deeper_than_windows_tools_open_are_refused() {
        let destination = tempfile::tempdir().unwrap();
        let installed = Path::new("C:/").join("store".repeat(50));

        let error = unpack(prefix_zip(), ROOT, destination.path(), &installed).unwrap_err();

        assert!(error.to_string().contains("RIPHT_BUILD_STORE"), "{error}");
    }
}
