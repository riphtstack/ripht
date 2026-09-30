<?php

declare(strict_types=1);

namespace Ripht\Runtime;

use Ripht\AppEntry;
use Ripht\Contract\Completion;
use Ripht\Outcome\Cancelled;
use Ripht\Outcome\CancelCause;
use Ripht\Outcome\Completed;
use Ripht\Outcome\HostFault;
use Ripht\Outcome\Refused;
use Ripht\Outcome\Threw;

/**
 * The frame BODY codec for Rust-owned forking, shared by both sides: the parent
 * ({@see Context::runProcess}, {@see Context::crossInProcess}) encodes the version-led
 * INIT body here and decodes the reply; the child ({@see ForkChild}) encodes its settled
 * `Completion` (or a `Refused`) here. {@see Frame} owns the envelope; this owns the
 * body's shape — one source of truth for the init and reply wire shapes.
 *
 * Every body is version-led: the init body, the `Completion` frame, and the refusal frame
 * all carry `protocol`, so a reader reads the version without first knowing which kind it
 * is. A refusal body has no `ok`/`kind` beyond `kind: 'refused'`; a `Completion` body
 * carries `kind` in `completed|threw|cancelled|hostfault`.
 *
 * @phpstan-type WireBody array{v?: int, class?: string, args?: array<string, mixed>, id?: string, caps?: list<string>, fp?: string}
 * @phpstan-type Init array{protocol?: int, app?: string, boot_path?: string, config_snapshot?: array<string, mixed>, secret_keys?: list<string>, runnable_wire?: WireBody, crossed_wire?: list<WireBody>}
 * @phpstan-type Projected array{v: int, class: class-string, args: array<string, mixed>, id: string, caps: list<string>, fp: string}
 */
final class ProcessCodec
{
    /**
     * The fork body schema version, carried by the init body and by both reply kinds. A
     * reader on another version refuses (child side) or reports a host fault (parent side).
     */
    public const int PROTOCOL = 8;

    /** The nesting a reply body may reach: the depth `decodeReply` reads it back at. */
    private const int DEPTH = 512;

    /**
     * Encode the parent's version-led INIT body, the single source of truth for the init
     * shape both fork paths build: the app's name, its resolved boot path, that app's config
     * slice and secret keys, and the projected wires (the `Runnable` and the named crossed
     * overrides). No class name crosses outside the wires: the child learns its app only
     * from the boot file the path names. The spawned path ({@see Context::runProcess})
     * writes the result over the socket; the deterministic in-process path
     * ({@see Context::crossInProcess}) round-trips it through {@see Frame}.
     *
     * Floats keep their type, so a float field of a wire such as `-0.0` decodes far-side
     * to the same float the fingerprint was minted over, never to the integer `0`.
     *
     * `app` is carried for diagnostics; the child boots from `boot_path` alone. `secret_keys`
     * is redaction metadata for the child's egress and is never part of the `Boot`.
     *
     * @param Projected $runnableWire
     * @param list<Projected> $crossedWires
     */
    public static function encodeInit(
        string $app,
        AppEntry $entry,
        array $runnableWire,
        array $crossedWires,
    ): string {
        return json_encode([
            'protocol' => self::PROTOCOL,
            'app' => $app,
            'boot_path' => $entry->path,
            'config_snapshot' => $entry->config,
            'secret_keys' => $entry->secretKeys,
            'runnable_wire' => $runnableWire,
            'crossed_wire' => $crossedWires,
        ], JSON_THROW_ON_ERROR | JSON_PRESERVE_ZERO_FRACTION);
    }

    /**
     * Project a settled `Completion` to a versioned reply body (child side). Floats keep
     * their type: `2.0` encodes as `2.0` and `-0.0` as `-0.0`, never as the integers `2`
     * and `0`.
     *
     * A `Completed` value crosses only when it is data ({@see wireSafe}); anything else
     * replies `HostFault(return_not_wire_safe)` rather than the empty or partial object
     * JSON would encode. The other kinds carry strings and lists this codec's callers build.
     */
    public static function encodeCompletion(Completion $completion): string
    {
        $payload = match (true) {
            $completion instanceof Completed && !self::wireSafe($completion->value) => [
                'kind' => 'hostfault',
                'reason' => 'return_not_wire_safe',
            ],
            $completion instanceof Completed => ['kind' => 'completed', 'value' => $completion->value],
            $completion instanceof Threw => [
                'kind' => 'threw',
                'class' => $completion->class,
                'message' => $completion->message,
                'frames' => $completion->frames,
            ],
            $completion instanceof Cancelled => [
                'kind' => 'cancelled',
                'cause' => $completion->cause->name,
                'detail' => $completion->detail,
            ],
            $completion instanceof HostFault => ['kind' => 'hostfault', 'reason' => $completion->reason],
            default => ['kind' => 'hostfault', 'reason' => 'unknown_completion'],
        };
        $payload['protocol'] = self::PROTOCOL;

        try {
            return json_encode($payload, JSON_THROW_ON_ERROR | JSON_PRESERVE_ZERO_FRACTION);
        } catch (\JsonException) {
            /** A string that is not valid UTF-8 passes {@see wireSafe} but cannot encode. */
            return json_encode(
                ['protocol' => self::PROTOCOL, 'kind' => 'hostfault', 'reason' => 'return_not_wire_safe'],
                JSON_THROW_ON_ERROR | JSON_PRESERVE_ZERO_FRACTION,
            );
        }
    }

