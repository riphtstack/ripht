<?php

declare(strict_types=1);

/**
 * The library keeps no process-wide copy of state an owner already holds: fiber-local
 * values live in a per-fiber record the running scheduler owns, and native-held state
 * stays in the floor. This stage tokenizes every file under `src/` (recursively) and
 * refuses, naming `file:line`:
 *
 * - a static property declaration, except `Scheduler::$current` and `BootFile`'s four,
 *   which mirror PHP's process-wide class table;
 * - a function-static variable (`static $x` inside a function body);
 * - a namespace-level `const`;
 * - a `define(` call.
 *
 * The files are read relative to this script, so a copy of the tree audits the copy.
 *
 * Run (from php/ripht-php): `composer test` runs every stage; this one alone:
 *   bin/ripht run tests/local_static_audit.php
 */

$normalize = static fn (string $path): string => str_replace('\\', '/', $path);
$root = $normalize(dirname(__DIR__));
$allowedStaticProperties = [
    'src/Runtime/Scheduler.php' => ['Scheduler::$current'],
    'src/Runtime/BootFile.php' => ['BootFile::$loaded', 'BootFile::$faults', 'BootFile::$evaluating', 'BootFile::$next'],
];

$failures = [];
$assert = static function (bool $cond, string $label) use (&$failures): void {
    if (!$cond) {
        $failures[] = $label;
    }
};

$files = [];
foreach (new RecursiveIteratorIterator(new RecursiveDirectoryIterator("{$root}/src", FilesystemIterator::SKIP_DOTS)) as $file) {
    if ($file instanceof SplFileInfo && $file->getExtension() === 'php') {
        $files[] = $normalize($file->getPathname());
    }
}
sort($files);
$assert(in_array("{$root}/src/Runtime/Scheduler.php", $files, true), 'src/ is audited recursively');

/**
 * Every finding in one file, as `[line, what]`.
 *
 * @return list<array{int, string}>
 */
$audit = static function (string $code): array {
    $tokens = array_values(array_filter(
        PhpToken::tokenize($code),
        static fn (PhpToken $t): bool => !$t->is([T_WHITESPACE, T_COMMENT, T_DOC_COMMENT, T_OPEN_TAG]),
    ));
    $findings = [];

    /** @var list<array{string, ?string}> $scopes each open brace: its kind and, for a class, its name */
    $scopes = [];
    $pending = null;
    $pendingName = null;
    $owner = static function (array $scopes): array {
        for ($i = count($scopes) - 1; $i >= 0; $i--) {
            if ($scopes[$i][0] !== 'block') {
                return $scopes[$i];
            }
        }

        return ['namespace', null];
    };

    foreach ($tokens as $i => $token) {
        $previous = $tokens[$i - 1] ?? null;
        $next = $tokens[$i + 1] ?? null;

        if ($token->is([T_CLASS, T_TRAIT, T_INTERFACE, T_ENUM]) && !($previous?->is(T_DOUBLE_COLON) ?? false)) {
            $pending = 'class';
            $pendingName = $next?->is(T_STRING) ? $next->text : 'class@anonymous';
        } elseif ($token->is(T_FUNCTION)) {
            $pending = 'function';
        } elseif ($token->text === ';' && $pending === 'function') {
            $pending = null;
        } elseif ($token->is(['{', T_CURLY_OPEN, T_DOLLAR_OPEN_CURLY_BRACES])) {
            $scopes[] = [$pending ?? 'block', $pending === 'class' ? $pendingName : null];
            $pending = null;
        } elseif ($token->text === '}') {
            array_pop($scopes);
        }

        [$kind, $class] = $owner($scopes);

        if ($token->is(T_STATIC) && $kind === 'class' && $pending === null) {
            for ($j = $i + 1; isset($tokens[$j]); $j++) {
                $ahead = $tokens[$j];
                if ($ahead->is(T_VARIABLE)) {
                    $findings[] = [$token->line, "static property {$class}::{$ahead->text}"];
                    break;
                }
                if (!$ahead->is([T_STRING, T_NAME_QUALIFIED, T_NAME_FULLY_QUALIFIED, T_NAME_RELATIVE, T_ARRAY, T_CALLABLE, T_READONLY, T_PUBLIC, T_PROTECTED, T_PRIVATE, T_PUBLIC_SET, T_PROTECTED_SET, T_PRIVATE_SET, '?', '|', '&', '(', ')'])) {
                    break;
                }
            }
        }

        if ($token->is(T_STATIC) && $kind === 'function' && ($next?->is(T_VARIABLE) ?? false)) {
            $findings[] = [$token->line, "function-static variable {$next->text}"];
        }

        if ($token->is(T_CONST) && $kind === 'namespace' && !($previous?->is(T_USE) ?? false)) {
            $findings[] = [$token->line, 'namespace-level const ' . ($next->text ?? '')];
        }

        $callsDefine = $token->is([T_STRING, T_NAME_FULLY_QUALIFIED])
            && strtolower(ltrim($token->text, '\\')) === 'define'
            && $next?->text === '('
            && !($previous?->is([T_OBJECT_OPERATOR, T_NULLSAFE_OBJECT_OPERATOR, T_DOUBLE_COLON, T_FUNCTION]) ?? false);
        if ($callsDefine) {
            $findings[] = [$token->line, 'define() call'];
        }
    }

    return $findings;
};

$audited = 0;
foreach ($files as $path) {
    $relative = substr($path, strlen($root) + 1);
    $code = @file_get_contents($path);
    $assert(is_string($code), "{$relative}: readable");
    if (!is_string($code)) {
        continue;
    }
    $audited++;
    foreach ($audit($code) as [$line, $what]) {
        $allowed = array_any(
            $allowedStaticProperties[$relative] ?? [],
            static fn (string $name): bool => $what === "static property {$name}",
        );
        $assert($allowed, "{$relative}:{$line}: {$what}");
    }
}

/** Every allowed property is still found where it is declared, so the scan reaches it. */
foreach ($allowedStaticProperties as $relative => $names) {
    $code = @file_get_contents("{$root}/{$relative}");
    $found = is_string($code) ? array_column($audit($code), 1) : [];
    foreach ($names as $name) {
        $assert(in_array("static property {$name}", $found, true), "{$relative}: the scan finds the allowed {$name}");
    }
}

echo json_encode(['ok' => $failures === [], 'failures' => $failures, 'audited' => $audited], JSON_PRETTY_PRINT | JSON_UNESCAPED_SLASHES), "\n";
exit($failures === [] ? 0 : 1);
