//! Content-addressed extraction of application bundles.

use std::io::Read;
use std::path::{Path, PathBuf};

use super::ApplicationBundleLimits;
use super::error::ApplicationBundleError;
use super::id::ApplicationBundleId;
use super::manifest::ApplicationManifest;
#[cfg(unix)]
use super::trust::open_trusted_entry;
#[cfg(unix)]
use cap_std::fs::Dir;

/// A directory that holds extracted application bundles.
///
/// Each bundle is extracted once into `<root>/<identity>` and reused by every
/// later caller.
///
/// # Extraction
///
/// [`extract`](ApplicationCache::extract) writes into a private stage
/// directory, `<root>/.stage-<name>`, guarded by a sidecar lock file,
/// `<root>/.stage-<name>.lock`, that holds an exclusive `flock` for as long as
/// the extractor lives. It then checks the extracted tree against the manifest:
/// the canonical tree digest, the file count, and the entrypoint. Only then does
/// it rename the stage to `<root>/<identity>` without replacing anything. An
/// extractor that loses that race removes its own stage and reuses the winner's
/// directory, so concurrent extractors of one bundle converge on one directory.
///
/// A killed extractor leaves only its `.stage-*` directory and lock file, never
/// a directory under the identity's name. The next extraction, or
/// [`remove_orphaned_stages`](ApplicationCache::remove_orphaned_stages),
/// removes it: a stage whose lock can be taken has no live owner. A stage whose
/// lock is held is never touched.
///
/// A directory that already carries the identity's name is trusted and nothing
/// is re-read unless the caller asks with [`verify`](ApplicationCache::verify).
/// "Trusted" is conditional on the directory being private to the effective
/// user; see the next section.
///
/// # The root must be private
///
/// A cache hit serves whatever directory carries the identity's name, and the
/// identity is the public SHA-256 of the archive. On a root that another local
/// user can write into, that user could plant `<root>/<identity>/` first and
/// have the application they chose executed by the next caller. To close that:
///
/// - [`open`](ApplicationCache::open) creates a missing root with mode `0700`
///   and refuses an existing root, following symlinks, that is not owned by the
///   effective user or that group or others can write
///   ([`ApplicationBundleError::CacheRootUntrusted`]).
/// - Every cache hit `lstat`s the entry, without following symlinks, opens it,
///   and compares the open back against the `lstat` by device and inode
///   before trusting it: owned by the effective user, writable by neither
///   group nor others, and the same directory that was checked
///   ([`ApplicationBundleError::CacheEntryUntrusted`],
///   [`ApplicationBundleError::CacheEntryChanged`]).
///
/// Do not point two users at one root. Give each user a root under a directory
/// only that user can enter, such as a per-user data directory.
///
/// # The extracted tree is writable
///
/// The extracted directory is not frozen. Application state written into it
/// changes a content-addressed directory and makes `verify` fail. Keep state in
/// a data directory outside the cache.
///
/// # Limits
///
/// - Stage locks are `flock` sidecar files. Network filesystems that do not
///   implement `flock` faithfully are not detected; keep the cache root on a
///   local filesystem.
/// - Extraction does not `fsync`. A killed process never publishes a partial
///   tree, but power loss after publication can leave truncated files under a
///   final name; `verify` detects that.
/// - The cache resolves no default location. The caller passes the root, or a
///   preferred root and a fallback for
///   [`open_with_fallback`](ApplicationCache::open_with_fallback).
#[derive(Clone, Debug)]
pub struct ApplicationCache {
    root: PathBuf,
    #[cfg(unix)]
    limits: ApplicationBundleLimits,
}

/// Whether an extraction created the bundle directory or found it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ExtractionDisposition {
    /// This call extracted the bundle and published its directory.
    Published,

    /// The directory already existed, either before this call or because
    /// another extractor published it first.
    Reused,
}

/// An extracted application bundle.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ExtractedApplication {
    root: PathBuf,
    id: ApplicationBundleId,
    disposition: ExtractionDisposition,
}

impl ExtractedApplication {
    /// The directory holding the application tree.
    ///
    /// The directory is writable and named by the bundle identity. Do not keep
    /// application state in it.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The identity of the bundle archive.
    pub fn id(&self) -> &ApplicationBundleId {
        &self.id
    }

    /// Whether this call published the directory or reused it.
    pub fn disposition(&self) -> ExtractionDisposition {
        self.disposition
    }
}

