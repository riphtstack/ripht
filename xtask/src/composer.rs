use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;
use std::process::Command;

use cargo_metadata::semver::Version;
use clap::Args;
use sha2::{Digest, Sha256};

use crate::DynResult;

const CRATE: &str = "crates/ripht-composer";
const SITE: &str = "https://getcomposer.org";
/// The line above each section of `LICENSES.txt`.
const RULE: &str =
    "================================================================================";

/// Compare the Composer in `ripht-composer` with Composer's newest release.
#[derive(Debug, Args)]
pub(crate) struct Composer {
    /// Fail when a newer 2.x release exists, and when `composer.phar` is not the one that Composer
    /// published and signed.
    #[arg(long)]
    check: bool,
    /// Replace the Composer in `ripht-composer` with the newest 2.x release.
    #[arg(long, conflicts_with = "check")]
    update: bool,
}

pub(crate) fn run(args: Composer) -> DynResult<()> {
    compare(&args, &crate::workspace_root()?.join(CRATE), SITE)
}

/// Runs the command for the crate in `crate_dir` and the releases on `site`.
fn compare(args: &Composer, crate_dir: &Path, site: &str) -> DynResult<()> {
    let source = fs::read_to_string(crate_dir.join("src/lib.rs"))?;
    let bundled = Version::parse(constant(&source, "VERSION")?)?;
    let versions = String::from_utf8(download(&format!("{site}/versions"))?)?;
    let newest = newest_release(&versions)
        .ok_or_else(|| format!("{site}/versions names no stable 2.x release"))?;
    println!("Composer {bundled} is in {CRATE}, and {newest} is the newest 2.x release");

    if args.check {
        ensure_published(crate_dir, site, &bundled)?;
        println!("{CRATE}/composer.phar has Composer's checksum and signature");
    }
    if newest <= bundled {
        return Ok(());
    }
    if args.update {
        update(crate_dir, site, &newest)?;
        println!("{CRATE} holds Composer {newest}");
    }
    if args.check {
        return Err(format!(
            "RIPHT_COMPOSER_STALE: Composer {newest} is released; run `cargo xtask composer --update`"
        )
        .into());
    }
    Ok(())
}

/// Fails unless the PHAR in `crate_dir` is Composer `release` as `site` publishes it.
fn ensure_published(crate_dir: &Path, site: &str, release: &Version) -> DynResult<()> {
    let phar = fs::read(crate_dir.join("composer.phar"))?;
    ensure_genuine(
        &phar,
        crate_dir,
        &format!("{site}/download/{release}/composer.phar"),
    )
    .map_err(|error| format!("{CRATE}/composer.phar is not Composer {release}: {error}").into())
}

/// Writes Composer `release` from `site` to `crate_dir`, once its checksum, signature, version and
/// licenses are checked.
fn update(crate_dir: &Path, site: &str, release: &Version) -> DynResult<()> {
    let url = format!("{site}/download/{release}/composer.phar");
    let phar = download(&url)?;
    ensure_genuine(&phar, crate_dir, &url)?;

    let files = phar_files(&phar)
        .ok_or_else(|| format!("{url} cannot be read: it is damaged or compressed"))?;
    if !text(&files, "src/Composer/Composer.php")?
        .contains(&format!("const VERSION = '{release}';"))
    {
        return Err(format!("{url} is not Composer {release}").into());
    }
    let licenses = fs::read_to_string(crate_dir.join("LICENSES.txt"))?;
    ensure_licenses(&files, &licenses)?;

    let source_path = crate_dir.join("src/lib.rs");
    let source = fs::read_to_string(&source_path)?;
    let updated = source
        .replace(constant(&source, "VERSION")?, &release.to_string())
        .replace(constant(&source, "SHA256")?, &sha256(&phar));
    fs::write(crate_dir.join("composer.phar"), &phar)?;
    fs::write(source_path, updated)?;
    Ok(())
}

