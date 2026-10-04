use std::borrow::Cow;
use std::ops::Range;

use mago_allocator::LocalArena;
use mago_database::file::File;
use mago_span::HasSpan;
use mago_syntax::cst::Statement;
use mago_syntax::parser::parse_file;

const INLINE_PREFIX: &str = "<?php\n";
const INLINE_NAME: &[u8] = b"ripht://inline.php";

/// Returns the byte range of a final non-assignment expression in a PHP snippet.
///
/// The returned range addresses the caller's original UTF-8 string. A missing
/// semicolon is accepted without changing the range.
pub fn final_expression_range(source: &str) -> Option<Range<usize>> {
    let arena = LocalArena::new();

    if let Some(range) = candidate_range(&arena, source) {
        return Some(range);
    }

    candidate_range(&arena, &format!("{source};")).filter(|range| range.end <= source.len())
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
