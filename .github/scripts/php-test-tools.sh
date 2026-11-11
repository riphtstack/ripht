#!/usr/bin/env bash
# Usage: php-test-tools.sh
#
# Downloads the Composer and PHPUnit phars the battery and the release check
# run on ripht, refuses either whose sha256 differs from its pin, and names
# them in RIPHT_COMPOSER and RIPHT_PHPUNIT.
set -euo pipefail

composer_version=2.11.2
composer_sha256=dd158c0afd41d15fac89e1b4e47b5d42911fe316c3687cd5edac98319b25d028
phpunit_version=12.5.43
phpunit_sha256=55350db3736f8d42170d9f7989ccd8b8e19ab4ba6be96e8c1c9cbcad430cb6d5

tools="$RUNNER_TEMP/php-test-tools"
mkdir -p "$tools"
curl -fsSL --retry 3 -o "$tools/composer.phar" "https://getcomposer.org/download/$composer_version/composer.phar"
curl -fsSL --retry 3 -o "$tools/phpunit.phar" "https://phar.phpunit.de/phpunit-$phpunit_version.phar"
printf '%s  %s\n%s  %s\n' "$composer_sha256" "$tools/composer.phar" "$phpunit_sha256" "$tools/phpunit.phar" | shasum -a 256 -c

echo "RIPHT_COMPOSER=$tools/composer.phar" >> "$GITHUB_ENV"
echo "RIPHT_PHPUNIT=$tools/phpunit.phar" >> "$GITHUB_ENV"