/// Fails unless `phar` has the checksum and the signature that Composer publishes beside `url`.
fn ensure_genuine(phar: &[u8], crate_dir: &Path, url: &str) -> DynResult<()> {
    let checksum = sha256(phar);
    let published = String::from_utf8(download(&format!("{url}.sha256sum"))?)?;
    if published.split_whitespace().next() != Some(&checksum) {
        return Err(format!(
            "composer.phar has the SHA-256 {checksum}, but {url}.sha256sum has {}",
            published.trim()
        )
        .into());
    }
    let signature = download(&format!("{url}.sig"))?;
    ensure_signed(phar, &signature, &crate_dir.join("releases.pub"))
}

fn sha256(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

/// The value of the string constant `name` in Rust source.
fn constant<'a>(source: &'a str, name: &str) -> DynResult<&'a str> {
    let value = source
        .split_once(&format!("const {name}: &str = \""))
        .and_then(|(_, rest)| rest.split_once('"'));
    let (value, _) = value.ok_or_else(|| format!("{CRATE}/src/lib.rs has no constant {name}"))?;
    Ok(value)
}

fn download(url: &str) -> DynResult<Vec<u8>> {
    let output = Command::new("curl")
        .args(["-fsSL", "--max-time", "300", url])
        .output()?;
    if !output.status.success() {
        let error = String::from_utf8_lossy(&output.stderr);
        return Err(format!("curl {url} failed: {error}").into());
    }
    Ok(output.stdout)
}

/// The highest stable 2.x release in `https://getcomposer.org/versions`.
fn newest_release(versions: &str) -> Option<Version> {
    let versions: serde_json::Value = serde_json::from_str(versions).ok()?;
    versions["stable"]
        .as_array()?
        .iter()
        .filter_map(|release| Version::parse(release["version"].as_str()?).ok())
        .filter(|version| version.major == 2)
        .max()
}

/// Fails unless Composer's `.sig` file holds a signature of `phar` made with the private half of
/// `key`.
fn ensure_signed(phar: &[u8], signature: &[u8], key: &Path) -> DynResult<()> {
    let signature: serde_json::Value = serde_json::from_slice(signature)?;
    let encoded = signature["sha384"]
        .as_str()
        .ok_or("Composer's signature file holds no sha384 signature")?;

    let dir = tempfile::tempdir()?;
    fs::write(dir.path().join("composer.phar"), phar)?;
    fs::write(dir.path().join("encoded"), encoded)?;
    fs::copy(key, dir.path().join("releases.pub"))?;
    openssl(dir.path(), "base64 -d -A -in encoded -out signature")?;
    openssl(
        dir.path(),
        "dgst -sha384 -verify releases.pub -signature signature composer.phar",
    )
    .map_err(|error| format!("the signature of composer.phar is not Composer's: {error}").into())
}

