<?php

declare(strict_types=1);

/**
 * A spawned child declares the one app it was booted from, under its own name and as
 * `main`, with that app's config slice: a unit there crosses again into a grandchild
 * booting the same app, and reaches no other app. The app boots once, inside the child's
 * reply handling, so a boot or env failure is still a typed answer, a malformed init still
 * reaches the protocol check, and the env runs once per child.
 *
 * Run (from php/ripht-php): `composer test` runs every stage; this one alone:
 *   bin/ripht run tests/child_apps.php
 */

require __DIR__ . '/../vendor/autoload.php';

use Ripht\AppEntry;
use Ripht\Apps;
use Ripht\Contract\Completion;
use Ripht\Contract\Context;
use Ripht\Fixtures\Adder;
use Ripht\Fixtures\CrossesInto;
use Ripht\Fixtures\ReportsChild;
use Ripht\Native\Forking;
use Ripht\Outcome\Completed;
use Ripht\Outcome\HostFault;
use Ripht\Outcome\Refused;
use Ripht\Runtime\Frame;
use Ripht\Runtime\ProcessCodec;
use Ripht\Runtime\Runtime;
use Ripht\Runtime\Scheduler;
use Ripht\Wire;

$failures = [];
$assert = static function (bool $cond, string $label) use (&$failures): void {
    if (!$cond) {
        $failures[] = $label;
    }
};

$parentPid = getmypid() ?: 0;
$nests = __DIR__ . '/fixtures/boot/nests.php';
$main = new AppEntry($nests, config: ['app' => 'main']);
$apps = new Apps(
    main: $main,
    indexer: new AppEntry($nests, config: ['app' => 'indexer']),
    broken: new AppEntry(__DIR__ . '/fixtures/boot/throws.php'),
    env_throws: new AppEntry(__DIR__ . '/fixtures/boot/env_throws.php'),
    exits: new AppEntry(__DIR__ . '/fixtures/boot/exits.php'),
);

/** @return array<string, mixed>|string */
$value = static fn (Completion|Refused $result): mixed => match (true) {
    $result instanceof Completed => $result->value,
    $result instanceof Refused => "Refused:{$result->reason}",
    $result instanceof HostFault => "HostFault:{$result->reason}",
    default => $result::class,
};

$out = new Runtime(apps: $apps)->run(static fn (Context $c): array => [
    'indexer>main' => $c->runProcess(new CrossesInto('main'), app: 'indexer'),
    'indexer>indexer' => $c->runProcess(new CrossesInto('indexer'), app: 'indexer'),
    'indexer>broken' => $c->runProcess(new CrossesInto('broken'), app: 'indexer'),
    'indexer>bogus' => $c->runProcess(new CrossesInto('bogus'), app: 'indexer'),
    'main>main' => $c->runProcess(new CrossesInto('main')),
    'main>indexer' => $c->runProcess(new CrossesInto('indexer')),
    'broken' => $c->runProcess(new Adder(1, 2), app: 'broken'),
    'env_throws' => $c->runProcess(new Adder(1, 2), app: 'env_throws'),
    'exits' => $c->runProcess(new Adder(1, 2), app: 'exits'),
]);
$seen = array_map($value, $out);

/** 1) A child declares exactly its own app, plus `main` as an alias for it, with its config slice. */
$indexer = ['pid' => $seen['indexer>main']['self']['pid'] ?? 0, 'apps' => ['main', 'indexer'], 'secretKeys' => [], 'config' => ['app' => 'indexer'], 'envCalls' => 1];
$assert(($seen['indexer>main']['self'] ?? null) === $indexer, 'a child booted as indexer declares main and indexer, carries indexer\'s slice, and ran the env once: ' . json_encode($seen['indexer>main']));
$assert(!in_array($indexer['pid'], [0, $parentPid], true), 'the indexer child is its own process');
$mainChild = $seen['main>main']['self'] ?? null;
$assert(is_array($mainChild) && $mainChild['apps'] === ['main'] && $mainChild['config'] === ['app' => 'main'] && $mainChild['envCalls'] === 1, 'a child booted as main declares main alone and ran the env once: ' . json_encode($mainChild));

/**
 * 2) `main` inside a child is the app it was booted from, and its own name reaches the same
 *    app. A grandchild knows itself by the name it was crossed by.
 */
foreach (['indexer>main' => ['main'], 'indexer>indexer' => ['main', 'indexer']] as $case => $declared) {
    $inner = $seen[$case]['inner'] ?? null;
    $assert(
        is_array($inner) && $inner['apps'] === $declared && $inner['config'] === ['app' => 'indexer'] && $inner['envCalls'] === 1,
        "{$case}: the grandchild boots indexer with indexer's slice: " . json_encode($inner),
    );
    $assert(is_array($inner) && !in_array($inner['pid'], [0, $parentPid, $indexer['pid']], true), "{$case}: the grandchild is a third process");
}
$assert(($seen['main>main']['inner']['config'] ?? null) === ['app' => 'main'], 'main>main: the grandchild boots main');

