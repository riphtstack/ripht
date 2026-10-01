<?php

declare(strict_types=1);

/**
 * Boot files and named apps. A Runtime declares its apps once, as `Ripht\Apps`; each
 * `AppEntry` names a boot file that returns a `Ripht\App` (the allowlist `Registry` plus
 * the env closure), and carries that app's own config slice and secret keys. The root
 * boots `main`; `runProcess(..., app: 'x')` crosses with `x`'s boot path and only `x`'s
 * slice.
 *
 *  - ONCE PER PROCESS: a boot file is evaluated at most once per process, whatever loads
 *    it (root boot, crossings, a second Runtime, a path alias); a spawned child evaluates
 *    its own copy once, and boots only the app it was spawned for.
 *  - INIT FRAME: exactly `protocol`, `app`, `boot_path`, `config_snapshot`, `secret_keys`,
 *    `runnable_wire`, `crossed_wire`; no class name crosses outside the wires.
 *  - REFUSALS: far-side boot failures are `Refused` values (`boot_missing`, `boot_invalid`,
 *    `boot_failed`, `boot_reentered`, class `''`); a root boot failure throws `BootRefused`,
 *    as does an `AppEntry` whose config is not wire-safe data (`config_not_data`, naming
 *    the path and no config value); a crossing into an undeclared app is refused
 *    parent-side (`unknown_app`).
 *  - ISOLATION: a crossing into `indexer` sees `indexer`'s slice, never `main`'s, and a
 *    unit only `main` declares is refused in `indexer`.
 *  - REPRODUCIBILITY: `Testing\Apps::assertReproducible` passes for a wrapper boot file and
 *    fails, naming what differed, for a boot file that reads the clock or grows static state.
 *
 * Run (from php/ripht-php): `composer test` runs every stage; this one alone:
 *   bin/ripht run tests/boot_file.php
 */

require __DIR__ . '/../vendor/autoload.php';

use Ripht\AppEntry;
use Ripht\Apps;
use Ripht\BootRefused;
use Ripht\Contract\Completion;
use Ripht\Contract\Context;
use Ripht\Fixtures\Adder;
use Ripht\Fixtures\BootLog;
use Ripht\Fixtures\Heat;
use Ripht\Fixtures\LocalOnly;
use Ripht\Fixtures\NeedsMultiplier;
use Ripht\Fixtures\Point;
use Ripht\Fixtures\ReportsBootLog;
use Ripht\Fixtures\ReportsConfig;
use Ripht\Outcome\Completed;
use Ripht\Outcome\Refused;
use Ripht\Runtime\BootFile;
use Ripht\Runtime\FactsBuilder;
use Ripht\Runtime\ForkCore;
use Ripht\Runtime\ProcessCodec;
use Ripht\Runtime\Runtime;
use Ripht\Testing\Apps as TestingApps;
use Ripht\Testing\NotReproducible;
use Ripht\Wire;

$failures = [];
$assert = static function (bool $cond, string $label) use (&$failures): void {
    if (!$cond) {
        $failures[] = $label;
    }
};

$boot = __DIR__ . '/fixtures/boot';
$parentPid = getmypid() ?: 0;

/** The value a unit returned, or the outcome's class when it did not complete. */
$value = static fn (Completion|Refused $outcome): mixed => $outcome instanceof Completed
    ? $outcome->value
    : ($outcome instanceof Refused ? "Refused({$outcome->reason})" : $outcome::class);

$mainConfig = ['role' => 'main', 'main_only' => 'kept-in-main'];
$indexerConfig = ['role' => 'indexer', 'search_token' => 'tok-123'];
$named = static fn (string $mainPath): Apps => new Apps(
    main: new AppEntry($mainPath, config: $mainConfig),
    indexer: new AppEntry("{$boot}/indexer.php", config: $indexerConfig, secretKeys: ['search_token']),
);

/**
 * 1) ONCE PER PROCESS, deterministic: root boot, three in-process crossings, a second
 *    Runtime, and two aliases of the same file (a `..` path and a symlink) evaluate it once.
 */
