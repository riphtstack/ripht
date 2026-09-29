<?php

declare(strict_types=1);

namespace Ripht\Native;

/**
 * The ONE place the `ripht_duplex_open` native is touched (the containment boundary,
 * SURFACE.md § Layering) — the duplex sibling of {@see Reactor}, {@see Forking}, and
 * {@see Std}. It opens a persistent bidirectional channel to a NAMED Rust endpoint and
 * hands back the opaque reactor handle for the PHP end; a native refusal (an unregistered
 * endpoint name, a socketpair failure) raises {@see ReactorFault}, never a value leaking
 * past this boundary. Nothing else in the library calls `ripht_duplex_open` directly.
 *
 * The returned handle is an ordinary reactor handle — the SAME opaque int a socketpair or
 * `ripht_net_connect` returns — so `ripht_fd_arm`/`poll`/`read`/`write`/`close` (and
 * therefore {@see \Ripht\Runtime\Scheduler} parks) all apply unchanged.
 *
 * @internal
 */
final class Duplex
{
    /**
     * Open a duplex channel to `$endpoint` and return the opaque reactor handle for the
     * PHP end. The endpoint set and the frame schema are consumer policy — ripht carries
     * opaque bytes over the handle and never interprets a frame.
     */
    public function open(string $endpoint): int
    {
        $result = ripht_duplex_open($endpoint);
        if (($result['ok'] ?? false) !== true) {
            throw new ReactorFault('duplex_open: ' . ($result['reason'] ?? 'unknown'));
        }

        return $result['handle'];
    }

    /**
     * Open `$endpoint` when the host registers it: the handle, or null when the host has
     * no endpoint by that name (`unknown_endpoint`) or no duplex native at all. Every other
     * refusal is a {@see ReactorFault}, as in {@see open}.
     */
    public function tryOpen(string $endpoint): ?int
    {
        if (!function_exists('ripht_duplex_open')) {
            return null;
        }
        $result = ripht_duplex_open($endpoint);
        if (($result['ok'] ?? false) === true) {
            return $result['handle'];
        }
        if (($result['reason'] ?? null) === 'unknown_endpoint') {
            return null;
        }

        throw new ReactorFault('duplex_open: ' . ($result['reason'] ?? 'unknown'));
    }
}