/// Runs `openssl` in `dir` with `args`, which are separated by spaces.
fn openssl(dir: &Path, args: &str) -> DynResult<()> {
    let output = Command::new("openssl")
        .current_dir(dir)
        .args(args.split(' '))
        .output()
        .map_err(|error| {
            format!("cannot run `openssl`, which checks Composer's signature: {error}")
        })?;
    if !output.status.success() {
        return Err(format!(
            "openssl {args} failed: {}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
        .into());
    }
    Ok(())
}

/// Fails unless `licenses`, the text of `LICENSES.txt`, has the section of every package in the
/// PHAR and no other, and names every program and certificate list the PHAR holds. A section named
/// for a file in the PHAR is extra: the PHAR lacks that license text.
fn ensure_licenses(phar: &BTreeMap<&str, &[u8]>, licenses: &str) -> DynResult<()> {
    let present: BTreeMap<_, _> = licenses
        .split(&format!("{RULE}\n"))
        .skip(1)
        .filter_map(|section| section.trim_end().split_once('\n'))
        .filter(|(name, _)| !phar.contains_key(name))
        .collect();
    let needed = package_licenses(phar)?;

    let mut edits = String::new();
    for name in present.keys().filter(|name| !needed.contains_key(**name)) {
        edits.push_str(&format!("\nRemove the section {name}.\n"));
    }
    for (name, license) in &needed {
        if present.get(name.as_str()) != Some(&license.as_str()) {
            edits.push_str(&format!(
                "\nAdd or replace this section:\n\n{RULE}\n{name}\n{license}\n"
            ));
        }
    }

    let held: BTreeSet<_> = phar
        .keys()
        .copied()
        .filter(|path| may_have_own_license(path))
        .collect();
    let named: BTreeSet<_> = licenses
        .split_whitespace()
        .filter(|word| may_have_own_license(word))
        .collect();
    for path in held.difference(&named) {
        edits.push_str(&format!("\nName {path}, its source and its license.\n"));
    }
    for path in named.difference(&held) {
        edits.push_str(&format!("\nRemove the entry for {path}.\n"));
    }
    if edits.is_empty() {
        return Ok(());
    }
    Err(format!(
        "{CRATE}/LICENSES.txt does not match the licenses in the new composer.phar, so nothing was \
         updated. Edit it as below, check `license` in {CRATE}/Cargo.toml, and run this command \
         again.\n{edits}"
    )
    .into())
}

/// Whether `path` is a program, a library or a certificate list, which a package can take from
/// another project under another license.
fn may_have_own_license(path: &str) -> bool {
    let extensions = [".exe", ".dll", ".so", ".dylib", ".pem", ".crt"];
    extensions.iter().any(|extension| path.ends_with(extension))
}

/// The license identifier and text of Composer and of each package in its PHAR.
fn package_licenses(phar: &BTreeMap<&str, &[u8]>) -> DynResult<BTreeMap<String, String>> {
    let installed: serde_json::Value =
        serde_json::from_str(text(phar, "vendor/composer/installed.json")?)?;
    let packages = installed["packages"]
        .as_array()
        .ok_or("vendor/composer/installed.json lists no packages")?;

    let composer = format!("MIT\n\n{}", text(phar, "LICENSE")?.trim());
    let mut licenses = BTreeMap::from([("composer/composer".to_string(), composer)]);
    for package in packages {
        let name = package["name"].as_str().ok_or("a package has no name")?;
        let identifiers: Vec<_> = package["license"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|license| license.as_str())
            .collect();
        let directory = format!("vendor/{name}/");
        let mut license = identifiers.join(" OR ");
        let files = phar.keys().filter(|path| {
            path.strip_prefix(&directory)
                .is_some_and(|file| file.starts_with("LICENSE") && !file.contains('/'))
        });
        for file in files {
            license.push_str(&format!("\n\n{}", text(phar, file)?.trim()));
        }
        if !license.contains('\n') {
            return Err(format!("composer.phar holds no license text of {name}").into());
        }
        licenses.insert(name.to_string(), license);
    }
    Ok(licenses)
}

fn text<'a>(phar: &BTreeMap<&str, &'a [u8]>, path: &str) -> DynResult<&'a str> {
    let bytes = phar
        .get(path)
        .ok_or_else(|| format!("composer.phar holds no {path}"))?;
    Ok(std::str::from_utf8(bytes)?)
}

/// The files in an uncompressed PHAR by path. The format:
/// <https://www.php.net/manual/en/phar.fileformat.php>.
fn phar_files(phar: &[u8]) -> Option<BTreeMap<&str, &[u8]>> {
    const STUB_END: &[u8] = b"__HALT_COMPILER(); ?>\r\n";
    const COMPRESSED: u32 = 0xF000;

    let stub = phar
        .windows(STUB_END.len())
        .position(|bytes| bytes == STUB_END)?;
    let mut rest = &phar[stub + STUB_END.len()..];
    let _manifest_length = number(&mut rest)?;
    let count = number(&mut rest)?;
    let _api_version_and_flags = rest.split_off(..6)?;
    let _alias = sized(&mut rest)?;
    let _metadata = sized(&mut rest)?;

    let mut entries = Vec::new();
    for _ in 0..count {
        let path = std::str::from_utf8(sized(&mut rest)?).ok()?;
        let size = number(&mut rest)?;
        let _timestamp_stored_size_and_crc32 = rest.split_off(..12)?;
        let flags = number(&mut rest)?;
        let _metadata = sized(&mut rest)?;
        if flags & COMPRESSED != 0 {
            return None;
        }
        entries.push((path, size));
    }
    entries
        .into_iter()
        .map(|(path, size)| Some((path, rest.split_off(..size as usize)?)))
        .collect()
}

