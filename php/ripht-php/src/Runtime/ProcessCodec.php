<?php

declare(strict_types=1);

namespace Ripht\Runtime;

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
 */
final class ProcessCodec
{
    /** The reply/init body schema version (the `ripht-php-worker` v7 lineage). */
    public const int PROTOCOL = 7;

    /**
     * Encode the parent's version-led INIT body, the single source of truth for the init
     * shape both fork paths build: the child's re-location inputs (autoload path, comproot
     * class, the captured config snapshot, and the `secret_keys` manifest) plus the
     * projected wires (the `Runnable` and the named crossed overrides). The spawned path
     * ({@see Context::runProcess}) writes the result over the socket; the deterministic
     * in-process path ({@see Context::crossInProcess}) round-trips it through {@see Frame}.
     *
     * `secret_keys` rides BESIDE `config_snapshot`: it is egress/redaction metadata a
     * child's future traces mask by, NEVER a fact the comproot reads (it is absent from
     * `ReproducingFacts`). It has no active far-side reader yet — it is carried so a fork
     * child can redact later.
     *
     * @param array<string, mixed> $configSnapshot
     * @param list<string> $secretKeys
     * @param array{v: int, class: class-string, args: array<string, mixed>, id: string, caps: list<string>, fp: string} $runnableWire
     * @param list<array{v: int, class: class-string, args: array<string, mixed>, id: string, caps: list<string>, fp: string}> $crossedWires
     */
    public static function encodeInit(
        string $autoloadPath,
        string $comprootClass,
        array $configSnapshot,
        array $secretKeys,
        array $runnableWire,
        array $crossedWires,
    ): string {
        return json_encode([
            'protocol' => self::PROTOCOL,
            'autoload_path' => $autoloadPath,
            'comproot_class' => $comprootClass,
            'config_snapshot' => $configSnapshot,
            'secret_keys' => $secretKeys,
            'runnable_wire' => $runnableWire,
            'crossed_wire' => $crossedWires,
        ], JSON_THROW_ON_ERROR);
    }

    /** Project a settled `Completion` to a versioned reply body (child side). */
    public static function encodeCompletion(Completion $completion): string
    {
        $payload = match (true) {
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
            return json_encode($payload, JSON_THROW_ON_ERROR);
        } catch (\JsonException) {
            /** A non-wire-safe return value can't cross back — surface as HostFault. */
            return json_encode(
                ['protocol' => self::PROTOCOL, 'kind' => 'hostfault', 'reason' => 'return_not_wire_safe'],
                JSON_THROW_ON_ERROR,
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
            $data = json_decode($body, true, 512, JSON_THROW_ON_ERROR);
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
