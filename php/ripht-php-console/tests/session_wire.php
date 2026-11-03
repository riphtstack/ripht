<?php

declare(strict_types=1);

/*
 * SESSION WIRE — the PHP half of the console session protocol, checked against the Rust handler.
 *
 * The config body is compared, decoded, against the fixture the Rust handler's own tests decode, so a
 * drift on either side fails here. Its env object holds exactly SessionWire::ENV_NAMES, a caller's bad
 * env set throws without echoing it, and an over-long value is sent as unset. Inbound bodies are
 * decoded into their objects, malformed ones must throw a ConsoleFault whose message never echoes frame
 * content, and an oversized render is refused before it would reach the transport. No natives, no
 * terminal.
 *
 * Run from the package root with `composer run test:wire`.
 */

require __DIR__ . '/../vendor/autoload.php';

use Ripht\Console\Native\ConsoleFault;
use Ripht\Console\Render\InputField;
use Ripht\Console\Render\Message;
use Ripht\Console\Render\Spinner;
use Ripht\Console\Render\Tone;
use Ripht\Console\Render\Wire;
use Ripht\Console\Session\CapturedFrame;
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

/** @return array<string, mixed> */
$decodeObject = static function (string $json): array {
    $decoded = json_decode($json, true, 512, JSON_THROW_ON_ERROR);
    if (!is_array($decoded) || array_is_list($decoded)) {
        throw new \LogicException('expected a JSON object');
    }

    return $decoded;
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

$processEnv = $decodeObject(SessionWire::config(SessionMode::Inline, Brand::default()));
$check(
    is_array($processEnv['env'] ?? null)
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

$ready = SessionWire::decode('{"v":3,"ready":true}');
$check($ready instanceof Ready, 'the ready frame decodes to Ready');

$refusal = SessionWire::decode('{"v":3,"refused":"peer_stalled","detail":"outbox full"}');
$check(
    $refusal instanceof Refusal && $refusal->code === RefusalCode::PeerStalled && $refusal->detail === 'outbox full',
    'a refusal frame decodes to Refusal with its code and detail',
);

$ctrlA = SessionWire::decode(
    '{"v":3,"event":{"kind":"key","code":null,"char":"a","ctrl":true,"alt":false,"shift":false,"meta":false}}',
);
$check(
    $ctrlA instanceof KeyEvent && $ctrlA->code === null && $ctrlA->char === 'a'
        && $ctrlA->ctrl && !$ctrlA->alt && !$ctrlA->shift && !$ctrlA->meta,
    'ctrl+a decodes to a char KeyEvent with only ctrl set',
);

$enter = SessionWire::decode(
    '{"v":3,"event":{"kind":"key","code":"enter","char":null,"ctrl":false,"alt":false,"shift":false,"meta":false}}',
);
$check(
    $enter instanceof KeyEvent && $enter->code === KeyCode::Enter && $enter->char === null && !$enter->ctrl,
    'the enter code decodes to KeyCode::Enter',
);

$f5 = SessionWire::decode(
    '{"v":3,"event":{"kind":"key","code":"f5","char":null,"ctrl":false,"alt":false,"shift":true,"meta":false}}',
);
$check($f5 instanceof KeyEvent && $f5->code === KeyCode::F5 && $f5->shift, 'f5 decodes to KeyCode::F5');

$backTab = SessionWire::decode(
    '{"v":3,"event":{"kind":"key","code":"backtab","char":null,"ctrl":false,"alt":false,"shift":false,"meta":false}}',
);
$check($backTab instanceof KeyEvent && $backTab->code === KeyCode::BackTab, 'backtab decodes to KeyCode::BackTab');

$resize = SessionWire::decode('{"v":3,"event":{"kind":"resize","columns":120,"rows":40}}');
$check(
    $resize instanceof ResizeEvent && $resize->columns === 120 && $resize->rows === 40,
    'a resize event decodes to ResizeEvent with its size',
);

$refuses('{"v":3,"ready":true,"sentinel_key":"sentinel_value"}', 'an unknown top-level field');
$refuses(
    '{"v":3,"event":{"kind":"resize","columns":1,"rows":1,"sentinel_key":"sentinel_value"}}',
    'an unknown event field',
);
$refuses('{"v":"sentinel","ready":true}', 'a wrong v');
$refuses('{"v":4,"ready":true}', 'a newer v');
$refuses(
    '{"v":3,"event":{"kind":"key","code":"sentinel_key","char":null,"ctrl":false,"alt":false,"shift":false,"meta":false}}',
    'an unknown key code',
);
$refuses('{"v":3,"refused":"sentinel_code","detail":"x"}', 'an unknown refusal code');
$refuses('{"v":3,"event":{"kind":"sentinel_kind"}}', 'an unknown event kind');
$refuses('sentinel not json', 'a body that is not JSON');
$refuses('{"v":2,"ready":true}', 'a frame from a handler one wire version behind');

$check(
    Wire::encode([new Spinner('sentinel-free')])['elements'] === [['kind' => 'spinner', 'message' => 'sentinel-free']],
    'a spinner encodes its message only: the engine owns the frame',
);

$secret = 'sëcret-value';
$masked = json_encode(Wire::encode([new InputField('Password', $secret, 12, mask: true)]), JSON_THROW_ON_ERROR);
$check(!str_contains($masked, $secret), 'a masked input never places its secret on the render wire');
$maskedFrame = $decodeObject($masked);
$maskedElements = $maskedFrame['elements'] ?? null;
$maskedInput = is_array($maskedElements) ? ($maskedElements[0] ?? null) : null;
$check(
    is_array($maskedInput) && ($maskedInput['value'] ?? null) === str_repeat('*', 12),
    'a masked input sends one placeholder per UTF-8 character',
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

$capture = $decodeObject(SessionWire::capture(80, 24, Brand::default()));
$check($capture['mode'] === 'capture' && $capture['columns'] === 80 && $capture['rows'] === 24, 'a capture config carries its mode and size');
$check($capture['env'] === array_fill_keys(SessionWire::ENV_NAMES, null), 'a capture config sends no environment');
$check($capture['brand'] === $processEnv['brand'], 'a capture config carries the brand as a terminal config does');
foreach ([[0, 24], [80, 0], [1001, 24], [80, 1001]] as [$columns, $rows]) {
    try {
        SessionWire::capture($columns, $rows, Brand::default());
        $check(false, "a {$columns}x{$rows} capture throws");
    } catch (\InvalidArgumentException) {
    }
}
$check(
    json_decode(SessionWire::press(3, new KeyEvent(KeyCode::PageDown, null, ctrl: true)), true) === ['v' => 3, 'press' => ['id' => 3, 'code' => 'pagedown', 'char' => null, 'ctrl' => true, 'alt' => false, 'shift' => false, 'meta' => false]],
    'a press body names its key as a key event does',
);
$pressed = $decodeObject(SessionWire::press(4, new KeyEvent(null, 'é')));
$press = $pressed['press'] ?? null;
$check(is_array($press) && ($press['char'] ?? null) === 'é', 'a press body carries a character');
foreach ([[null, null], [KeyCode::Down, 'x'], [null, 'ab'], [null, '']] as [$code, $char]) {
    try {
        SessionWire::press(9, new KeyEvent($code, $char));
        $check(false, 'a press that is not exactly one key throws: ' . json_encode([$code?->name, $char]));
    } catch (\InvalidArgumentException) {
    }
}
$check(json_decode(SessionWire::resize(5, 60, 12), true) === ['v' => 3, 'resize' => ['id' => 5, 'columns' => 60, 'rows' => 12]], 'a resize body');
$check(json_decode(SessionWire::flush(6), true) === ['v' => 3, 'flush' => ['id' => 6]], 'a flush body');

$frame = SessionWire::decode('{"v":3,"event":{"kind":"frame","seq":6,"text":"hello\n"}}');
$check($frame instanceof CapturedFrame && $frame->seq === 6 && $frame->text === "hello\n", 'a frame event decodes to its seq and text');
$answered = SessionWire::decode('{"v":3,"event":{"kind":"key","code":"down","char":null,"ctrl":false,"alt":false,"shift":false,"meta":false,"seq":3}}');
$check($answered instanceof KeyEvent && $answered->code === KeyCode::Down && $answered->seq === 3, 'a key event carries the seq of the press it answers');
$resized = SessionWire::decode('{"v":3,"event":{"kind":"resize","columns":60,"rows":12,"seq":5}}');
$check($resized instanceof ResizeEvent && $resized->seq === 5, 'a resize event carries the seq of the resize it answers');
$typed = SessionWire::decode('{"v":3,"event":{"kind":"key","code":null,"char":"a","ctrl":false,"alt":false,"shift":false,"meta":false}}');
$check($typed instanceof KeyEvent && $typed->seq === null, 'a key from a terminal carries no seq');
$controlRefusal = SessionWire::decode('{"v":3,"refused":"control_invalid","detail":"press.id must be a non-negative integer"}');
$check($controlRefusal instanceof Refusal && $controlRefusal->code === RefusalCode::ControlInvalid, 'a control_invalid refusal decodes');
$refuses('{"v":3,"event":{"kind":"frame","seq":1}}', 'a frame event without text');
$refuses('{"v":3,"event":{"kind":"frame","seq":-1,"text":"sentinel"}}', 'a frame event with a negative seq');
$refuses('{"v":3,"event":{"kind":"frame","seq":1,"text":7}}', 'a frame event whose text is not a string');
$refuses('{"v":3,"event":{"kind":"key","code":"down","char":null,"ctrl":false,"alt":false,"shift":false,"meta":false,"seq":"sentinel"}}', 'a key event with a non-integer seq');

echo json_encode(['ok' => $failures === [], 'failures' => $failures], JSON_PRETTY_PRINT), "\n";
exit($failures === [] ? 0 : 1);
