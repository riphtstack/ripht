//! Rust that rewrites or rejects an application's PHP files as PHP compiles
//! them.

use std::fmt;
use std::ops::Range;
use std::path::Path;
use std::sync::Arc;

use mago_text_edit::{ApplyResult, TextEdit, TextEditor, TextRange};
use ripht_php_sapi::{CompileTransform, Compiled, SapiConfig};

use crate::App;

/// Rewrites or rejects each of an application's PHP files when PHP compiles it.
///
/// Register it with [`App::transform`]. It sees the script, every file
/// `include` and `require` load, those under `vendor/` too, and an
/// `opcache.preload` script. Code that PHP compiles from a string, as `eval`
/// does, never reaches it. With OPcache on, a cached file runs without another
/// call.
///
/// A transform needs no PHP to test: give it a [`SourceFile`] and compare what
/// it returns.
///
/// # Examples
///
/// ```
/// use std::path::Path;
///
/// use ripht::{Edit, Rejection, SourceFile, Transform};
///
/// struct NoEval;
///
/// impl Transform for NoEval {
///     fn name(&self) -> &str {
///         "no-eval"
///     }
///
///     fn cache_key(&self) -> String {
///         "1".into()
///     }
///
///     fn transform(&self, file: &SourceFile<'_>) -> Result<Vec<Edit>, Rejection> {
///         // A byte search also finds `eval(` in comments and strings; a PHP parser does not.
///         let found = file.source().windows(5).position(|bytes| bytes == b"eval(");
///
///         match found {
///             Some(offset) => Err(Rejection::at(file.line_of(offset), "eval() is not allowed")),
///             None => Ok(Vec::new()),
///         }
///     }
/// }
///
/// let report = SourceFile::new(Path::new("src/Report.php"), b"<?php\neval($code);\n");
/// assert_eq!(
///     NoEval.transform(&report),
///     Err(Rejection::at(2, "eval() is not allowed"))
/// );
/// ```
pub trait Transform: Send + Sync {
    /// The name its errors start with, such as `no-eval`.
    fn name(&self) -> &str;

    /// Text that changes whenever the same file would come out differently.
    ///
    /// `"1".into()` will do for a transform without settings; change it with the
    /// code. Put settings in it: `format!("1 {}", self.prefix)`.
    ///
    /// Processes share compiled files through OPcache's file cache and, on
    /// Windows, through the shared memory its workers attach to. Both keep files
    /// compiled under another name or key apart. Under the same one, PHP goes on
    /// running the old output.
    ///
    /// A server compares names and keys too, and refuses a worker or a PHP child
    /// with others than its own. Hash settings longer than a few hundred bytes:
    /// a worker reports all names and keys in 4,096 bytes, and a PHP child
    /// receives them with the INI entries in 2,048.
    fn cache_key(&self) -> String;

    /// Returns the edits to make before PHP compiles `file`, none to leave it
    /// as it is, or a [`Rejection`].
    ///
    /// The call runs in the middle of the PHP request that loads the file, so it
    /// cannot run PHP itself. A panic rejects the file.
    ///
    /// When PHP cannot parse the edited file, the `ParseError` names the
    /// transform. PHP's other compile errors, such as a function declared twice,
    /// do not.
    fn transform(&self, file: &SourceFile<'_>) -> Result<Vec<Edit>, Rejection>;
}

/// A PHP file on its way to PHP's compiler.
#[derive(Clone, Copy, Debug)]
pub struct SourceFile<'a> {
    path: &'a Path,
    source: &'a [u8],
}

impl<'a> SourceFile<'a> {
    /// A file with this path and content.
    pub fn new(path: &'a Path, source: &'a [u8]) -> Self {
        Self { path, source }
    }

