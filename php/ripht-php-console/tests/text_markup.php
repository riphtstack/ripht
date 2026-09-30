<?php

declare(strict_types=1);

/**
 * TEXT MARKUP — styled text built from markup, and its wire shape.
 *
 * Markup parses once, into the same spans value Text::spans() builds, so the cases compare the parsed
 * spans. Bad markup throws a ConsoleFault naming the problem. A plain Text keeps its `{text, muted}`
 * wire shape, and styled text sends `{spans}`, which the Rust decoder reads. No natives, no terminal.
 *
 * Run (from the package root): ~/.ripht/php/bin/php tests/text_markup.php
 */

require __DIR__ . '/../vendor/autoload.php';

use Ripht\Console\Native\ConsoleFault;
use Ripht\Console\Render\Child;
use Ripht\Console\Render\Role;
use Ripht\Console\Render\Span;
use Ripht\Console\Render\Text;
use Ripht\Console\Render\Wire;

/** @var list<string> $failures */
$failures = [];
$check = static function (bool $cond, string $label) use (&$failures): void {
    if (!$cond) {
        $failures[] = $label;
    }
};

/** @return list<array{string, string}> */
$parts = static fn (Text $text): array => array_map(
    static fn (Span $span): array => [$span->text, $span->role->value],
    $text->spans,
);

$cases = [
    'plain text' => ['desk 3 open', [], 'desk 3 open'],
    'two roles' => ['[accent]desk[/] [muted]3 open[/]', [['desk', 'accent'], [' ', 'plain'], ['3 open', 'muted']], 'desk 3 open'],
    'adjacent roles' => ['[success]ok[/][error]x[/]', [['ok', 'success'], ['x', 'error']], 'okx'],
    'an escaped bracket' => ['[[1] [strong]a[/]', [['[1] ', 'plain'], ['a', 'strong']], '[1] a'],
    'escapes only' => ['a [[b]', [], 'a [b]'],
];
foreach ($cases as $label => [$markup, $expected, $text]) {
    $parsed = Text::markup($markup);
    $check($parts($parsed) === $expected, "{$label}: parses into its spans");
    $check($parsed->text === $text, "{$label}: its text is every part in order");
}

$bad = [
    'an unknown role' => ['[neon]x[/]', 'unknown role [neon]'],
    'nested roles' => ['[accent]a [muted]b[/][/]', 'roles do not nest'],
    'an unclosed role' => ['[accent]a', 'an unclosed [accent]'],
    'a stray close' => ['a[/]', 'a [/] with no open role'],
    'an unclosed tag' => ['a [accent', 'a [ with no closing ]'],
];
foreach ($bad as $label => [$markup, $reason]) {
    try {
        Text::markup($markup);
        $check(false, "{$label}: throws ConsoleFault");
    } catch (ConsoleFault $fault) {
        $check(str_contains($fault->getMessage(), $reason), "{$label}: names the problem");
    }
}

$check(
    Wire::encode([new Child(new Text('plain'))])['elements'][0]['text'] === ['text' => 'plain', 'muted' => false],
    'a plain Text keeps its {text, muted} wire shape',
);
$check(
    Wire::encode([new Child(Text::markup('[accent]desk[/] open'))])['elements'][0]['text']
        === ['spans' => [['text' => 'desk', 'role' => 'accent'], ['text' => ' open', 'role' => 'plain']]],
    'styled text sends {spans}',
);
$check(Text::spans([new Span('a', Role::Warn), new Span('b', Role::Info)])->text === 'ab', 'spans() joins the parts into its text');

echo json_encode(['ok' => $failures === [], 'failures' => $failures], JSON_PRETTY_PRINT), "\n";
exit($failures === [] ? 0 : 1);
