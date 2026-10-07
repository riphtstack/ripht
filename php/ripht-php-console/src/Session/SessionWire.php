<?php

declare(strict_types=1);

namespace Ripht\Console\Session;

use Ripht\Console\Contract\Element;
use Ripht\Console\Contract\TerminalEvent;
use Ripht\Console\Exception\InvalidArgument;
use Ripht\Console\Native\ConsoleFault;
use Ripht\Console\Render\Wire;
use Ripht\Console\Terminal\KeyCode;
use Ripht\Console\Terminal\KeyEvent;
use Ripht\Console\Terminal\ResizeEvent;
use Ripht\Console\Theme\Brand;
use Ripht\Console\Theme\Glyph;
use Ripht\Console\Theme\GroundRamp;
use Ripht\Console\Theme\Swatch;

/**
 * Builds and parses the bodies of the console session protocol — the single source of truth for their
 * field names, mirroring the Rust handler (`ripht-console` `session.rs`) 1:1. Framing
 * (`[u32-BE len][body]`) is the transport's job; every method here deals in one JSON body.
 *
 * ```text
 * PHP -> config    {"v":3,"mode":…,"brand":{…},"env":{…}}        config()
 * PHP <- ready     {"v":3,"ready":true}                          decode() -> Ready
 * PHP -> render …  {"v":3,"elements":[…]}                        render()
 * PHP <- event …   {"v":3,"event":{"kind":"key"|"resize",…}}     decode() -> TerminalEvent
 * PHP <- refusal   {"v":3,"refused":<code>,"detail":<text>}      decode() -> Refusal
 * ```
 *
 * Decoding is destructive with the Rust decoder's discipline: every known field is taken out of its
 * object, every field is required, and anything left over is refused. A refusal reason names only
 * fields this decoder knows, never a value or an unknown key, because those came from the frame.
 */
final class SessionWire
{
    /** The session frame version, shared with the render wire's `v`. */
    public const int VERSION = Wire::VERSION;

    /** The largest body the handler accepts, in bytes; a larger render is refused before sending. */
    public const int MAX_FRAME = 16 * 1024 * 1024;

    /**
     * The environment variables the handler decides terminal facts from, in the order `config.env`
     * carries them. Mirrors Rust `facts::ENV_NAMES`; the handler refuses a missing or extra name. `CI`
     * is deliberately absent there too: the handler leaves color off for a colorless `TERM` even under a
     * CI runner, where anstream would turn it on.
     *
     * @var list<non-empty-string>
     */
    public const array ENV_NAMES = [
        'TERM',
        'COLORTERM',
        'COLORFGBG',
        'NO_COLOR',
        'CLICOLOR',
        'CLICOLOR_FORCE',
        'COLUMNS',
        'LC_ALL',
        'LC_CTYPE',
        'LANG',
        'RIPHT_THEME',
    ];

    /** The most columns or rows a capture session takes; the handler refuses more. */
    public const int MAX_CAPTURE_SIZE = 1000;

    /**
     * The longest environment value sent, in bytes. The handler refuses a longer one, and none of
     * {@see self::ENV_NAMES} has a meaningful value that long, so a longer value is sent as unset.
     */
    private const int MAX_ENV_VALUE = 256;

    /**
     * The body of the config frame, the first frame PHP sends on a session. The environment is read
     * here, on PHP's own thread, because the handler never reads the process environment itself.
     *
     * @param array<string, ?string>|null $env every name in {@see self::ENV_NAMES} and no other, `null`
     *                                         meaning unset; omitted, the process environment is read
     */
    public static function config(SessionMode $mode, Brand $brand, ?array $env = null): string
    {
        return self::encode([
            'v' => self::VERSION,
            'mode' => $mode->value,
            'brand' => self::brand($brand),
            'env' => self::env($env),
        ]);
    }

    /**
     * The config body of a capture session: one that draws on no terminal and sends each flushed frame
     * back as text, `$columns` by `$rows`. No environment is sent, because a capture session renders
     * from fixed facts. A size outside 1 to {@see self::MAX_CAPTURE_SIZE} is a bug in the call.
     */
    public static function capture(int $columns, int $rows, Brand $brand): string
    {
        return self::encode([
            'v' => self::VERSION,
            'mode' => 'capture',
            'columns' => self::captureSize($columns, 'columns'),
            'rows' => self::captureSize($rows, 'rows'),
            'brand' => self::brand($brand),
            'env' => array_fill_keys(self::ENV_NAMES, null),
        ]);
    }