    /// The file's path, as PHP reports it in `__FILE__`.
    pub fn path(&self) -> &'a Path {
        self.path
    }

    /// The file's content, with the edits of the transforms before this one.
    pub fn source(&self) -> &'a [u8] {
        self.source
    }

    /// The content as text, or `None` when it is not UTF-8.
    pub fn text(&self) -> Option<&'a str> {
        std::str::from_utf8(self.source).ok()
    }

    /// The line of the byte at `offset`, counted from 1 as PHP counts lines.
    pub fn line_of(&self, offset: usize) -> u32 {
        line_breaks(self.source, 0..offset.min(self.source.len())) as u32 + 1
    }

    /// The content with `edits` made, or why they cannot be.
    fn edited(&self, edits: Vec<Edit>) -> Result<Vec<u8>, Rejection> {
        for edit in &edits {
            let Range { start, end } = edit.range;
            if start > end || end > self.source.len() {
                return Err(Rejection::at(
                    1,
                    format!(
                        "the transform edited bytes {start}..{end} of a file with {} bytes",
                        self.source.len()
                    ),
                ));
            }
            let (before, after) = (
                line_breaks(self.source, start..end),
                line_breaks(&edit.text, 0..edit.text.len()),
            );
            if before != after {
                return Err(Rejection::at(
                    self.line_of(start),
                    format!(
                        "the transform replaced {before} line breaks with {after}; \
                         an edit must keep every line where it is"
                    ),
                ));
            }
        }

        let edits = edits
            .into_iter()
            .map(|edit| {
                let range = TextRange::new(edit.range.start as u32, edit.range.end as u32);
                TextEdit::replace(range, edit.text)
            })
            .collect();
        let mut editor = TextEditor::new(self.source);
        match editor.apply_batch(edits, None::<fn(&[u8]) -> bool>) {
            ApplyResult::Applied => Ok(editor.finish()),
            _ => Err(Rejection::at(1, "the transform's edits overlap")),
        }
    }
}

/// The line breaks PHP counts in `range` of `source`: `\n`, `\r\n` and a lone
/// `\r`.
fn line_breaks(source: &[u8], range: Range<usize>) -> usize {
    range
        .filter(|&at| match source[at] {
            b'\n' => true,
            b'\r' => source.get(at + 1) != Some(&b'\n'),
            _ => false,
        })
        .count()
}

/// One replacement in a [`SourceFile`].
///
/// The edits of one file refer to the source the transform was given and may
/// not overlap. Each keeps its line breaks: replace three lines with one
/// statement and two empty lines, so that everything after it keeps the line
/// PHP reports. Several insertions at one offset end up in the order they were
/// returned in.
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub struct Edit {
    /// The bytes to replace; an empty range inserts.
    pub range: Range<usize>,
    /// What takes their place.
    pub text: Vec<u8>,
}

impl Edit {
    /// Puts `text` in place of the bytes in `range`.
    pub fn replace(range: Range<usize>, text: impl Into<Vec<u8>>) -> Self {
        Self {
            range,
            text: text.into(),
        }
    }
}

/// Why a [`Transform`] refuses a file.
///
/// PHP throws it as a `CompileError` for that file and line, with the
/// transform's name before the message. Code that includes the file can catch
/// it; for the script itself it is a fatal error.
#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error)]
#[error("line {line}: {message}")]
pub struct Rejection {
    line: u32,
    message: String,
}

impl Rejection {
    /// Refuses the file because of what is on `line`, counted from 1. Line 0
    /// becomes line 1.
    pub fn at(line: u32, message: impl Into<String>) -> Self {
        Self {
            line: line.max(1),
            message: message.into(),
        }
    }

    /// The line PHP reports, counted from 1.
    pub fn line(&self) -> u32 {
        self.line
    }

    /// Why the file is refused, without the transform's name.
    pub fn message(&self) -> &str {
        &self.message
    }
}

/// An application's transforms cannot apply to PHP in this process.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum TransformError {
    /// PHP in this process was configured at an earlier app request with other
    /// transforms.
    #[error(
        "PHP in this process compiles files with {}, and this app has {}; run apps with different transforms in separate processes",
        listed(engine),
        listed(app)
    )]
    DifferentTransforms {
        /// The name and cache key of each transform PHP was configured with.
        engine: Vec<String>,
        /// Those of the app's transforms.
        app: Vec<String>,
    },
    /// PHP in this process was configured or started before the app's transforms
    /// could apply to it.
    #[error(
        "PHP started before this app's transforms could apply; send the app's first request, or serve it, before anything else in the process configures or starts PHP"
    )]
    PhpAlreadyStarted,
    /// The selected host cannot run this application's transforms.
    #[error("serve this app with a linked worker to run its transforms")]
    LinkedWorkerRequired,
}

fn listed(transforms: &[String]) -> String {
    match transforms {
        [] => "no transforms".to_owned(),
        [transform] => format!("the transform {transform}"),
        transforms => format!("the transforms {}", transforms.join(", ")),
    }
}

/// An application's transform, as the engine calls it.
#[derive(Clone)]
pub(crate) struct AppTransform(Arc<dyn Transform>);

impl fmt::Display for AppTransform {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}@{}", self.0.name(), self.0.cache_key())
    }
}

impl fmt::Debug for AppTransform {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "AppTransform({self})")
    }
}

impl CompileTransform for AppTransform {
    fn name(&self) -> &str {
        self.0.name()
    }

