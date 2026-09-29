<?php

declare(strict_types=1);

/**
 * SESSION WIRE — the PHP half of the console session protocol, checked against the Rust handler.
 *
 * The config body is compared, decoded, against the fixture the Rust handler's own tests decode, so a
 * drift on either side fails here. Its env object holds exactly SessionWire::ENV_NAMES, a caller's bad
 * env set throws without echoing it, and an over-long value is sent as unset. Inbound bodies are
 * decoded into their objects, malformed ones must throw a ConsoleFault whose message never echoes frame
 * content, and an oversized render is refused before it would reach the transport. No natives, no
 * terminal.
 *
 * Run (from the package root): ~/.ripht/php/bin/php tests/session_wire.php
 */

require __DIR__ . '/../vendor/autoload.php';

use Ripht\Console\Native\ConsoleFault;
use Ripht\Console\Render\Message;
use Ripht\Console\Render\Spinner;
use Ripht\Console\Render\Tone;
use Ripht\Console\Render\Wire;
use Ripht\Console\Session\Ready;
use Ripht\Console\Session\Refusal;
use Ripht\Console\Session\RefusalCode;
use Ripht\Console\Session\SessionMode;
use Ripht\Console\Session\SessionWire;
use Ripht\Console\Terminal\KeyCode;
use Ripht\Console\Terminal\KeyEvent;
use Ripht\Console\Terminal\ResizeEvent;
use Ripht\Console\Theme\Brand;

/** @var list<string> $failures */
$failures = [];
$check = static function (bool $cond, string $label) use (&$failures): void {
    if (!$cond) {
        $failures[] = $label;
    }
};

/** Every malformed frame carries the word `sentinel`; a refusal reason must never repeat it. */
$refuses = static function (string $body, string $label) use ($check): void {
    try {
        SessionWire::decode($body);
        $check(false, "{$label}: throws ConsoleFault");
    } catch (ConsoleFault $fault) {
        $check(!str_contains($fault->getMessage(), 'sentinel'), "{$label}: reason does not echo the frame");
    }
};

/** Copied fresh from the Rust crate by `cargo xtask php-runtime`, so this check always meets the current fixture. */
$fixturePath = __DIR__ . '/fixtures/session-config.json';
if (!is_file($fixturePath)) {
    fwrite(STDERR, "tests/fixtures/session-config.json is missing; run `cargo xtask php-runtime` from the Ripht repository root\n");
    exit(1);
}
$fixture = file_get_contents($fixturePath);
$check($fixture !== false, 'the Rust session-config fixture is readable');
/** The fixture's environment: `TERM` set, every other name unset. */
$fixtureEnv = array_fill_keys(SessionWire::ENV_NAMES, null);
$fixtureEnv['TERM'] = 'xterm-256color';
$check(
    json_decode((string) $fixture, true, 512, JSON_THROW_ON_ERROR)
        === json_decode(
            SessionWire::config(SessionMode::Inline, Brand::default(), $fixtureEnv),
            true,
            512,
            JSON_THROW_ON_ERROR,
        ),
    'config(Inline, Brand::default(), fixture env) matches the Rust fixture 1:1',
);

$processEnv = json_decode(SessionWire::config(SessionMode::Inline, Brand::default()), true, 512, JSON_THROW_ON_ERROR);
$check(
    is_array($processEnv) && is_array($processEnv['env'] ?? null)
        && array_keys($processEnv['env']) === SessionWire::ENV_NAMES
        && array_all($processEnv['env'], static fn (mixed $value): bool => $value === null || is_string($value)),
    'config() without env reads every ENV_NAMES name, in order, as null or a string',
);

/** Every bad env carries the word `sentinel`; the refusal must never repeat it. */
$missingEnv = array_fill_keys(SessionWire::ENV_NAMES, 'sentinel_value');
unset($missingEnv['LANG']);
$badEnvs = [
    'an env missing a name' => $missingEnv,
    'an env with an extra name' => [
        ...array_fill_keys(SessionWire::ENV_NAMES, 'sentinel_value'),
        'SENTINEL_KEY' => 'sentinel_value',
    ],
];
foreach ($badEnvs as $label => $badEnv) {
    try {
        SessionWire::config(SessionMode::Inline, Brand::default(), $badEnv);
        $check(false, "{$label}: throws InvalidArgumentException");
    } catch (\InvalidArgumentException $fault) {
        $check(!str_contains($fault->getMessage(), 'sentinel'), "{$label}: reason does not echo the env");
    }
}

$longEnv = [...$fixtureEnv, 'LANG' => str_repeat('x', 300)];
$long = json_decode(
    SessionWire::config(SessionMode::Inline, Brand::default(), $longEnv),
    true,
    512,
    JSON_THROW_ON_ERROR,
);
$check(
    is_array($long) && is_array($long['env'] ?? null)
        && $long['env']['LANG'] === null && $long['env']['TERM'] === 'xterm-256color',
    'a 300-byte env value is sent as null',
);

