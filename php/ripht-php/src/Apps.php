<?php

declare(strict_types=1);

namespace Ripht;

/**
 * The apps a Runtime declares, by name. The root boots `main`, and a crossing names the
 * app it runs in (`main` by default). A name follows the extension-name grammar: 1 to 64
 * bytes of lowercase ASCII letters, digits, `-` and `_`, starting with a letter.
 */
final readonly class Apps
{
    public const string MAIN = 'main';

    private const string NAME_PATTERN = '/\A[a-z][a-z0-9_-]{0,63}\z/';

    /** @var array<string, AppEntry> */
    private array $entries;

    /**
     * Name each entry with a named argument: `new Apps(main: ..., indexer: ...)`.
     *
     * @throws BootRefused when a name breaks the grammar or no entry is named `main`
     */
    public function __construct(
        AppEntry ...$entries,
    ) {
        $named = [];
        foreach ($entries as $name => $entry) {
            if (!is_string($name) || preg_match(self::NAME_PATTERN, $name) !== 1) {
                throw BootRefused::appNameInvalid("{$name}");
            }
            $named[$name] = $entry;
        }
        if (!array_key_exists(self::MAIN, $named)) {
            throw BootRefused::appMainMissing();
        }
        $this->entries = $named;
    }

    /** A Runtime with one app, named `main`. */
    public static function single(AppEntry $entry): self
    {
        return new self(main: $entry);
    }

    public function get(string $name): ?AppEntry
    {
        return $this->entries[$name] ?? null;
    }

    /** @return list<string> */
    public function names(): array
    {
        return array_keys($this->entries);
    }
}
