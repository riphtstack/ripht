<?php

declare(strict_types=1);

namespace Ripht\Config;

/**
 * The pure redaction step for config egress: given a config snapshot and the
 * `secretKeys` manifest that travels beside it, return a copy with every secret
 * value masked and every other value and the key order left untouched. It has no
 * side effects and reads nothing ambient — the same inputs always yield the same
 * output.
 *
 * This is the proven-ready forward hook for the `secretKeys` carry: a trace, a
 * teardown-fault report, or a config dump calls it just before the snapshot leaves
 * the process, so a secret-tagged value never lands in a log or a diagnostic. C2
 * ships the utility and the carry; the trace/egress call sites adopt it as they land
 * (Phase D `onTeardownFault`, any future config dump).
 *
 * Redaction is by TOP-LEVEL key name only. Nested-path redaction (masking a secret
 * that lives inside a sub-array) is a deliberate future refinement, not built here —
 * the current manifest names top-level snapshot keys.
 */
final class Redact
{
    /** The placeholder a secret value is replaced with. */
    public const string MASK = '[redacted]';

    /**
     * Return `$config` with every value whose key is named in `$secretKeys` replaced
     * by {@see MASK}. Non-secret keys keep their value, a name in `$secretKeys` that is
     * absent from `$config` is ignored, and the original key order is preserved.
     *
     * @param array<string, mixed> $config
     * @param list<string> $secretKeys
     * @return array<string, mixed>
     */
    public static function apply(array $config, array $secretKeys): array
    {
        $secret = array_fill_keys($secretKeys, true);
        $redacted = [];
        foreach ($config as $key => $value) {
            $redacted[$key] = isset($secret[$key]) ? self::MASK : $value;
        }

        return $redacted;
    }
}
