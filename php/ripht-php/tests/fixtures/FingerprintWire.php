<?php

declare(strict_types=1);

namespace Ripht\Fixtures;

/**
 * The one wire fixture the fingerprint stages share. fingerprint.php projects {@see doc()}
 * under an installed secret and proves the minted wire's body is exactly {@see body()};
 * fingerprint_fail_closed.php runs with no secret, where nothing can be minted, so it takes {@see unminted()} — the same
 * body under a well-formed placeholder `fp`. With no secret, verify refuses before the
 * `fp` bytes are ever compared, so the placeholder never decides an assertion.
 */
final class FingerprintWire
{
    /** The fixed identity {@see FingerprintDoc} supplies. */
    public const string IDENTITY = 'fingerprint-doc';

    /** The title the fixture document carries. */
    public const string TITLE = 'hello';

    /** @var list<string> The tags the fixture document carries. */
    public const array TAGS = ['a', 'b'];

    public static function doc(): FingerprintDoc
    {
        return new FingerprintDoc(self::TITLE, self::TAGS);
    }

    /**
     * The wire body `Wire::project(self::doc())` produces, without its `fp`.
     *
     * @return array{v: int, class: class-string, args: array{title: string, tags: list<string>}, id: string, caps: list<string>}
     */
    public static function body(): array
    {
        return [
            'v' => 1,
            'class' => FingerprintDoc::class,
            'args' => ['title' => self::TITLE, 'tags' => self::TAGS],
            'id' => self::IDENTITY,
            'caps' => [],
        ];
    }

    /**
     * {@see body()} under a well-formed placeholder fingerprint (32 zero bytes, hex).
     *
     * @return array{v: int, class: class-string, args: array{title: string, tags: list<string>}, id: string, caps: list<string>, fp: string}
     */
    public static function unminted(): array
    {
        return [...self::body(), 'fp' => str_repeat('00', 32)];
    }
}
