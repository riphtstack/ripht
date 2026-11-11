<?php

declare(strict_types=1);

/**
 * Refuses an overlay that has drifted from the static-php-cli checkout it overlays.
 *
 * Each overlay entry must equal its core entry with `libiconv` dropped from the Unix
 * dependencies (and `ext-iconv` configured `--with-iconv`), and the core libxml2 build class must
 * be the one `src/libxml2.php` was written against.
 *
 * Usage: php check.php <static-php-cli checkout>
 */

namespace Ripht\SpcOverlay;

use Symfony\Component\Yaml\Yaml;

use function array_filter, array_keys, array_values, fwrite, glob, hash_file, implode, is_array, pathinfo, sort;

const OVERLAID = ['ext-iconv', 'libxml2', 'postgresql', 'xz'];
const UNIX_DEPENDS = ['depends', 'depends@unix', 'depends@linux', 'depends@macos'];
const CORE_LIBXML2_SHA256 = '2154c5ac54cd061a182146b69273fd956caabb4999a61aca3bbe153bc1c131b7';

/** @return array<string, array<string, mixed>> every core package entry, in the order static-php-cli loads them */
function coreEntries(string $spc): array
{
    $registry = Yaml::parseFile("{$spc}/spc.registry.yml");
    $entries = [];
    foreach ($registry['package']['config'] as $directory) {
        $files = glob("{$spc}/{$directory}*") ?: throw new \RuntimeException("{$spc}/{$directory} holds no package configs");
        foreach ($files as $file) {
            if (pathinfo($file, PATHINFO_EXTENSION) !== 'yml') {
                continue;
            }
            $entries = [...$entries, ...Yaml::parseFile($file)];
        }
    }

    return $entries;
}

/**
 * @param  array<string, mixed> $entry
 * @return array<string, mixed>
 */
function withoutLibiconv(string $name, array $entry): array
{
    foreach (UNIX_DEPENDS as $key) {
        if (is_array($entry[$key] ?? null)) {
            $entry[$key] = array_values(array_filter($entry[$key], static fn (string $dependency): bool => $dependency !== 'libiconv'));
        }
    }
    if ($name === 'ext-iconv') {
        $entry['php-extension']['arg-type@unix'] = 'with';
    }

    return $entry;
}

$spc = $argv[1] ?? null;
if ($spc === null) {
    fwrite(STDERR, "usage: php check.php <static-php-cli checkout>\n");
    exit(2);
}
require "{$spc}/vendor/autoload.php";

$core = coreEntries($spc);
$overlay = Yaml::parseFile(__DIR__ . '/pkg/system-iconv.yml');
$problems = [];

$names = array_keys($overlay);
sort($names);
if ($names !== OVERLAID) {
    $problems[] = 'pkg/system-iconv.yml overlays ' . implode(', ', $names) . '; expected ' . implode(', ', OVERLAID);
}
foreach ($overlay as $name => $entry) {
    $expected = isset($core[$name]) ? withoutLibiconv($name, $core[$name]) : null;
    if ($expected !== $entry) {
        $problems[] = "pkg/system-iconv.yml {$name} is not the core entry without libiconv; copy it from the checkout again";
    }
}
$libxml2 = "{$spc}/src/Package/Library/libxml2.php";
if (hash_file('sha256', $libxml2) !== CORE_LIBXML2_SHA256) {
    $problems[] = "{$libxml2} changed; port its Linux build to src/libxml2.php and record its sha256";
}

if ($problems !== []) {
    fwrite(STDERR, implode("\n", $problems) . "\n");
    exit(1);
}
echo "spc overlay matches the checkout\n";
