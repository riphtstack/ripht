<?php

declare(strict_types=1);

namespace Ripht\Console\Render;

/**
 * The variant tag for an {@see \Ripht\Console\Contract\Element}, so a consumer or the wire
 * encoder branches with a `match` on `$kind` instead of `instanceof`. Same idiom as
 * {@see \Ripht\Console\Terminal\TerminalEventKind} and ripht-php's `CompletionStatus`.
 *
 * This is the CLOSED render vocabulary: the report elements plus the interactive widgets.
 * A consumer never adds one — inventing a render primitive is mechanism, an addition to this
 * enum + the surface, never a consumer subclass. Backed by the lowercase `kind` token
 * the Rust render-intent decoder matches on.
 */
enum ElementKind: string
{
    // Report elements.
    case Heading = 'heading';
    case Facts = 'facts';
    case Table = 'table';
    case Status = 'status';
    case Listing = 'listing';
    case Child = 'child';
    case Line = 'line';
    case Rule = 'rule';
    case Message = 'message';
    // Interactive widgets (engine-rendered from reified state).
    case Spinner = 'spinner';
    case Progress = 'progress';
    case InputField = 'input_field';
    case Confirm = 'confirm';
    case ChoiceList = 'choice_list';
    case MultiChoiceList = 'multi_choice_list';
    case NumberField = 'number_field';
    case PathField = 'path_field';
    case Tree = 'tree';
    case Layout = 'layout';
}