impl ApplicationCache {
    /// Opens the cache at `root`, creating the directory with mode `0700` when
    /// it is absent.
    ///
    /// The directory `root` resolves to must be owned by the effective user and
    /// writable by neither group nor others; see the type documentation.
    ///
    /// # Errors
    ///
    /// Returns [`ApplicationBundleError::CacheRoot`] when the directory cannot
    /// be created or new files cannot be written into it,
    /// [`ApplicationBundleError::CacheRootUntrusted`] when another user owns it
    /// or group or others can write to it, and
    /// [`ApplicationBundleError::UnsupportedPlatform`] off Unix.
    pub fn open(
        root: impl Into<PathBuf>,
        limits: ApplicationBundleLimits,
    ) -> Result<Self, ApplicationBundleError> {
        #[cfg(unix)]
        {
            let root = root.into();

            super::stage::prepare_root(&root)?;

            Ok(Self { root, limits })
        }

        #[cfg(not(unix))]
        {
            let _ = (root, limits);

            Err(ApplicationBundleError::UnsupportedPlatform)
        }
    }

    /// Opens the cache at `preferred`, or at `fallback` when `preferred` is
    /// read-only, untrusted, or otherwise unusable.
    ///
    /// The caller supplies both roots; this crate resolves no default location.
    /// [`ApplicationCache::root`] reports which one was chosen.
    ///
    /// # Errors
    ///
    /// Returns [`ApplicationBundleError::NoUsableCacheRoot`], carrying both
    /// failures, when neither root works, and [`ApplicationBundleError::UnsupportedPlatform`] off Unix.
    pub fn open_with_fallback(
        preferred: impl Into<PathBuf>,
        fallback: impl Into<PathBuf>,
        limits: ApplicationBundleLimits,
    ) -> Result<Self, ApplicationBundleError> {
        #[cfg(unix)]
        {
            let preferred = preferred.into();
            let fallback = fallback.into();

            match super::stage::prepare_root(&preferred) {
                Ok(()) => Ok(Self {
                    root: preferred,
                    limits,
                }),
                Err(preferred_cause) => match super::stage::prepare_root(&fallback) {
                    Ok(()) => Ok(Self {
                        root: fallback,
                        limits,
                    }),
                    Err(fallback_cause) => Err(ApplicationBundleError::NoUsableCacheRoot {
                        preferred: Box::new(preferred_cause),
                        fallback: Box::new(fallback_cause),
                    }),
                },
            }
        }

        #[cfg(not(unix))]
        {
            let _ = (preferred, fallback, limits);

            Err(ApplicationBundleError::UnsupportedPlatform)
        }
    }

    /// The cache root in use.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The directory a bundle with `id` is extracted to.
    pub fn path_of(&self, id: &ApplicationBundleId) -> PathBuf {
        self.root.join(id.as_str())
    }

    /// Extracts `archive` and publishes it under its own identity.
    ///
    /// The identity is only known after the whole archive has been read, so
    /// this always extracts into a stage first. A caller that knows the
    /// identity ahead of time should use [`ApplicationCache::extract_expecting`].
    ///
    /// # Errors
    ///
    /// Returns [`ApplicationBundleError::Tree`] for a hostile or malformed
    /// archive, a missing or misplaced manifest member, or an extracted tree
    /// whose digest differs from the manifest's, and the manifest errors for an
    /// invalid manifest. Nothing is published on any error.
    pub fn extract<R: Read>(
        &self,
        archive: R,
    ) -> Result<ExtractedApplication, ApplicationBundleError> {
        self.extract_with_manifest(archive)
            .map(|(application, _)| application)
    }

    /// Extracts an archive and returns the manifest validated during extraction.
    ///
    /// The manifest describes the archive whose identity names the extracted
    /// directory, including when an existing directory is reused.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`Self::extract`].
    pub fn extract_with_manifest<R: Read>(
        &self,
        archive: R,
    ) -> Result<(ExtractedApplication, ApplicationManifest), ApplicationBundleError> {
        self.extract_from(archive, None)
    }

    /// Extracts `archive` unless `id` is already published.
    ///
    /// A directory named `id` is trusted and returned without reading the
    /// archive. Otherwise the archive is extracted and its identity must equal
    /// `id`.
    ///
    /// # Errors
    ///
    /// As [`ApplicationCache::extract`], plus
    /// [`ApplicationBundleError::IdentityMismatch`] when the archive is not the
    /// bundle `id` names, and [`ApplicationBundleError::CacheEntryUntrusted`]
    /// when the directory named `id` is owned by another user or writable by
    /// group or others.
    pub fn extract_expecting<R: Read>(
        &self,
        id: &ApplicationBundleId,
        archive: R,
    ) -> Result<ExtractedApplication, ApplicationBundleError> {
        #[cfg(unix)]
        if is_published(&self.path_of(id))? {
            return Ok(self.application(id.clone(), ExtractionDisposition::Reused));
        }

        self.extract_from(archive, Some(id))
            .map(|(application, _)| application)
    }