$deterministicLog = new Runtime(deterministic: true, apps: $named("{$boot}/counted.php"))->run(
    static fn (Context $c): array => array_map(
        static fn (int $i): mixed => $value($c->runProcess(new ReportsBootLog())),
        [1, 2, 3],
    ),
);
$link = sys_get_temp_dir() . '/ripht-boot-alias-' . getmypid() . '.php';
@unlink($link);
symlink("{$boot}/counted.php", $link);
foreach (["{$boot}/../boot/counted.php", $link] as $alias) {
    new Runtime(deterministic: true, apps: $named($alias))->run(
        static fn (Context $c): mixed => $c->runProcess(new ReportsBootLog()),
    );
}
unlink($link);
$assert(
    (BootLog::$evaluations['counted'] ?? 0) === 1,
    'deterministic: root + 3 crossings + a second Runtime + path aliases evaluate counted.php once (got '
        . (BootLog::$evaluations['counted'] ?? 0) . ')',
);
$assert(
    array_all($deterministicLog, static fn (mixed $seen): bool => is_array($seen) && ($seen['evaluations']['counted'] ?? 0) === 1),
    'deterministic: every in-process crossing sees the one evaluation',
);
$assert(
    (BootLog::$evaluations['indexer'] ?? 0) === 0,
    'deterministic: an app that is declared but never crossed into is never evaluated',
);

/**
 * 2) A SPAWNED CHILD evaluates its own copy once, and boots only the app it was spawned
 *    for; the parent's count is unchanged by real crossings.
 */
$spawned = new Runtime(apps: $named("{$boot}/counted.php"))->run(static fn (Context $c): array => [
    'main' => [$value($c->runProcess(new ReportsBootLog())), $value($c->runProcess(new ReportsBootLog()))],
    'indexer' => $value($c->runProcess(new ReportsBootLog(), app: 'indexer')),
]);
foreach ($spawned['main'] as $i => $seen) {
    $assert(is_array($seen) && $seen['pid'] !== $parentPid, "spawned main #{$i}: ran in a different process");
    $assert(is_array($seen) && $seen['evaluations'] === ['counted' => 1], "spawned main #{$i}: the child evaluated counted.php once and nothing else");
}
$assert(
    is_array($spawned['main'][0]) && is_array($spawned['main'][1]) && $spawned['main'][0]['pid'] !== $spawned['main'][1]['pid'],
    'each crossing is its own process',
);
$assert(
    is_array($spawned['indexer']) && $spawned['indexer']['evaluations'] === ['indexer' => 1],
    'one process boots one app: an indexer child evaluated indexer.php only',
);
$assert((BootLog::$evaluations['counted'] ?? 0) === 1, 'real crossings leave the parent count at one');

/** 3) INIT FRAME: the exact keys, that app's slice, and no class name outside the wires. */
$indexer = $named("{$boot}/counted.php")->get('indexer');
$assert($indexer instanceof AppEntry, 'Apps::get returns the declared entry');
if ($indexer instanceof AppEntry) {
    $wire = Wire::project(new Adder(1, 2));
    $init = json_decode(ProcessCodec::encodeInit('indexer', $indexer, $wire, []), true, 512, JSON_THROW_ON_ERROR);
    $assert(
        is_array($init) && array_keys($init) === ['protocol', 'app', 'boot_path', 'config_snapshot', 'secret_keys', 'runnable_wire', 'crossed_wire'],
        'the init frame carries exactly protocol, app, boot_path, config_snapshot, secret_keys, runnable_wire, crossed_wire',
    );
    $assert(is_array($init) && $init['protocol'] === 8 && ProcessCodec::PROTOCOL === 8, 'the fork body protocol is 8');
    $assert(is_array($init) && $init['app'] === 'indexer', 'the init names the app');
    $assert(is_array($init) && $init['boot_path'] === realpath("{$boot}/indexer.php"), 'the boot path is the realpath the root resolved');
    $assert(is_array($init) && $init['config_snapshot'] === $indexerConfig, "the init carries only that app's config slice");
    $assert(is_array($init) && $init['secret_keys'] === ['search_token'], "the init carries only that app's secret keys");
    $outsideWires = is_array($init) ? array_diff_key($init, ['runnable_wire' => true, 'crossed_wire' => true]) : [];
    $strings = [];
    array_walk_recursive($outsideWires, static function (mixed $leaf) use (&$strings): void {
        if (is_string($leaf)) {
            $strings[] = $leaf;
        }
    });
    /** A Windows boot path holds backslashes too; a path to a file is not a class name. */
    $assert(
        !array_any(
            $strings,
            static fn (string $s): bool => !is_file($s) && (class_exists($s) || interface_exists($s) || str_contains($s, '\\')),
        ),
        'no class name crosses outside the projected wires',
    );
}
$src = dirname(__DIR__) . '/src';
$assert(!is_dir("{$src}/Fork"), 'no Fork namespace remains');
$contracts = array_map(static fn (string $file): string => basename($file, '.php'), glob("{$src}/Contract/*.php") ?: []);
$assert(
    $contracts === ['Capability', 'Channel', 'Completion', 'Context', 'HasCapabilities', 'IdentityKeyed', 'Projectable', 'Runnable', 'Runtime', 'ScopeCarrier', 'Transport'],
    'the contract set holds no boot-root interface: ' . implode(', ', $contracts),
);

