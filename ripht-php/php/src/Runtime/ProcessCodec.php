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
 * The reply-frame BODY codec for Rust-owned forking, shared by both sides: the child
 * ({@see ForkChild}) encodes its settled `Completion` (or a `Refused`) here, and the
 * parent ({@see Context::runProcess}) decodes it back. {@see Frame} owns the envelope;
 * this owns the body's shape.
 *
 * Every body is version-led: both the `Completion` frame and the refusal frame carry
 * `protocol`, so a reader reads the version without first knowing which kind it is —
 * the same discipline as the parent's init frame. A refusal body has no `ok`/`kind`
 * beyond `kind: 'refused'`; a `Completion` body carries `kind` in
 * `completed|threw|cancelled|hostfault`.
 */
final class ProcessCodec
{
    /** The reply/init body schema version (the `ripht-php-worker` v7 lineage). */
    public const int PROTOCOL = 7;

    /** Project a settled `Completion` to a versioned reply body (child side). */
    public static function encodeCompletion(Completion $completion): string
    {
        $payload = match (true) {
            $completion instanceof Completed => ['kind' => 'completed', 'value' => $completion->value],
            $completion instanceof Threw => [
                'kind' => 'threw',
                'class' => $completion->class,
                'message' => $completion->message,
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
            /** @var array{protocol?: int, kind?: string, value?: mixed, class?: string, message?: string, cause?: string, detail?: string|null, reason?: string} $data */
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