    /// Re-reads the published tree of `id` and checks it against `manifest`.
    ///
    /// Opt-in: a cache hit is otherwise trusted by name. The check fails for
    /// a tree that was modified or truncated after publication.
    ///
    /// # Errors
    ///
    /// Returns [`ApplicationBundleError::Tree`] with a digest mismatch when the
    /// tree differs from the manifest, and
    /// [`ApplicationBundleError::EntrypointMissing`] when the entrypoint is
    /// gone.
    pub fn verify(
        &self,
        id: &ApplicationBundleId,
        manifest: &ApplicationManifest,
    ) -> Result<(), ApplicationBundleError> {
        #[cfg(unix)]
        {
            use crate::tree_identity::{TreeIdentityError, digest_directory};

            let path = self.path_of(id);
            let directory = require_directory(&path)?;
            let actual = digest_directory(&directory, &self.limits.tree_limits())?;

            if actual != manifest.tree_sha256() {
                return Err(TreeIdentityError::DigestMismatch {
                    expected: manifest.tree_sha256().to_owned(),
                    actual,
                }
                .into());
            }

            require_entrypoint_in(&directory, &path, manifest.entrypoint())
        }

        #[cfg(not(unix))]
        {
            let _ = (id, manifest);

            Err(ApplicationBundleError::UnsupportedPlatform)
        }
    }

    /// Removes the stages of extractors that no longer exist and returns how
    /// many were removed.
    ///
    /// Every extraction does this on a best-effort basis. A stage whose lock is
    /// held by a running extractor is never touched.
    ///
    /// # Errors
    ///
    /// Returns [`ApplicationBundleError::Io`] when the cache root cannot be
    /// read or a dead stage cannot be removed.
    pub fn remove_orphaned_stages(&self) -> Result<u64, ApplicationBundleError> {
        #[cfg(unix)]
        {
            super::stage::remove_orphans(&self.root)
        }

        #[cfg(not(unix))]
        {
            Err(ApplicationBundleError::UnsupportedPlatform)
        }
    }

    fn extract_from<R: Read>(
        &self,
        archive: R,
        expected: Option<&ApplicationBundleId>,
    ) -> Result<(ExtractedApplication, ApplicationManifest), ApplicationBundleError> {
        #[cfg(unix)]
        {
            use super::stage::{Stage, remove_orphans};

            // A sweep that fails must not stop an extraction.
            let _ = remove_orphans(&self.root);

            let stage = Stage::create(&self.root)?;

            match self.fill(&stage, archive, expected) {
                Ok((id, manifest)) => {
                    let application = self.publish(stage, id)?;
                    Ok((application, manifest))
                }
                Err(cause) => Err(discard_after(stage, cause)),
            }
        }

        #[cfg(not(unix))]
        {
            let _ = (archive, expected);

            Err(ApplicationBundleError::UnsupportedPlatform)
        }
    }

    #[cfg(unix)]
    fn application(
        &self,
        id: ApplicationBundleId,
        disposition: ExtractionDisposition,
    ) -> ExtractedApplication {
        ExtractedApplication {
            root: self.path_of(&id),
            id,
            disposition,
        }
    }

    /// Extracts into `stage` and checks everything the manifest promises.
    #[cfg(unix)]
    fn fill<R: Read>(
        &self,
        stage: &super::stage::Stage,
        archive: R,
        expected: Option<&ApplicationBundleId>,
    ) -> Result<(ApplicationBundleId, ApplicationManifest), ApplicationBundleError> {
        use crate::tree_identity::{LeadingSpec, extract_archive_with_leading};

        use super::manifest::{APPLICATION_MANIFEST_MEMBER, MAX_MANIFEST_BYTES};
        use super::stage::DigestReader;

        let mut reader = DigestReader::new(archive);
        let (manifest_bytes, tree) = extract_archive_with_leading(
            &mut reader,
            stage.path(),
            &self.limits.tree_limits(),
            &LeadingSpec {
                name: APPLICATION_MANIFEST_MEMBER,
                max_bytes: MAX_MANIFEST_BYTES,
            },
        )?;
        let manifest = ApplicationManifest::from_canonical_bytes(&manifest_bytes)?;

        tree.require_tree_sha256(manifest.tree_sha256())?;

        if tree.files != manifest.file_count() {
            return Err(ApplicationBundleError::ManifestFileCount {
                expected: manifest.file_count(),
                actual: tree.files,
            });
        }

        require_entrypoint(stage.path(), manifest.entrypoint())?;

        let id = reader.finish();

        match expected {
            Some(expected) if *expected != id => Err(ApplicationBundleError::IdentityMismatch {
                expected: expected.clone(),
                actual: id,
            }),
            _ => Ok((id, manifest)),
        }
    }