/**
 * 4) FAR-SIDE REFUSALS are values with class ''. A throwing file is never evaluated
 *    again, and a file that loads itself while evaluating refuses.
 */
$facts = FactsBuilder::build([]);
$produce = static fn (Context $c, string $path): Completion|Refused => ForkCore::produce([
    'protocol' => ProcessCodec::PROTOCOL,
    'app' => 'main',
    'boot_path' => $path,
    'config_snapshot' => [],
    'secret_keys' => [],
    'runnable_wire' => Wire::project(new Adder(1, 2)),
    'crossed_wire' => [],
], $c);
$farRefusals = Runtime::deterministic()->run(static fn (Context $c): array => [
    'missing' => $produce($c, "{$boot}/absent.php"),
    'invalid' => $produce($c, "{$boot}/invalid.php"),
    'failed' => $produce($c, "{$boot}/throws.php"),
    'failedAgain' => $produce($c, "{$boot}/throws.php"),
    'reentered' => $produce($c, "{$boot}/reenters.php"),
]);
foreach ([
    'missing' => 'boot_missing',
    'invalid' => 'boot_invalid',
    'failed' => 'boot_failed',
    'failedAgain' => 'boot_failed',
    'reentered' => 'boot_reentered',
] as $case => $reason) {
    $refused = $farRefusals[$case];
    $assert(
        $refused instanceof Refused && $refused->reason === $reason && $refused->class === '',
        "far side {$case}: Refused('', {$reason}), got " . var_export($value($refused), true),
    );
}
$assert((BootLog::$evaluations['throws'] ?? 0) === 1, 'a throwing boot file is evaluated once and never re-run');
$assert((BootLog::$evaluations['reenters'] ?? 0) === 1, 'a reentering boot file is evaluated once');
$again = BootFile::load("{$boot}/reenters.php", $facts);
$assert($again instanceof Refused && $again->reason === 'boot_reentered', 'the reentry refusal is remembered');

/** 5) ROOT BOOT ERRORS throw the typed BootRefused. */
$rootError = static function (callable $build): ?BootRefused {
    try {
        $build();
    } catch (BootRefused $refused) {
        return $refused;
    }

    return null;
};
$invalidRoot = $rootError(static fn (): mixed => new Runtime(apps: Apps::single(new AppEntry("{$boot}/invalid.php")))->run(static fn (): null => null));
$assert($invalidRoot?->reason === 'boot_invalid', 'a root boot file that returns no App throws BootRefused(boot_invalid)');
$failedRoot = $rootError(static fn (): mixed => new Runtime(apps: Apps::single(new AppEntry("{$boot}/throws.php")))->run(static fn (): null => null));
$assert($failedRoot?->reason === 'boot_failed', 'a throwing root boot file throws BootRefused(boot_failed)');
$assert(str_contains($failedRoot?->getMessage() ?? '', 'boot exploded'), 'the root boot error names the original failure');
$missingRoot = $rootError(static fn (): AppEntry => new AppEntry("{$boot}/absent.php"));
$assert($missingRoot?->reason === 'boot_missing', 'an AppEntry for a missing file throws BootRefused(boot_missing)');
$badName = $rootError(static fn (): Apps => new Apps(...['Main' => new AppEntry("{$boot}/counted.php")]));
$assert($badName?->reason === 'app_name_invalid', 'an app name outside the extension-name grammar throws BootRefused(app_name_invalid)');
$noMain = $rootError(static fn (): Apps => new Apps(indexer: new AppEntry("{$boot}/indexer.php")));
$assert($noMain?->reason === 'app_main_missing', 'an Apps without main throws BootRefused(app_main_missing)');