$badBytesEnv = [...$fixtureEnv, 'LANG' => "en_US.\xff\xfe"];
$badBytes = json_decode(
    SessionWire::config(SessionMode::Inline, Brand::default(), $badBytesEnv),
    true,
    512,
    JSON_THROW_ON_ERROR,
);
$check(
    is_array($badBytes) && is_array($badBytes['env'] ?? null) && $badBytes['env']['LANG'] === null,
    'an env value that is not UTF-8 is sent as null instead of failing the config',
);

$alt = json_decode(SessionWire::config(SessionMode::Alt, Brand::default()), true, 512, JSON_THROW_ON_ERROR);
$check(is_array($alt) && $alt['mode'] === 'alt', 'config(Alt) carries mode "alt"');

$ready = SessionWire::decode('{"v":2,"ready":true}');
$check($ready instanceof Ready, 'the ready frame decodes to Ready');

$refusal = SessionWire::decode('{"v":2,"refused":"peer_stalled","detail":"outbox full"}');
$check(
    $refusal instanceof Refusal && $refusal->code === RefusalCode::PeerStalled && $refusal->detail === 'outbox full',
    'a refusal frame decodes to Refusal with its code and detail',
);

$ctrlA = SessionWire::decode(
    '{"v":2,"event":{"kind":"key","code":null,"char":"a","ctrl":true,"alt":false,"shift":false,"meta":false}}',
);
$check(
    $ctrlA instanceof KeyEvent && $ctrlA->code === null && $ctrlA->char === 'a'
        && $ctrlA->ctrl && !$ctrlA->alt && !$ctrlA->shift && !$ctrlA->meta,
    'ctrl+a decodes to a char KeyEvent with only ctrl set',
);

$enter = SessionWire::decode(
    '{"v":2,"event":{"kind":"key","code":"enter","char":null,"ctrl":false,"alt":false,"shift":false,"meta":false}}',
);
$check(
    $enter instanceof KeyEvent && $enter->code === KeyCode::Enter && $enter->char === null && !$enter->ctrl,
    'the enter code decodes to KeyCode::Enter',
);

$f5 = SessionWire::decode(
    '{"v":2,"event":{"kind":"key","code":"f5","char":null,"ctrl":false,"alt":false,"shift":true,"meta":false}}',
);
$check($f5 instanceof KeyEvent && $f5->code === KeyCode::F5 && $f5->shift, 'f5 decodes to KeyCode::F5');

$backTab = SessionWire::decode(
    '{"v":2,"event":{"kind":"key","code":"backtab","char":null,"ctrl":false,"alt":false,"shift":false,"meta":false}}',
);
$check($backTab instanceof KeyEvent && $backTab->code === KeyCode::BackTab, 'backtab decodes to KeyCode::BackTab');

$resize = SessionWire::decode('{"v":2,"event":{"kind":"resize","columns":120,"rows":40}}');
$check(
    $resize instanceof ResizeEvent && $resize->columns === 120 && $resize->rows === 40,
    'a resize event decodes to ResizeEvent with its size',
);

$refuses('{"v":2,"ready":true,"sentinel_key":"sentinel_value"}', 'an unknown top-level field');
$refuses(
    '{"v":2,"event":{"kind":"resize","columns":1,"rows":1,"sentinel_key":"sentinel_value"}}',
    'an unknown event field',
);
$refuses('{"v":"sentinel","ready":true}', 'a wrong v');
$refuses('{"v":3,"ready":true}', 'a newer v');
$refuses(
    '{"v":2,"event":{"kind":"key","code":"sentinel_key","char":null,"ctrl":false,"alt":false,"shift":false,"meta":false}}',
    'an unknown key code',
);
$refuses('{"v":2,"refused":"sentinel_code","detail":"x"}', 'an unknown refusal code');
$refuses('{"v":2,"event":{"kind":"sentinel_kind"}}', 'an unknown event kind');
$refuses('sentinel not json', 'a body that is not JSON');
$refuses('{"v":1,"ready":true,"sentinel":1}', 'a version-one frame from an older handler');

$check(
    Wire::encode([new Spinner('sentinel-free')])['elements'] === [['kind' => 'spinner', 'message' => 'sentinel-free']],
    'a spinner encodes its message only: the engine owns the frame',
);

$small = [new Message(Tone::Info, 'hello')];
$check(
    SessionWire::render($small) === json_encode(Wire::encode($small), JSON_THROW_ON_ERROR),
    'render() is the JSON of the render wire',
);

$oversized = [new Message(Tone::Info, str_repeat('x', SessionWire::MAX_FRAME))];
try {
    SessionWire::render($oversized);
    $check(false, 'a render over MAX_FRAME throws ConsoleFault');
} catch (ConsoleFault $fault) {
    $bytes = strlen(json_encode(Wire::encode($oversized), JSON_THROW_ON_ERROR));
    $check(
        $fault->getMessage() === ConsoleFault::frameTooLarge($bytes)->getMessage(),
        'a render over MAX_FRAME throws ConsoleFault::frameTooLarge with its size',
    );
}

echo json_encode(['ok' => $failures === [], 'failures' => $failures], JSON_PRETTY_PRINT), "\n";
exit($failures === [] ? 0 : 1);