    /**
     * A capture session's control body: `$key` passed through the session, answered by its key event.
     * A key that is not exactly one named key or one character is a bug in the call.
     */
    public static function press(int $id, KeyEvent $key): string
    {
        if (($key->code === null) === ($key->char === null) || ($key->char !== null && mb_strlen($key->char, 'UTF-8') !== 1)) {
            throw InvalidArgument::value('press', 'must be exactly one named key or one character');
        }

        return self::encode(['v' => self::VERSION, 'press' => [
            'id' => self::controlId($id),
            'code' => $key->code === null ? null : strtolower($key->code->name),
            'char' => $key->char,
            'ctrl' => $key->ctrl,
            'alt' => $key->alt,
            'shift' => $key->shift,
            'meta' => $key->meta,
        ]]);
    }

    /** A capture session's control body: a new size, answered by a resize event. */
    public static function resize(int $id, int $columns, int $rows): string
    {
        return self::encode(['v' => self::VERSION, 'resize' => [
            'id' => self::controlId($id),
            'columns' => self::captureSize($columns, 'columns'),
            'rows' => self::captureSize($rows, 'rows'),
        ]]);
    }

    /** A capture session's control body: draw now, answered by one frame event carrying `$id`. */
    public static function flush(int $id): string
    {
        return self::encode(['v' => self::VERSION, 'flush' => ['id' => self::controlId($id)]]);
    }

    /**
     * The body of one render frame. Refused here past {@see self::MAX_FRAME}: the handler would treat
     * the length prefix as a corrupt stream and end the session.
     *
     * @param list<Element> $elements
     */
    public static function render(array $elements): string
    {
        $body = self::encode(Wire::encode($elements));

        if (strlen($body) > self::MAX_FRAME) {
            throw ConsoleFault::frameTooLarge(strlen($body));
        }

        return $body;
    }

    /** Decodes one body the handler sent: its ready frame, one terminal event, or its refusal. */
    public static function decode(string $body): Ready|Refusal|TerminalEvent|CapturedFrame
    {
        try {
            $value = json_decode($body, false, 512, JSON_THROW_ON_ERROR);
        } catch (\JsonException $fault) {
            throw ConsoleFault::badFrame('body is not valid JSON', $fault);
        }

        $fields = self::object($value, 'frame');
        if (self::take($fields, 'v') !== self::VERSION) {
            throw ConsoleFault::badFrame('frame.v must be ' . self::VERSION);
        }

        $decoded = match (true) {
            array_key_exists('ready', $fields) => self::ready(self::take($fields, 'ready')),
            array_key_exists('event', $fields) => self::event(self::take($fields, 'event')),
            array_key_exists('refused', $fields) => self::refusal($fields),
            default => throw ConsoleFault::badFrame('frame is not a ready, event, or refusal frame'),
        };
        self::finish($fields, 'frame');

        return $decoded;
    }

    private static function captureSize(int $count, string $what): int
    {
        if ($count < 1 || $count > self::MAX_CAPTURE_SIZE) {
            throw InvalidArgument::value("capture {$what}", 'must be from 1 to ' . self::MAX_CAPTURE_SIZE . ", got {$count}");
        }

        return $count;
    }

    private static function controlId(int $id): int
    {
        if ($id < 0) {
            throw InvalidArgument::value('control id', 'must be nonnegative');
        }

        return $id;
    }

    /** @return array<string, mixed> */
    private static function brand(Brand $brand): array
    {
        return [
            'accent' => [
                'dark' => self::ramp($brand->accent->dark),
                'light' => self::ramp($brand->accent->light),
            ],
            'marks' => [
                'wedge' => self::glyph($brand->marks->wedge),
                'chevron' => self::glyph($brand->marks->chevron),
                'star' => self::glyph($brand->marks->star),
                'success' => self::glyph($brand->marks->success),
                'error' => self::glyph($brand->marks->error),
                'warn' => self::glyph($brand->marks->warn),
                'info' => self::glyph($brand->marks->info),
                'prompt' => self::glyph($brand->marks->prompt),
                'cursor' => self::glyph($brand->marks->cursor),
            ],
        ];
    }