    /** Project a refusal to a versioned reply body (child side). */
    public static function encodeRefused(string $class, string $reason): string
    {
        return json_encode(
            ['protocol' => self::PROTOCOL, 'kind' => 'refused', 'class' => $class, 'reason' => $reason],
            JSON_THROW_ON_ERROR,
        );
    }

    /**
     * Reconstruct a reply body into a `Completion|Refused` (parent side). A missing or
     * mismatched `protocol`, corrupt JSON, or an unknown `kind` all read as a
     * `HostFault` — a broken reply is a host fault, never a unit outcome.
     */
    public static function decodeReply(string $body, ?string $identity, int $started, int $ended): Completion|Refused
    {
        if ($body === '') {
            return new HostFault('child_no_reply', $identity, $started, $ended);
        }

        try {
            /** @var array{protocol?: int, kind?: string, value?: mixed, class?: string, message?: string, frames?: list<array{file: string, line: int, function: string}>, cause?: string, detail?: string|null, reason?: string} $data */
            $data = json_decode($body, true, self::DEPTH, JSON_THROW_ON_ERROR);
        } catch (\JsonException) {
            return new HostFault('child_reply_corrupt', $identity, $started, $ended);
        }

        if (($data['protocol'] ?? 0) !== self::PROTOCOL) {
            return new HostFault('reply_protocol_mismatch', $identity, $started, $ended);
        }

        return match ($data['kind'] ?? '') {
            'completed' => new Completed($data['value'] ?? null, $identity, $started, $ended),
            'threw' => new Threw(
                $data['class'] ?? 'Throwable',
                $data['message'] ?? '',
                ['contract_violation' => false, 'crossed_process' => true],
                $identity,
                $started,
                $ended,
                $data['frames'] ?? [],
            ),
            'cancelled' => new Cancelled(
                self::causeFromName($data['cause'] ?? ''),
                $data['detail'] ?? null,
                $identity,
                $started,
                $ended,
            ),
            'refused' => new Refused($data['class'] ?? '', $data['reason'] ?? 'refused'),
            default => new HostFault($data['reason'] ?? 'child_reply_unknown', $identity, $started, $ended),
        };
    }

    /**
     * Whether a value is data a reply can carry and read back as itself: `null`, a `bool`,
     * an `int`, a finite `float`, a `string`, a `BackedEnum` (crossing as its value), or,
     * recursively, an array or `\stdClass` of wire-safe values or a `JsonSerializable`
     * whose serialized form is wire-safe. Every other object, a resource, a pure enum, and
     * `INF`/`NAN` are not. A `jsonSerialize()` that throws leaves no serialized form, and
     * nesting past {@see DEPTH} is refused as `json_decode` would refuse it.
     */
    private static function wireSafe(mixed $value, int $depth = 0): bool
    {
        if ($depth > self::DEPTH) {
            return false;
        }

        return match (true) {
            $value === null, is_bool($value), is_int($value), is_string($value) => true,
            is_float($value) => is_finite($value),
            is_array($value) => array_all($value, static fn (mixed $item): bool => self::wireSafe($item, $depth + 1)),
            $value instanceof \UnitEnum => $value instanceof \BackedEnum,
            $value instanceof \JsonSerializable => self::serializedWireSafe($value, $depth),
            is_object($value) && $value::class === \stdClass::class => array_all(
                get_object_vars($value),
                static fn (mixed $item): bool => self::wireSafe($item, $depth + 1),
            ),
            default => false,
        };
    }

    /** Whether a `JsonSerializable`'s serialized form is wire-safe; a throw means it has none. */
    private static function serializedWireSafe(\JsonSerializable $value, int $depth): bool
    {
        try {
            $serialized = $value->jsonSerialize();
        } catch (\Throwable) {
            return false;
        }

        return self::wireSafe($serialized, $depth + 1);
    }

    /** Map a `CancelCause` name back to its case (the enum is not backed), defaulting to Explicit. */
    private static function causeFromName(string $name): CancelCause
    {
        foreach (CancelCause::cases() as $case) {
            if ($case->name === $name) {
                return $case;
            }
        }

        return CancelCause::Explicit;
    }
}