/** 3) A child reaches no other app: one its parent declared, and one nobody declared. */
$assert(($seen['indexer>broken']['inner'] ?? null) === 'Refused:unknown_app', 'a child cannot reach an app only its parent declared: ' . json_encode($seen['indexer>broken']));
$assert(($seen['indexer>bogus']['inner'] ?? null) === 'Refused:unknown_app', 'a child cannot reach an undeclared app: ' . json_encode($seen['indexer>bogus']));
$assert(($seen['main>indexer']['inner'] ?? null) === 'Refused:unknown_app', 'a main child cannot reach indexer: ' . json_encode($seen['main>indexer']));

/** 4) Boot and env failures in a real child are typed answers, never a dead child. */
$assert($seen['broken'] === 'Refused:boot_failed', 'a throwing boot file is Refused(boot_failed): ' . json_encode($seen['broken']));
$assert($seen['exits'] === 'HostFault:child_no_reply', 'a boot file that exits ends the child with no reply: ' . json_encode($seen['exits']));
$assert($seen['env_throws'] === 'HostFault:child_boot_failed: env exploded', 'a throwing env is HostFault(child_boot_failed: <message>): ' . json_encode($seen['env_throws']));

/**
 * 5) Bytes a real parent never sends still get an answer from the child. A field that cannot
 *    declare an app leaves the child bare, and the crossing core answers for the init; a
 *    frame that holds no init is answered before any runtime declares anything.
 */
$exchange = static fn (string $bytes, bool $halfClose = false): mixed => new Runtime()->run(static function () use ($bytes, $halfClose, $value): mixed {
    $scheduler = Scheduler::current();
    $forking = new Forking();
    $spawn = $forking->run();
    for ($sent = 0; $sent < strlen($bytes);) {
        $sent += $scheduler->fdWrite($spawn['handle'], substr($bytes, $sent));
    }
    if ($halfClose) {
        ripht_fd_shutdown_write($spawn['handle']);
    }
    $reply = Frame::read($scheduler, $spawn['handle']);
    $scheduler->closeHandle($spawn['handle']);
    $forking->reap($spawn['pid']);

    return $reply === null ? 'no_reply' : $value(ProcessCodec::decodeReply($reply, null, 0, 0));
});
/** @var array<string, mixed> $init */
$init = json_decode(ProcessCodec::encodeInit('main', $main, Wire::project(new ReportsChild()), []), true);
$crafted = static fn (array $fields, array $drop = []): mixed => $exchange(Frame::encode((string) json_encode(array_diff_key([...$init, ...$fields], array_flip($drop)))));

$empty = (string) tempnam(sys_get_temp_dir(), 'ripht-boot-empty');
$readFailure = (string) tempnam(sys_get_temp_dir(), 'ripht-boot-read-failure');
$missingDependency = var_export($readFailure . '.missing', true);
file_put_contents($readFailure, <<<PHP
    <?php

    @require {$missingDependency};
    PHP);

$declares = static fn (?array $apps, ?array $secretKeys = []): Closure => static fn (mixed $seen): bool => is_array($seen) && $seen['apps'] === $apps && $seen['secretKeys'] === $secretKeys && $seen['config'] === ['app' => 'main'];
$bare = $declares(null, null);
$is = static fn (string $answer): Closure => static fn (mixed $seen): bool => $seen === $answer;
$faults = static fn (string $prefix): Closure => static fn (mixed $seen): bool => is_string($seen) && str_starts_with($seen, $prefix);

