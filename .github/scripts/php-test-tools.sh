#!/usr/bin/env bash
# Usage: php-test-tools.sh
#
# Downloads the PHPUnit phar the battery and the release check run on ripht,
# refuses it when its sha256 differs from its pin, and names it in
# RIPHT_PHPUNIT and this checkout's Composer in RIPHT_COMPOSER.
set -euo pipefail

phpunit_version=12.5.43
phpunit_sha256=55350db3736f8d42170d9f7989ccd8b8e19ab4ba6be96e8c1c9cbcad430cb6d5

tools="$RUNNER_TEMP/php-test-tools"
mkdir -p "$tools"
curl -fsSL --retry 3 -o "$tools/phpunit.phar" "https://phar.phpunit.de/phpunit-$phpunit_version.phar"
printf '%s  %s\n' "$phpunit_sha256" "$tools/phpunit.phar" | shasum -a 256 -c

echo "RIPHT_COMPOSER=$PWD/crates/ripht-composer/composer.phar" >> "$GITHUB_ENV"
echo "RIPHT_PHPUNIT=$tools/phpunit.phar" >> "$GITHUB_ENV"