    /// Renames the finished stage to its identity without replacing anything.
    #[cfg(unix)]
    fn publish(
        &self,
        stage: super::stage::Stage,
        id: ApplicationBundleId,
    ) -> Result<ExtractedApplication, ApplicationBundleError> {
        use std::io;

        use crate::rename_noreplace::rename_directory_noreplace;

        let destination = self.path_of(&id);

        match rename_directory_noreplace(stage.path(), &destination) {
            Ok(()) => {
                stage.release();

                Ok(self.application(id, ExtractionDisposition::Published))
            }
            Err(source)
                if matches!(
                    source.kind(),
                    io::ErrorKind::AlreadyExists | io::ErrorKind::DirectoryNotEmpty
                ) =>
            {
                let stage_path = stage.path().to_path_buf();

                stage.discard().map_err(|source| {
                    ApplicationBundleError::io("remove stage", stage_path, source)
                })?;
                require_directory(&destination)?;

                Ok(self.application(id, ExtractionDisposition::Reused))
            }
            Err(source) => Err(discard_after(
                stage,
                ApplicationBundleError::io("publish", destination, source),
            )),
        }
    }
}

/// Removes `stage` after `cause` ended the extraction.
#[cfg(unix)]
fn discard_after(
    stage: super::stage::Stage,
    cause: ApplicationBundleError,
) -> ApplicationBundleError {
    match stage.discard() {
        Ok(()) => cause,
        Err(cleanup) => ApplicationBundleError::CleanupFailed {
            cause: Box::new(cause),
            cleanup,
        },
    }
}

/// Whether a bundle directory already sits at `path`.
///
/// A directory that another user owns, or that group or others can write, is
/// refused: a cache hit is served without re-reading it.
#[cfg(unix)]
fn is_published(path: &Path) -> Result<bool, ApplicationBundleError> {
    Ok(open_trusted_entry(path)?.is_some())
}

/// Opens the trusted directory at `path`, requiring one to be there.
///
/// The returned handle is the same open that decided trust, so a caller that
/// reads through it is reading the directory that was checked, not a later,
/// separate resolution of `path`.
#[cfg(unix)]
fn require_directory(path: &Path) -> Result<Dir, ApplicationBundleError> {
    open_trusted_entry(path)?.ok_or_else(|| {
        ApplicationBundleError::io(
            "inspect",
            path,
            std::io::Error::from(std::io::ErrorKind::NotFound),
        )
    })
}

/// Requires `entrypoint` to be a regular file under `root`.
#[cfg(unix)]
fn require_entrypoint(root: &Path, entrypoint: &str) -> Result<(), ApplicationBundleError> {
    use std::io;

    let path = root.join(entrypoint);

    match std::fs::symlink_metadata(&path) {
        Ok(metadata) if metadata.is_file() => Ok(()),
        Ok(_) => Err(ApplicationBundleError::EntrypointMissing {
            entrypoint: entrypoint.to_owned(),
        }),
        Err(source) if source.kind() == io::ErrorKind::NotFound => {
            Err(ApplicationBundleError::EntrypointMissing {
                entrypoint: entrypoint.to_owned(),
            })
        }
        Err(source) => Err(ApplicationBundleError::io("inspect", path, source)),
    }
}

/// Requires `entrypoint` to be a regular file in the already-opened `directory`.
///
/// Reads through `directory` instead of a fresh path resolution, so the file
/// this checks is the same directory [`require_directory`] already verified
/// is trusted. `root` names that directory only for the error path.
#[cfg(unix)]
fn require_entrypoint_in(
    directory: &Dir,
    root: &Path,
    entrypoint: &str,
) -> Result<(), ApplicationBundleError> {
    use std::io;

    match directory.symlink_metadata(entrypoint) {
        Ok(metadata) if metadata.is_file() => Ok(()),
        Ok(_) => Err(ApplicationBundleError::EntrypointMissing {
            entrypoint: entrypoint.to_owned(),
        }),
        Err(source) if source.kind() == io::ErrorKind::NotFound => {
            Err(ApplicationBundleError::EntrypointMissing {
                entrypoint: entrypoint.to_owned(),
            })
        }
        Err(source) => Err(ApplicationBundleError::io(
            "inspect",
            root.join(entrypoint),
            source,
        )),
    }
}
