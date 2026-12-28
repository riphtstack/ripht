//! Helpers for inspecting inline PHP snippets such as REPL inputs.

use std::borrow::Cow;
use std::ops::Range;

use mago_allocator::LocalArena;
use mago_database::file::File;
use mago_span::HasSpan;
use mago_syntax::cst::Statement;
use mago_syntax::parser::parse_file;

const INLINE_PREFIX: &str = "<?php\n";
const INLINE_NAME: &[u8] = b"ripht://inline.php";

/// Finds the byte range of a trailing non-assignment expression in a PHP snippet.
///
/// This is useful in REPLs and interactive eval tools that want to rewrite the final expression
/// into a `return ...;` statement to print its value. The input should omit the opening `<?php`
/// tag; a missing trailing semicolon is accepted without changing the returned byte range.
///
/// Returns `None` if `source` has syntax errors, is empty, ends with a non-expression statement
/// (such as `echo` or `class`), or ends with an assignment (such as `$x = 1`).
///
/// The snippet is parsed on the calling thread, whose stack limits how long an expression can be.
/// [`SourceEngine::parse`](crate::SourceEngine::parse) says how long.
///
/// # Example
///
/// ```rust
/// use ripht_php_ast::final_expression_range;
///
/// let snippet = "$x = 2; $x * 21";
/// let range = final_expression_range(snippet).expect("trailing expression");
/// assert_eq!(&snippet[range], "$x * 21");
///
/// // Trailing assignments are not treated as displayable expressions.
/// assert_eq!(final_expression_range("$x = 42;"), None);
/// ```
pub fn final_expression_range(source: &str) -> Option<Range<usize>> {
    let arena = LocalArena::new();

    if let Some(range) = candidate_range(&arena, source) {
        return Some(range);
    }

    candidate_range(&arena, &format!("{source}\n;")).filter(|range| range.end <= source.len())
}

fn candidate_range(arena: &LocalArena, source: &str) -> Option<Range<usize>> {
    let input = format!("{INLINE_PREFIX}{source}");
    let file = File::ephemeral(Cow::Borrowed(INLINE_NAME), Cow::Owned(input.into_bytes()));
    let program = parse_file(arena, &file);

    if !program.errors.is_empty() {
        return None;
    }

    let Statement::Expression(statement) = program.statements.last()? else {
        return None;
    };

    if statement.expression.is_assignment() {
        return None;
    }

    let start = usize::try_from(statement.expression.start_offset())
        .ok()?
        .checked_sub(INLINE_PREFIX.len())?;
    let end = usize::try_from(statement.expression.end_offset())
        .ok()?
        .checked_sub(INLINE_PREFIX.len())?;

    source.get(start..end).map(|_| start..end)
}