$cases = [
    'valid' => [$crafted([]), $declares(['main'])],
    'app missing' => [$crafted([], ['app']), $declares(['main'])],
    'app ../x' => [$crafted(['app' => '../x']), $bare],
    'app Main' => [$crafted(['app' => 'Main']), $bare],
    'app int' => [$crafted(['app' => 5]), $bare],
    'app array' => [$crafted(['app' => ['a']]), $bare],
    'secret_keys valid' => [$crafted(['secret_keys' => ['token']]), $declares(['main'], ['token'])],
    'secret_keys string' => [$crafted(['secret_keys' => 'x']), $bare],
    'secret_keys map' => [$crafted(['secret_keys' => ['a' => 'token']]), $bare],
    'secret_keys ints' => [$crafted(['secret_keys' => [1]]), $bare],
    'config_snapshot string' => [$crafted(['config_snapshot' => 'notarray']), $faults('HostFault:child_boot_failed: ')],
    'boot_path int' => [$crafted(['boot_path' => 5]), $faults('HostFault:child_boot_failed: ')],
    'boot_path NUL' => [$crafted(['boot_path' => "{$nests}\0x"]), $faults('HostFault:child_boot_failed: realpath()')],
    'boot_path empty' => [$crafted(['boot_path' => '']), $is('Refused:boot_missing')],
    'boot_path directory' => [$crafted(['boot_path' => __DIR__]), $is('Refused:boot_missing')],
    'boot_path not PHP' => [$crafted(['boot_path' => $empty]), $is('Refused:boot_invalid')],
    'boot dependency read failure' => [$crafted(['boot_path' => $readFailure]), $is('Refused:boot_failed')],
    'protocol skew' => [$crafted(['protocol' => ProcessCodec::PROTOCOL - 1]), $is('Refused:init_protocol_mismatch')],
    'protocol skew, app "0"' => [$crafted(['protocol' => ProcessCodec::PROTOCOL - 1, 'app' => '0']), $is('Refused:init_protocol_mismatch')],
    'app with a trailing newline' => [$crafted(['app' => "indexer\n"]), $bare],
    'app of 65 bytes' => [$crafted(['app' => str_repeat('a', 65)]), $bare],
    'app of 64 bytes' => [$crafted(['app' => str_repeat('a', 64)]), $declares(['main', str_repeat('a', 64)])],
    'app "5"' => [$crafted(['app' => '5']), $bare],
    'app "-1"' => [$crafted(['app' => '-1']), $bare],
    'protocol skew, bad fields' => [$crafted(['protocol' => ProcessCodec::PROTOCOL - 1, 'app' => 5, 'boot_path' => "\0"]), $is('Refused:init_protocol_mismatch')],
    'corrupt bytes' => [$exchange(Frame::encode('{"protocol":')), $is('Refused:init_frame_corrupt')],
    'not an object' => [$exchange(Frame::encode('5')), $is('Refused:init_frame_corrupt')],
    'oversized frame' => [$exchange(pack('N', Frame::MAX_BODY + 1)), $is('HostFault:child_boot_failed: frame_too_large: ' . (Frame::MAX_BODY + 1))],
    'EOF before a full frame' => [$exchange(substr(Frame::encode('{"protocol":8}'), 0, 6), halfClose: true), $is('HostFault:init_frame_eof')],
];
unlink($readFailure);
unlink($empty);
foreach ($cases as $label => [$answer, $expect]) {
    $assert($expect($answer), "crafted init, {$label}: the child answers: " . json_encode($answer));
}

/**
 * 6) Seeded fuzz: each init keeps a valid value in most fields and a hostile one in one to
 *    three, crossed with a good or skewed protocol. Every init gets a decoded reply; none
 *    leaves the child dead without one.
 */
$fuzzSeed = 3205;
$fuzzCount = 300;
$hostile = ['0', '5', '-1', '123', '07', '1e3', '', ' ', 'Main', "a\0b", 'é', '日本', '😀', str_repeat('x', 100_000), [], ['a'], ['k' => ['n' => [1, [true]]]], true, false, 1.5, -2.25, 0, 7, PHP_INT_MAX, null];
$missing = new stdClass();
$pools = [
    'app' => [...$hostile, 'indexer', $missing],
    'boot_path' => [...$hostile, __DIR__, "{$nests}\0", $missing],
    'config_snapshot' => [...$hostile, $missing],
    'secret_keys' => [...$hostile, ['token', 'b'], $missing],
];
$protocols = [ProcessCodec::PROTOCOL, ProcessCodec::PROTOCOL, ProcessCodec::PROTOCOL - 1, '8', null, $missing];
mt_srand($fuzzSeed);
$fuzzStarted = hrtime(true);
$dead = [];
for ($i = 0; $i < $fuzzCount; $i++) {
    $fields = [];
    $drop = [];
    $names = array_keys($pools);
    for ($k = mt_rand(1, 3); $k > 0; $k--) {
        $field = $names[mt_rand(0, count($names) - 1)];
        $fields[$field] = $pools[$field][mt_rand(0, count($pools[$field]) - 1)];
    }
    $fields['protocol'] = $protocols[mt_rand(0, count($protocols) - 1)];
    foreach ($fields as $field => $pick) {
        if ($pick === $missing) {
            unset($fields[$field]);
            $drop[] = $field;
        }
    }
    $answer = $crafted($fields, $drop);
    if ($answer === 'no_reply' || $answer === 'HostFault:child_no_reply') {
        $dead[] = $i;
    }
}
$fuzzSeconds = (hrtime(true) - $fuzzStarted) / 1e9;
$assert($dead === [], "fuzz (seed {$fuzzSeed}, {$fuzzCount} inits): every init gets a reply; dead at " . json_encode(array_slice($dead, 0, 10)));
fwrite(STDERR, sprintf("fuzz: %d inits in %.2f s\n", $fuzzCount, $fuzzSeconds));

echo json_encode(['ok' => $failures === [], 'failures' => $failures], JSON_PRETTY_PRINT), "\n";
exit($failures === [] ? 0 : 1);