/**
 * 5b) CONFIG IS DATA: an AppEntry whose config is not wire-safe data throws
 *     BootRefused(config_not_data) at construction, naming the resolved path and never a
 *     config value; a config of data constructs.
 */
$secret = 'tok-9f3c-secret';
$closureHolder = new \stdClass();
$closureHolder->token = $secret;
$closureHolder->hook = static fn (): string => 'hook';
$plainObject = new class ($secret) {
    public function __construct(
        public string $token,
    ) {}
};
$badName = new \stdClass();
$badName->{"p\xfe"} = 1;
$refusedConfigs = [
    'a closure' => ['token' => $secret, 'hook' => static fn (): string => 'hook'],
    'a closure nested in an array' => ['token' => $secret, 'deep' => ['hooks' => [static fn (): int => 1]]],
    'a plain object' => ['token' => $secret, 'object' => $plainObject],
    'INF' => ['token' => $secret, 'limit' => INF],
    'a stdClass holding a closure' => ['holder' => $closureHolder],
    'a string that is not UTF-8' => ['token' => $secret, 'name' => "caf\xe9"],
    'a key that is not UTF-8' => ['token' => $secret, "k\xff" => 1],
    'a stdClass property name that is not UTF-8' => ['token' => $secret, 'holder' => $badName],
];
foreach ($refusedConfigs as $label => $config) {
    $refused = $rootError(static fn (): AppEntry => new AppEntry("{$boot}/counted.php", config: $config));
    $assert($refused?->reason === 'config_not_data', "a config holding {$label} throws BootRefused(config_not_data)");
    $assert(
        $refused?->path === realpath("{$boot}/counted.php"),
        "the config_not_data refusal for {$label} names the resolved boot path",
    );
    $assert(
        $refused !== null && !str_contains($refused->getMessage(), $secret),
        "the config_not_data message for {$label} carries no config value",
    );
}

$scalars = new \stdClass();
$scalars->host = 'db.local';
$scalars->port = 5432;
$acceptedConfigs = [
    'scalars' => ['name' => 'svc', 'port' => 8080, 'ratio' => 0.5, 'debug' => false, 'none' => null],
    'nested arrays' => ['db' => ['primary' => ['host' => 'a', 'ports' => [1, 2]]]],
    'a backed enum' => ['heat' => Heat::Hot],
    'a JsonSerializable of data' => ['origin' => new Point(1, 2)],
    'a stdClass of scalars' => ['conn' => $scalars],
    'multibyte UTF-8 keys and values' => ['café' => 'naïve ✓ 日本', 'emoji' => '🚀'],
];
foreach ($acceptedConfigs as $label => $config) {
    $built = $rootError(static fn (): AppEntry => new AppEntry("{$boot}/counted.php", config: $config));
    $assert($built === null, "a config of {$label} constructs" . ($built ? ': ' . $built->getMessage() : ''));
}

/** 6) runProcess without apps, or into an undeclared app, refuses parent-side. */
foreach (['deterministic' => true, 'real' => false] as $mode => $deterministic) {
    $bare = new Runtime(deterministic: $deterministic)->run(static fn (Context $c): Completion|Refused => $c->runProcess(new Adder(1, 2)));
    $assert($bare instanceof Refused && $bare->reason === 'unknown_app' && $bare->class === '', "{$mode}: runProcess without apps is Refused('', unknown_app)");
    $unknown = new Runtime(deterministic: $deterministic, apps: $named("{$boot}/counted.php"))->run(
        static fn (Context $c): Completion|Refused => $c->runProcess(new Adder(1, 2), [new LocalOnly()], app: 'nope'),
    );
    $assert(
        $unknown instanceof Refused && $unknown->reason === 'unknown_app',
        "{$mode}: an undeclared app is Refused(unknown_app) before any other check or spawn",
    );
}

