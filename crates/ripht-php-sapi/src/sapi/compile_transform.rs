//! Compile transforms: Rust that sees every PHP file before PHP compiles it.
//!
//! `csrc/ripht_compile_transform.c` hands each file's source to
//! [`ripht_transform_source`] and compiles, or throws, what comes back.

use std::fmt;
use std::os::raw::{c_char, c_void};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::Path;
use std::sync::Arc;

use super::server_vars::path_from_bytes;
use super::{RESOLVED_CONFIG, forget_panic_or_else};

/// Rewrites or rejects a PHP file's source when PHP compiles the file.
///
/// Register one with
/// [`SapiConfig::compile_transform`](crate::SapiConfig::compile_transform). It
/// runs for the script, for everything `include` and `require` load, for the
/// files inside a phar, and for an `opcache.preload` script and the files it
/// loads. Code that PHP compiles from a string (`eval`, `php -r`) never reaches
/// it.
///
/// OPcache stores the transformed file, so a cached file runs without another
/// call.
///
/// # Examples
///
/// ```no_run
/// use std::path::Path;
///
/// use ripht_php_sapi::{CompileTransform, Compiled, Engine, SapiConfig};
///
/// struct NoShortTags;
///
/// impl CompileTransform for NoShortTags {
///     fn name(&self) -> &str {
///         "no-short-tags"
///     }
///
///     fn cache_key(&self) -> String {
///         "1".into()
///     }
///
///     fn transform(&self, _path: &Path, source: &[u8]) -> Compiled {
///         let short = source
///             .split(|byte| *byte == b'\n')
///             .position(|line| line.starts_with(b"<? "));
///
///         match short {
///             Some(index) => Compiled::Rejected {
///                 line: index as u32 + 1,
///                 message: "write <?php, not <?".to_owned(),
///             },
///             None => Compiled::Unchanged,
///         }
///     }
/// }
///
/// Engine::configure(SapiConfig::new().compile_transform(NoShortTags))
///     .expect("configure before the first start or execution");
/// ```
pub trait CompileTransform: Send + Sync {
    /// The name its errors start with.
    fn name(&self) -> &str;

    /// Text that changes whenever the same source would come out differently.
    ///
    /// `"1".into()` will do for a transform without settings; change it with the
    /// code. Put settings in it: `format!("1 {}", self.prefix)`.
    ///
    /// Processes share compiled files through OPcache's file cache and, on
    /// Windows, through the shared memory its workers attach to. Both keep files
    /// compiled under another name or key apart. Under the same one, PHP goes on
    /// running the old output.
    fn cache_key(&self) -> String;

    /// Decides what PHP compiles for the file at `path`.
    ///
    /// `path` is the one PHP reports as `__FILE__`. `source` is the whole file,
    /// in whatever encoding it was written in.
    ///
    /// The call runs on the thread that runs PHP, in the middle of the request
    /// that loads the file, so it cannot run PHP itself. A panic rejects the
    /// file.
    fn transform(&self, path: &Path, source: &[u8]) -> Compiled;
}

/// What a [`CompileTransform`] decided about one file.
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum Compiled {
    /// PHP compiles the source it was given.
    Unchanged,
    /// PHP compiles this source instead.
    ///
    /// Every statement has to stay on its line, since errors, stack traces and
    /// `__LINE__` count lines in this source. One with another number of lines
    /// is rejected. `__COMPILER_HALT_OFFSET__` counts bytes in it too, so a file
    /// that reads its own data after `__halt_compiler()` needs a rewrite of the
    /// same length.
    ///
    /// When PHP cannot parse it, the `ParseError` names the transform. PHP's
    /// other compile errors, such as a function declared twice, do not.
    Source(Vec<u8>),
    /// PHP throws a `CompileError` for the file at this line, with the
    /// transform's name before the message.
    ///
    /// `include` throws it where the caller can catch it. For the script itself
    /// it is a fatal error.
    Rejected {
        /// The line, counted from 1. PHP reports 0 as line 1.
        line: u32,
        /// What the error says.
        message: String,
    },
}

