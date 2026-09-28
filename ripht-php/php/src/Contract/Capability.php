<?php

declare(strict_types=1);

namespace Ripht\Contract;

/**
 * A typed capability grant: a capability is a CASE of an enum that implements this
 * interface, so a grant is a value the type system checks — not a stringly-typed
 * class-name or ad-hoc token. `Registry::declare` and `HasCapabilities` both carry
 * `list<Capability>`, and a consumer names its own capabilities as an enum
 * (`enum TerminalCapability: string implements Capability`), so both the wire's
 * declared caps and the far-side allowlist gate on typed values.
 *
 * Extends `\UnitEnum` (the base every PHP enum satisfies), which is what constrains
 * an implementer to BE an enum — a plain class cannot implement it. The mechanism
 * stays agnostic about which capabilities exist; that vocabulary is the consumer's.
 *
 * On the WIRE a capability travels as an opaque `FQCN::CaseName` token, minted by
 * {@see \Ripht\Wire::capabilityToken} from `->name` (the one identifier `\UnitEnum`
 * guarantees — a pure enum has no `->value`). No method belongs on this interface for
 * that: the token is derived, and the far side compares it as an opaque string, never
 * instantiating a capability from the wire. FORWARD NOTE — `->name` is
 * refactoring-visible (renaming a case changes its token), which is fine while both
 * sides are the same binary across a fork. IF cross-version wire persistence is ever
 * added (stored wires, remote spawn to a different binary, persisted grants), promote
 * to a `wireToken(): string` here DEFAULTING to `$this::class . '::' . $this->name` —
 * the current derivation is exactly that default, so it composes forward with no rework.
 */
interface Capability extends \UnitEnum {}
