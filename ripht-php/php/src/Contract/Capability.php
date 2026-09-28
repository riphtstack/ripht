<?php

declare(strict_types=1);

namespace Ripht\Contract;

/**
 * A typed capability grant: a capability is a CASE of an enum that implements this
 * interface, so a grant is a value the type system checks — not a stringly-typed
 * class-name or ad-hoc token. `Registry` grants a `list<Capability>` (the `#6`
 * migration replaces the interim `list<string>`), and a consumer names its own
 * capabilities as an enum (`enum TerminalCapability: string implements Capability`),
 * so both the wire's declared caps and the far-side allowlist gate on typed values.
 *
 * Extends `\UnitEnum` (the base every PHP enum satisfies), which is what constrains
 * an implementer to BE an enum — a plain class cannot implement it. The mechanism
 * stays agnostic about which capabilities exist; that vocabulary is the consumer's.
 */
interface Capability extends \UnitEnum {}