/// A configured transform, with its name and cache key read once.
#[derive(Clone)]
struct Registered {
    name: String,
    cache_key: String,
    transform: Arc<dyn CompileTransform>,
}

impl fmt::Display for Registered {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}@{}", self.name, self.cache_key)
    }
}

/// The configured transforms, in the order they run.
#[derive(Clone, Default)]
pub(crate) struct CompileTransforms(Vec<Registered>);

impl fmt::Debug for CompileTransforms {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_list()
            .entries(
                self.0
                    .iter()
                    .map(Registered::to_string),
            )
            .finish()
    }
}

/// What the transforms together made of one file.
enum Transformed {
    Unchanged,
    Rewritten { source: Vec<u8>, by: String },
    Rejected { line: u32, message: String },
}

impl CompileTransforms {
    pub(crate) fn push(&mut self, transform: impl CompileTransform + 'static) {
        self.0.push(Registered {
            name: transform.name().to_owned(),
            cache_key: transform.cache_key(),
            transform: Arc::new(transform),
        });
    }

    /// Every transform's `name@cache_key` in order, with a NUL between them, or
    /// `None` without a transform. A backslash marks an `@` or a NUL that is
    /// part of a name or a key.
    pub(crate) fn identity(&self) -> Option<String> {
        let escaped = |text: &str| {
            text.replace('\\', r"\\")
                .replace('@', r"\@")
                .replace('\0', r"\0")
        };
        let identities = self
            .0
            .iter()
            .map(|transform| {
                let name = escaped(&transform.name);
                let cache_key = escaped(&transform.cache_key);
                format!("{name}@{cache_key}")
            })
            .collect::<Vec<_>>();

        (!identities.is_empty()).then(|| identities.join("\0"))
    }

    /// Runs each transform on the source the one before it returned.
    fn transform(&self, path: &Path, source: &[u8]) -> Transformed {
        let mut rewritten: Option<Vec<u8>> = None;
        let mut by = Vec::new();

        for Registered {
            name, transform, ..
        } in &self.0
        {
            let current = rewritten
                .as_deref()
                .unwrap_or(source);
            let compiled = forget_panic_or_else(
                catch_unwind(AssertUnwindSafe(|| {
                    transform.transform(path, current)
                })),
                || Compiled::Rejected {
                    line: 1,
                    message: "the transform panicked".to_owned(),
                },
            );
            let next = match compiled {
                Compiled::Unchanged => continue,
                Compiled::Source(source) => source,
                Compiled::Rejected { line, message } => {
                    return Transformed::Rejected {
                        line: line.max(1),
                        message: format!("{name}: {message}"),
                    };
                }
            };

            let (before, after) = (line_count(current), line_count(&next));
            if before != after {
                return Transformed::Rejected {
                    line: 1,
                    message: format!(
                        "{name}: the transform changed the number of lines from {before} to {after}"
                    ),
                };
            }
            by.push(name.as_str());
            rewritten = Some(next);
        }

        match rewritten {
            Some(source) => Transformed::Rewritten {
                source,
                by: by.join(", "),
            },
            None => Transformed::Unchanged,
        }
    }
}

/// What C reads of a [`Transformed`] file (`csrc/ripht_compile_transform.c`):
/// a null `by` means the file is rejected.
#[repr(C)]
struct TransformedFile {
    text: *const c_char,
    text_len: usize,
    by: *const c_char,
    by_len: usize,
    line: u32,
}

/// The configured transforms' names and cache keys, or null without one; read
/// before any module starts and again in MINIT.
#[unsafe(no_mangle)]
unsafe extern "C" fn ripht_compile_transform_identity(
    len: *mut usize,
) -> *const c_char {
    let identity = RESOLVED_CONFIG
        .get()
        .and_then(|config| {
            config
                .compile_transform_identity
                .as_deref()
        });
    let Some(identity) = identity else {
        return std::ptr::null();
    };

    // SAFETY: C passes a pointer to its own local.
    unsafe { *len = identity.len() };

    identity.as_ptr().cast()
}