fn number(rest: &mut &[u8]) -> Option<u32> {
    let bytes = rest.split_off(..4)?;
    Some(u32::from_le_bytes(bytes.try_into().ok()?))
}

/// The bytes behind a length.
fn sized<'a>(rest: &mut &'a [u8]) -> Option<&'a [u8]> {
    let length = number(rest)?;
    rest.split_off(..length as usize)
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use tempfile::TempDir;

    use super::*;

    const OLD_SOURCE: &str = r#"
pub const VERSION: &str = "2.11.4";
const SHA256: &str = "0000";
"#;
    const LICENSES: &str = "Preamble.\n\n\
        ================================================================================\n\
        composer/composer\nMIT\n\nComposer's text\n\n\
        ================================================================================\n\
        cedar/cable\nBSD-3-Clause\n\nCable's text\n\n\
        ================================================================================\n\
        vendor/cedar/cable/roots.pem\nMPL-2.0\n\nMozilla's text\n";

    /// The files of Composer `version` with one package, whose license is `text`.
    fn composer(version: &str, text: &str) -> Vec<(&'static str, String)> {
        vec![
            (
                "src/Composer/Composer.php",
                format!("<?php\npublic const VERSION = '{version}';\n"),
            ),
            (
                "vendor/composer/installed.json",
                r#"{"packages":[{"name":"cedar/cable","license":["BSD-3-Clause"]}]}"#.to_string(),
            ),
            ("vendor/cedar/cable/LICENSE.txt", text.to_string()),
            ("vendor/cedar/cable/src/LICENSE", "code".to_string()),
            ("vendor/cedar/cable/roots.pem", "roots".to_string()),
            ("LICENSE", "\nComposer's text\n".to_string()),
        ]
    }

    /// A PHAR that holds `files` uncompressed.
    fn phar(files: &[(&str, String)]) -> Vec<u8> {
        let sized = |bytes: &[u8]| [&(bytes.len() as u32).to_le_bytes(), bytes].concat();
        let mut manifest = (files.len() as u32).to_le_bytes().to_vec();
        manifest.extend([0x11, 0, 0, 0, 1, 0]);
        manifest.extend(sized(b"composer.phar"));
        manifest.extend(sized(b""));
        for (name, text) in files {
            let size = (text.len() as u32).to_le_bytes();
            manifest.extend(sized(name.as_bytes()));
            manifest.extend([size, [0; 4], size, [0; 4], 0o644_u32.to_le_bytes()].concat());
            manifest.extend(sized(b""));
        }

        let mut phar = b"#!/usr/bin/env php\n<?php __HALT_COMPILER(); ?>\r\n".to_vec();
        phar.extend(sized(&manifest));
        for (_, text) in files {
            phar.extend(text.as_bytes());
        }
        phar.extend(b"signature");
        phar
    }

    /// The crate as it holds 2.11.4, beside a site that publishes 2.12.0.
    struct Release {
        root: TempDir,
    }

    impl Release {
        fn publish(phar: &[u8]) -> Self {
            let root = tempfile::tempdir().unwrap();
            let release = Self { root };
            let (crate_dir, download) = (release.crate_dir(), release.download());
            fs::create_dir_all(crate_dir.join("src")).unwrap();
            fs::create_dir_all(&download).unwrap();
            fs::write(crate_dir.join("src/lib.rs"), OLD_SOURCE).unwrap();
            fs::write(crate_dir.join("LICENSES.txt"), LICENSES).unwrap();
            fs::write(crate_dir.join("composer.phar"), "2.11.4").unwrap();
            let versions = r#"{"stable": [{"version": "2.12.0"}]}"#;
            fs::write(release.root.path().join("site/versions"), versions).unwrap();

            let path = download.join("composer.phar");
            fs::write(&path, phar).unwrap();
            let sum = format!("{:x}  composer.phar\n", Sha256::digest(phar));
            fs::write(download.join("composer.phar.sha256sum"), sum).unwrap();
            openssl(&crate_dir, "genrsa -out ../key.pem 2048").unwrap();
            openssl(&crate_dir, "rsa -in ../key.pem -pubout -out releases.pub").unwrap();
            release.sign(&path);
            release
        }

        fn crate_dir(&self) -> PathBuf {
            self.root.path().join("crate")
        }

        fn download(&self) -> PathBuf {
            self.root.path().join("site/download/2.12.0")
        }

        /// Publishes the signature of the file at `path`.
        fn sign(&self, path: &Path) {
            let dir = self.root.path();
            fs::copy(path, dir.join("signed")).unwrap();
            openssl(dir, "dgst -sha384 -sign key.pem -out signature signed").unwrap();
            openssl(dir, "base64 -A -in signature -out encoded").unwrap();
            let encoded = fs::read_to_string(dir.join("encoded")).unwrap();
            let json = format!(r#"{{"sha384":"{}"}}"#, encoded.trim());
            fs::write(self.download().join("composer.phar.sig"), json).unwrap();
        }

        fn site(&self) -> String {
            format!("file://{}", self.root.path().join("site").display())
        }

        fn update(&self) -> DynResult<()> {
            update(&self.crate_dir(), &self.site(), &Version::new(2, 12, 0))
        }

        /// Runs `cargo xtask composer --check` with `phar` as the crate's Composer 2.12.0.
        fn check(&self, phar: &[u8]) -> DynResult<()> {
            let crate_dir = self.crate_dir();
            let source = OLD_SOURCE.replace("2.11.4", "2.12.0");
            fs::write(crate_dir.join("src/lib.rs"), source).unwrap();
            fs::write(crate_dir.join("composer.phar"), phar).unwrap();
            let args = Composer {
                check: true,
                update: false,
            };
            compare(&args, &crate_dir, &self.site())
        }

        fn assert_refused(&self, reason: &str) {
            let error = self.update().unwrap_err().to_string();

            assert!(error.contains(reason), "{error}");
            let read = |path| fs::read_to_string(self.crate_dir().join(path)).unwrap();
            assert_eq!(read("src/lib.rs"), OLD_SOURCE);
            assert_eq!(read("composer.phar"), "2.11.4");
        }
    }

    #[test]
    fn an_update_writes_the_phar_its_version_and_its_checksum() {
        let phar = phar(&composer("2.12.0", "Cable's text\n"));
        let release = Release::publish(&phar);

        release.update().unwrap();

        let crate_dir = release.crate_dir();
        assert_eq!(fs::read(crate_dir.join("composer.phar")).unwrap(), phar);
        assert_eq!(
            fs::read_to_string(crate_dir.join("src/lib.rs")).unwrap(),
            OLD_SOURCE
                .replace("2.11.4", "2.12.0")
                .replace("0000", &format!("{:x}", Sha256::digest(&phar)))
        );
    }

    #[test]
    fn an_update_refuses_another_checksum() {
        let release = Release::publish(&phar(&composer("2.12.0", "Cable's text")));
        let sum = release.download().join("composer.phar.sha256sum");
        fs::write(sum, "1234  composer.phar\n").unwrap();

        release.assert_refused("1234");
    }

    #[test]
    fn an_update_refuses_a_signature_of_other_bytes() {
        let release = Release::publish(&phar(&composer("2.12.0", "Cable's text")));
        release.sign(&release.crate_dir().join("composer.phar"));

        release.assert_refused("signature");
    }

    #[test]
    fn the_crate_s_phar_is_the_one_that_composer_published_and_signed() {
        let genuine = phar(&composer("2.12.0", "Cable's text"));
        let release = Release::publish(&genuine);
        release.check(&genuine).unwrap();

        let error = release.check(b"another phar").unwrap_err().to_string();
        assert!(error.contains(&sha256(b"another phar")), "{error}");

        release.sign(&release.crate_dir().join("releases.pub"));
        let error = release.check(&genuine).unwrap_err().to_string();
        assert!(error.contains("the signature"), "{error}");
    }

    #[test]
    fn an_update_refuses_a_phar_of_another_version() {
        let release = Release::publish(&phar(&composer("2.11.4", "Cable's text")));

        release.assert_refused("is not Composer 2.12.0");
    }

    #[test]
    fn an_update_refuses_changed_licenses() {
        let release = Release::publish(&phar(&composer("2.12.0", "Another text")));

        release.assert_refused("Another text");
    }

    #[test]
    fn the_newest_release_is_the_highest_stable_2_x() {
        let versions = r#"{
            "stable": [{"version": "2.2.34"}, {"version": "2.12.0"}, {"version": "2.9.9"}, {"version": "3.0.0"}],
            "preview": [{"version": "2.13.0-RC1"}]
        }"#;

        assert_eq!(newest_release(versions), Some(Version::new(2, 12, 0)));
        for unusable in ["not json", "{}", r#"{"stable": [{"version": "3.0.0"}]}"#] {
            assert_eq!(newest_release(unusable), None, "{unusable}");
        }
    }

    #[test]
    fn the_license_file_covers_the_crates_phar() {
        let crate_dir = crate::workspace_root().unwrap().join(CRATE);
        let phar = fs::read(crate_dir.join("composer.phar")).unwrap();
        let files = phar_files(&phar).unwrap();
        let licenses = fs::read_to_string(crate_dir.join("LICENSES.txt")).unwrap();

        ensure_licenses(&files, &licenses).unwrap();

        assert!(files.contains_key("bin/composer"));
        // 30 packages, Composer, and the certificate list.
        assert_eq!(licenses.matches(RULE).count(), 32);
    }

    #[test]
    fn a_license_difference_names_what_to_edit() {
        let mut files = composer("2.12.0", "Cable's text");
        files[1].1 = r#"{"packages":[{"name":"pine/pump","license":["MIT","Apache-2.0"]}]}"#.into();
        files.push(("vendor/pine/pump/LICENSE", "Pump's text".into()));
        files.retain(|(name, _)| *name != "vendor/cedar/cable/roots.pem");
        let phar = phar(&files);

        let error = ensure_licenses(&phar_files(&phar).unwrap(), LICENSES).unwrap_err();

        let error = error.to_string();
        let added = format!("{RULE}\npine/pump\nMIT OR Apache-2.0\n\nPump's text\n");
        assert!(error.contains(&added), "{error}");
        for removed in ["cedar/cable", "vendor/cedar/cable/roots.pem"] {
            let edit = format!("Remove the section {removed}.\n");
            assert!(error.contains(&edit), "{error}");
        }
        assert!(
            error.contains("Remove the entry for vendor/cedar/cable/roots.pem.\n"),
            "{error}"
        );
        assert!(!error.contains("composer/composer\n"), "{error}");
    }

    #[test]
    fn a_program_that_the_license_file_does_not_name_is_refused() {
        for added in ["vendor/cedar/cable/bin/pump.exe", "res/roots.crt"] {
            let mut files = composer("2.12.0", "Cable's text");
            files.push((added, "program".into()));
            let phar = phar(&files);

            let error = ensure_licenses(&phar_files(&phar).unwrap(), LICENSES).unwrap_err();

            let edit = format!("Name {added}, its source and its license.\n");
            assert!(error.to_string().contains(&edit), "{error}");
        }
    }

    #[test]
    fn a_package_without_a_license_text_is_refused() {
        let mut files = composer("2.12.0", "Cable's text");
        files.retain(|(name, _)| *name != "vendor/cedar/cable/LICENSE.txt");
        let phar = phar(&files);

        let error = ensure_licenses(&phar_files(&phar).unwrap(), LICENSES).unwrap_err();

        assert!(error.to_string().contains("cedar/cable"), "{error}");
    }

    #[test]
    fn a_damaged_or_compressed_phar_is_not_read() {
        let whole = phar(&[("a.php", "text".to_string())]);
        assert_eq!(
            phar_files(&whole),
            Some(BTreeMap::from([("a.php", &b"text"[..])]))
        );

        let cut = whole.len() - "xt".len() - "signature".len();
        assert_eq!(phar_files(&whole[..cut]), None);
        assert_eq!(phar_files(b"<?php"), None);

        let mut compressed = whole.clone();
        let flags = whole.len() - "textsignature".len() - 8;
        compressed[flags + 1] |= 0x10;
        assert_eq!(phar_files(&compressed), None);
    }
}