    /**
     * `config.env`, keyed in {@see self::ENV_NAMES} order. A caller-supplied set with a missing or extra
     * name is a caller bug, refused naming only the missing {@see self::ENV_NAMES} entries, never a key
     * or value the caller supplied.
     *
     * @param array<string, ?string>|null $env
     * @return array<string, ?string>
     */
    private static function env(?array $env): array
    {
        if ($env === null) {
            $env = [];
            foreach (self::ENV_NAMES as $name) {
                $value = getenv($name);
                $env[$name] = $value === false ? null : $value;
            }
        }

        $missing = array_diff(self::ENV_NAMES, array_keys($env));
        if ($missing !== []) {
            throw InvalidArgument::value('env', 'is missing ' . implode(', ', $missing));
        }
        if (count($env) !== count(self::ENV_NAMES)) {
            throw InvalidArgument::value('env', 'holds a name outside SessionWire::ENV_NAMES');
        }

        $sent = [];
        foreach (self::ENV_NAMES as $name) {
            $value = $env[$name];
            if ($value !== null && !is_string($value)) {
                throw InvalidArgument::value("env.{$name}", 'must be a string or null');
            }
            $sent[$name] = $value !== null && self::sendable($value) ? $value : null;
        }

        return $sent;
    }

    /**
     * Whether an environment value can travel: at most {@see self::MAX_ENV_VALUE} bytes, and valid UTF-8,
     * because the frame is JSON and the handler reads strings. A value failing either is sent as unset;
     * refusing it instead would stop a session from opening over a locale variable nobody can read.
     */
    private static function sendable(string $value): bool
    {
        return strlen($value) <= self::MAX_ENV_VALUE && mb_check_encoding($value, 'UTF-8');
    }

    private static function encode(mixed $value): string
    {
        try {
            return json_encode($value, JSON_THROW_ON_ERROR);
        } catch (\JsonException $fault) {
            throw InvalidArgument::value('console frame', 'must contain JSON-encodable values', $fault);
        }
    }

    /** @return array{rule: array{rgb: int, indexed: int}, mark: array{rgb: int, indexed: int}, accent: array{rgb: int, indexed: int}} */
    private static function ramp(GroundRamp $ramp): array
    {
        return [
            'rule' => self::swatch($ramp->rule),
            'mark' => self::swatch($ramp->mark),
            'accent' => self::swatch($ramp->accent),
        ];
    }

    /** @return array{rgb: int, indexed: int} */
    private static function swatch(Swatch $swatch): array
    {
        return ['rgb' => $swatch->rgb, 'indexed' => $swatch->indexed];
    }

    /** @return array{unicode: string, ascii: string} */
    private static function glyph(Glyph $glyph): array
    {
        return ['unicode' => $glyph->unicode, 'ascii' => $glyph->ascii];
    }

    private static function ready(mixed $value): Ready
    {
        if ($value !== true) {
            throw ConsoleFault::badFrame('frame.ready must be true');
        }

        return new Ready();
    }

    /** @param array<array-key, mixed> $fields */
    private static function refusal(array &$fields): Refusal
    {
        $token = self::take($fields, 'refused');
        $code = is_string($token) ? RefusalCode::tryFrom($token) : null;
        if ($code === null) {
            throw ConsoleFault::badFrame('frame.refused is not a known refusal code');
        }

        $detail = self::take($fields, 'detail');
        if (!is_string($detail)) {
            throw ConsoleFault::badFrame('frame.detail must be a string');
        }

        return new Refusal($code, $detail);
    }

    /**
     * An event in the shape of the {@see \Ripht\Console\Terminal} event classes. The handler requests
     * no mouse, focus, or paste reporting, so only keys and resizes arrive.
     */
    private static function event(mixed $value): TerminalEvent|CapturedFrame
    {
        $fields = self::object($value, 'event');

        $event = match (self::take($fields, 'kind')) {
            'key' => self::key($fields),
            'resize' => new ResizeEvent(
                columns: self::cells($fields, 'columns'),
                rows: self::cells($fields, 'rows'),
                seq: self::seq($fields),
            ),
            'frame' => new CapturedFrame(
                seq: self::id($fields),
                text: self::text($fields),
            ),
            default => throw ConsoleFault::badFrame('event.kind must be "key", "resize" or "frame"'),
        };
        self::finish($fields, 'event');

        return $event;
    }