/// Runs the transforms on one file. Null when PHP compiles the source as it is;
/// otherwise `file` points into the returned value, which C releases with
/// [`ripht_transformed_release`].
#[unsafe(no_mangle)]
unsafe extern "C" fn ripht_transform_source(
    path: *const c_char,
    path_len: usize,
    source: *const c_char,
    source_len: usize,
    file: *mut TransformedFile,
) -> *mut c_void {
    let Some(config) = RESOLVED_CONFIG.get() else {
        return std::ptr::null_mut();
    };
    // SAFETY: C passes the file handle's own path and buffer with their
    // lengths; both outlive this call and nothing changes them during it.
    let (path, source) = unsafe {
        (
            std::slice::from_raw_parts(path.cast::<u8>(), path_len),
            std::slice::from_raw_parts(source.cast::<u8>(), source_len),
        )
    };

    let transformed = Box::new(
        config
            .compile_transforms
            .transform(&path_from_bytes(path), source),
    );
    let view = match &*transformed {
        Transformed::Unchanged => return std::ptr::null_mut(),
        Transformed::Rewritten { source, by } => TransformedFile {
            text: source.as_ptr().cast(),
            text_len: source.len(),
            by: by.as_ptr().cast(),
            by_len: by.len(),
            line: 0,
        },
        Transformed::Rejected { line, message } => TransformedFile {
            text: message.as_ptr().cast(),
            text_len: message.len(),
            by: std::ptr::null(),
            by_len: 0,
            line: *line,
        },
    };

    // SAFETY: C passes a pointer to its own local.
    unsafe { file.write(view) };

    Box::into_raw(transformed).cast()
}

/// Releases what [`ripht_transform_source`] returned.
#[unsafe(no_mangle)]
unsafe extern "C" fn ripht_transformed_release(transformed: *mut c_void) {
    // SAFETY: C passes each non-null value from `ripht_transform_source` back
    // exactly once.
    drop(unsafe { Box::from_raw(transformed.cast::<Transformed>()) });
}

/// Lines as PHP's scanner counts them: `\n`, `\r\n` and a lone `\r` each end one.
fn line_count(source: &[u8]) -> usize {
    let breaks = memchr::memchr2_iter(b'\n', b'\r', source)
        .filter(|&at| source[at] == b'\n' || source.get(at + 1) != Some(&b'\n'))
        .count();

    breaks + 1
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_line_ending_php_knows_ends_one_line() {
        assert_eq!(line_count(b""), 1);
        assert_eq!(line_count(b"a\nb"), 2);
        assert_eq!(line_count(b"a\r\nb\r\n"), 3);
        assert_eq!(line_count(b"a\rb\r\rc"), 4);
    }

    struct Named(&'static str, &'static str);

    impl CompileTransform for Named {
        fn name(&self) -> &str {
            self.0
        }

        fn cache_key(&self) -> String {
            self.1.to_owned()
        }

        fn transform(&self, _path: &Path, _source: &[u8]) -> Compiled {
            Compiled::Unchanged
        }
    }

    #[test]
    fn different_transforms_have_different_identities() {
        let identity = |transforms: Vec<Named>| {
            let mut configured = CompileTransforms::default();
            for transform in transforms {
                configured.push(transform);
            }
            configured
                .identity()
                .expect("an identity")
        };

        let two = identity(vec![Named("a", "1"), Named("b", "2")]);
        assert_eq!(two, "a@1\0b@2");
        assert_ne!(two, identity(vec![Named("a", "1\0b@2")]));
        assert_ne!(
            identity(vec![Named("a@1", "2")]),
            identity(vec![Named("a", "1@2")])
        );
    }
}