    fn cache_key(&self) -> String {
        self.0.cache_key()
    }

    fn transform(&self, path: &Path, source: &[u8]) -> Compiled {
        let file = SourceFile::new(path, source);
        let edited = match self.0.transform(&file) {
            Ok(edits) if edits.is_empty() => return Compiled::Unchanged,
            Ok(edits) => file.edited(edits),
            Err(rejection) => Err(rejection),
        };

        match edited {
            Ok(source) => Compiled::Source(source),
            Err(Rejection { line, message }) => Compiled::Rejected { line, message },
        }
    }
}

/// The name and cache key of each transform, in the order they run.
pub(crate) fn identities(transforms: &[AppTransform]) -> Vec<String> {
    transforms.iter().map(AppTransform::to_string).collect()
}

/// What a linked worker and its server compare, empty without a transform.
#[cfg(feature = "serve")]
pub(crate) fn fingerprint(transforms: &[AppTransform]) -> String {
    match transforms {
        [] => String::new(),
        transforms => format!("transforms:{}", identities(transforms).join(",")),
    }
}

/// `config` with `transforms`, in their order.
pub(crate) fn apply(config: SapiConfig, transforms: &[AppTransform]) -> SapiConfig {
    transforms
        .iter()
        .cloned()
        .fold(config, SapiConfig::compile_transform)
}

impl App {
    /// Runs `transform` on each PHP file this application loads, before PHP
    /// compiles it.
    ///
    /// Call it once per transform. They run in that order, each on the source
    /// the one before it left. They apply from the moment PHP starts, to
    /// `send()`, `output()`, every served worker and its PHP children, and a
    /// process keeps the first set it starts PHP with: a request of an app with
    /// other transforms fails with [`TransformError::DifferentTransforms`], and
    /// one after anything else started PHP with
    /// [`TransformError::PhpAlreadyStarted`].
    ///
    /// Workers run them from this program, not from a standalone PHP build or an
    /// application plan, which refuse the app with
    /// [`TransformError::LinkedWorkerRequired`].
    #[must_use]
    pub fn transform(mut self, transform: impl Transform + 'static) -> Self {
        self.transforms.push(AppTransform(Arc::new(transform)));
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(source: &str) -> SourceFile<'_> {
        SourceFile::new(Path::new("index.php"), source.as_bytes())
    }

    #[test]
    fn a_line_is_the_one_php_reports() {
        let file = file("<?php\n\r\na\rb");

        assert_eq!(file.line_of(0), 1);
        assert_eq!(file.line_of(5), 1, "the line break ends its own line");
        assert_eq!(
            file.line_of(7),
            2,
            "between a carriage return and its line feed"
        );
        assert_eq!(file.line_of(8), 3);
        assert_eq!(file.line_of(10), 4);
        assert_eq!(file.line_of(usize::MAX), 4);
    }

    #[test]
    fn edits_apply_to_the_source_they_were_given_in_any_order() {
        let edited = file("<?php echo 1 + 2;").edited(vec![
            Edit::replace(15..16, "20"),
            Edit::replace(11..12, "10"),
            Edit::replace(17..17, " echo 3;"),
            Edit::replace(17..17, " echo 4;"),
        ]);

        assert_eq!(edited, Ok(b"<?php echo 10 + 20; echo 3; echo 4;".to_vec()));
    }

    #[test]
    fn a_rejection_says_where_and_why() {
        let rejection = Rejection::at(0, "eval() is not allowed");

        assert_eq!(rejection.line(), 1);
        assert_eq!(rejection.message(), "eval() is not allowed");
    }

    #[test]
    fn an_edit_that_moves_the_lines_after_it_is_refused_where_it_starts() {
        let edited = file("<?php\nfoo();\nbar();\n").edited(vec![Edit::replace(6..19, "baz();")]);

        assert_eq!(
            edited,
            Err(Rejection::at(
                2,
                "the transform replaced 1 line breaks with 0; \
                 an edit must keep every line where it is"
            ))
        );
    }

    #[test]
    fn an_edit_outside_the_file_or_over_another_is_refused() {
        let outside = file("<?php").edited(vec![Edit::replace(3..9, "")]);
        let over = file("<?php 1;").edited(vec![Edit::replace(5..8, ""), Edit::replace(6..7, "2")]);

        assert_eq!(
            outside,
            Err(Rejection::at(
                1,
                "the transform edited bytes 3..9 of a file with 5 bytes"
            ))
        );
        assert_eq!(over, Err(Rejection::at(1, "the transform's edits overlap")));
    }
}
