<?php

declare(strict_types=1);

/**
 * Refuses an overlay that has drifted from the static-php-cli checkout it overlays.
 *
 * The overlay pins libaom, uses system iconv and checks the core build classes.
 *
 * Usage: php check.php <static-php-cli checkout>
 */

namespace Ripht\SpcOverlay;

use Symfony\Component\Yaml\Yaml;

use function array_filter, array_keys, array_values, fwrite, glob, hash_file, implode, is_array, pathinfo, sort;

const OVERLAID = ['ext-iconv', 'libxml2', 'postgresql', 'xz'];
const UNIX_DEPENDS = ['depends', 'depends@unix', 'depends@linux', 'depends@macos'];
const CORE_BUILD_CLASSES = [
    'libxml2' => '2154c5ac54cd061a182146b69273fd956caabb4999a61aca3bbe153bc1c131b7',
    'sqlite' => '67cc595c8ca2b35b56c52c6323f6bf63c9bda2f41287f71d567de5003e43f976',
];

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
$libaom = Yaml::parseFile(__DIR__ . '/pkg/libaom.yml');
$expected = $core['libaom'];
$expected['artifact']['source']['rev'] = 'v3.15.3';
if ($libaom !== ['libaom' => $expected]) {
    $problems[] = 'Check the libaom release and package definition in pkg/libaom.yml.';
}
foreach (CORE_BUILD_CLASSES as $library => $digest) {
    $file = "{$spc}/src/Package/Library/{$library}.php";
    if (hash_file('sha256', $file) !== $digest) {
        $problems[] = "Review the build in {$file} against src/{$library}.php and record its SHA-256.";
    }
}

if ($problems !== []) {
    fwrite(STDERR, implode("\n", $problems) . "\n");
    exit(1);
}
echo "spc overlay matches the checkout\n";