    /** @param array<array-key, mixed> $fields */
    private static function key(array &$fields): KeyEvent
    {
        $token = self::take($fields, 'code');
        $code = $token === null ? null : self::keyCode($token);

        $char = self::take($fields, 'char');
        if ($char !== null && (!is_string($char) || !mb_check_encoding($char, 'UTF-8') || mb_strlen($char, 'UTF-8') !== 1)) {
            throw ConsoleFault::badFrame('event.char must be null or one UTF-8 character');
        }
        if (($code === null) === ($char === null)) {
            throw ConsoleFault::badFrame('event must carry exactly one of code and char');
        }

        return new KeyEvent(
            code: $code,
            char: $char,
            ctrl: self::flag($fields, 'ctrl'),
            alt: self::flag($fields, 'alt'),
            shift: self::flag($fields, 'shift'),
            meta: self::flag($fields, 'meta'),
            seq: self::seq($fields),
        );
    }

    /**
     * The id of the capture-mode control a key or resize event answers, present only in a capture
     * session.
     *
     * @param array<array-key, mixed> $fields
     */
    private static function seq(array &$fields): ?int
    {
        return array_key_exists('seq', $fields) ? self::id($fields) : null;
    }

    /**
     * The id of the capture-mode control an event answers.
     *
     * @param array<array-key, mixed> $fields
     */
    private static function id(array &$fields): int
    {
        $seq = self::take($fields, 'seq');
        if (!is_int($seq) || $seq < 0) {
            throw ConsoleFault::badFrame('event.seq must be a non-negative integer');
        }

        return $seq;
    }

    /** @param array<array-key, mixed> $fields */
    private static function text(array &$fields): string
    {
        $text = self::take($fields, 'text');
        if (!is_string($text)) {
            throw ConsoleFault::badFrame('event.text must be a string');
        }

        return $text;
    }

    /** The {@see KeyCode} case whose lowercased name is `$token` — the handler's `named_key` mapping. */
    private static function keyCode(mixed $token): KeyCode
    {
        $code = is_string($token)
            ? array_find(KeyCode::cases(), static fn (KeyCode $case): bool => strtolower($case->name) === $token)
            : null;

        return $code ?? throw ConsoleFault::badFrame('event.code is not a known key code');
    }

    /** @param array<array-key, mixed> $fields */
    private static function flag(array &$fields, string $name): bool
    {
        $flag = self::take($fields, $name);
        if (!is_bool($flag)) {
            throw ConsoleFault::badFrame("event.{$name} must be a boolean");
        }

        return $flag;
    }

    /**
     * A terminal dimension, a `u16` on the handler side.
     *
     * @param array<array-key, mixed> $fields
     */
    private static function cells(array &$fields, string $name): int
    {
        $cells = self::take($fields, $name);
        if (!is_int($cells) || $cells < 0 || $cells > 0xFFFF) {
            throw ConsoleFault::badFrame("event.{$name} must be an integer from 0 to 65535");
        }

        return $cells;
    }

    /**
     * The fields of a JSON object. Decoding keeps objects as `stdClass`, so an object stays distinct
     * from a JSON array here the way `Value::Object` is on the handler side.
     *
     * @return array<array-key, mixed>
     */
    private static function object(mixed $value, string $path): array
    {
        if (!$value instanceof \stdClass) {
            throw ConsoleFault::badFrame("{$path} must be an object");
        }

        return get_object_vars($value);
    }

    /** @param array<array-key, mixed> $fields */
    private static function take(array &$fields, string $name): mixed
    {
        if (!array_key_exists($name, $fields)) {
            throw ConsoleFault::badFrame("missing field: {$name}");
        }

        $value = $fields[$name];
        unset($fields[$name]);

        return $value;
    }

    /**
     * Refuses any field left after the known ones were taken, without naming it: the name came from
     * the frame.
     *
     * @param array<array-key, mixed> $fields
     */
    private static function finish(array $fields, string $path): void
    {
        if ($fields !== []) {
            throw ConsoleFault::badFrame("unknown field in {$path}");
        }
    }
}