/** 7) ISOLATION: each app sees only its own slice and its own allowlist, in both modes. */
foreach (['deterministic' => true, 'real' => false] as $mode => $deterministic) {
    $isolated = new Runtime(deterministic: $deterministic, apps: $named("{$boot}/counted.php"))->run(static fn (Context $c): array => [
        'mainConfig' => $value($c->runProcess(new ReportsConfig())),
        'indexerConfig' => $value($c->runProcess(new ReportsConfig(), app: 'indexer')),
        'mainAdder' => $value($c->runProcess(new Adder(2, 3))),
        'indexerAdder' => $c->runProcess(new Adder(2, 3), app: 'indexer'),
        'batch' => array_map($value, $c->parallelProcess([new ReportsConfig(), new ReportsConfig()], [], 2, app: 'indexer')),
    ]);
    $assert($isolated['mainConfig'] === $mainConfig, "{$mode}: a crossing into main sees main's slice");
    $assert($isolated['indexerConfig'] === $indexerConfig, "{$mode}: a crossing into indexer sees indexer's slice and not main's");
    $assert(is_array($isolated['mainAdder']) && $isolated['mainAdder']['sum'] === 5, "{$mode}: main runs a unit it declares");
    $assert(
        $isolated['indexerAdder'] instanceof Refused && $isolated['indexerAdder']->reason === 'undeclared' && $isolated['indexerAdder']->class === Adder::class,
        "{$mode}: a unit declared only by main is refused far-side in indexer",
    );
    $assert($isolated['batch'] === [$indexerConfig, $indexerConfig], "{$mode}: parallelProcess crosses into the named app");
}

/**
 * 8) DETERMINISTIC RUNTIME: every app is evaluated once per process, as in a real child —
 *    indexer was evaluated by the deterministic crossings above exactly once.
 */
$assert((BootLog::$evaluations['indexer'] ?? 0) === 1, 'deterministic crossings evaluate each app once per process');

/** 9) WRAPPER: a boot file that requires the app's own boot file from its config slice. */
$wrapperConfig = ['target' => "{$boot}/app.php", 'factor' => 10];
$wrapped = Apps::single(new AppEntry("{$boot}/wrapper.php", config: $wrapperConfig));
$viaWrapper = new Runtime(deterministic: true, apps: $wrapped)->run(
    static fn (Context $c): mixed => $value($c->runProcess(new NeedsMultiplier(3))),
);
$assert($viaWrapper === 30, 'the wrapper boot file returns the target app (its factor applies: 3*10)');

/** The failure `assertReproducible` threw, or null when it passed. */
$reproduce = static function (Apps $apps, array $config): ?NotReproducible {
    try {
        TestingApps::assertReproducible($apps, 'main', FactsBuilder::build($config));
    } catch (NotReproducible $failure) {
        return $failure;
    }

    return null;
};
$wrapperResult = $reproduce($wrapped, $wrapperConfig);
$assert($wrapperResult === null, 'assertReproducible passes for the wrapper boot file' . ($wrapperResult ? ': ' . $wrapperResult->getMessage() : ''));

/** 10) assertReproducible fails, naming what differed, for ambient reads and static growth. */
$clocked = $reproduce(Apps::single(new AppEntry("{$boot}/clock.php")), []);
$assert($clocked !== null && str_starts_with($clocked->subject, 'env'), 'assertReproducible fails for a boot file that reads the clock, naming the env');
$assert($clocked !== null && str_contains($clocked->getMessage(), 'at'), 'the clock failure names the differing env path');
$grown = $reproduce(Apps::single(new AppEntry("{$boot}/grows.php")), []);
$assert(
    $grown !== null && $grown->subject === 'Ripht\Fixtures\GrowingCache::$seen',
    'the growth probe fails for a static array that grows per env build, naming the property'
        . ($grown ? ' (got ' . $grown->subject . ')' : ''),
);

echo json_encode(['ok' => $failures === [], 'failures' => $failures], JSON_PRETTY_PRINT), "\n";
exit($failures === [] ? 0 : 1);
