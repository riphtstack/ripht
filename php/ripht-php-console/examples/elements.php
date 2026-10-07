<?php

declare(strict_types=1);

namespace Ripht\Console\Examples;

/*
 * ELEMENTS — a render-intent drawn through the engine. A tool states its output as a tree
 * of Element VALUES — headings, a table, and the interactive widgets (spinner, progress, input, choice
 * list) — and the shared example session sends it to the in-process Rust renderer. PHP emits reified
 * state; it never builds a byte, a glyph, or a color.
 *
 * Run (from the package root):
 *   ripht run examples/elements.php
 *   bin/ripht run examples/elements.php
 */

require_once __DIR__ . '/../vendor/autoload.php';
require_once __DIR__ . '/session.php';

use Ripht\Console\Contract\Element;
use Ripht\Console\Render\ChoiceList;
use Ripht\Console\Render\Column;
use Ripht\Console\Render\Heading;
use Ripht\Console\Render\InputField;
use Ripht\Console\Render\Level;
use Ripht\Console\Render\Progress;
use Ripht\Console\Render\Spinner;
use Ripht\Console\Render\Status;
use Ripht\Console\Render\StatusEmphasis;
use Ripht\Console\Render\Table;
use Ripht\Console\Render\Text;
use Ripht\Console\Render\Tone;

/**
 * @return list<Element>
 */
function elements_demo(): array
{
    return [
        new Heading('Runtime', Level::Title),
        new Status(Tone::Success, 'ready', 'php 8.5.10', StatusEmphasis::Marker),
        new Table(
            [new Column('extension'), Column::alignedEnd('size')],
            [[new Text('swoole'), new Text('2.1M')], [new Text('pdo'), new Text('0.4M')]],
            0,
        ),
        new Spinner('building the runtime store'),
        new Progress('downloading', 0.42),
        new InputField('project name', 'grace', 5, false),
        new ChoiceList('pick a driver', ['mysql', 'pgsql', 'sqlite'], 1, null),
    ];
}

if ((get_included_files()[0] ?? '') === __FILE__) {
    example_session(elements_demo());
}
