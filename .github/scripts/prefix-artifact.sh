#!/usr/bin/env bash
# Usage: prefix-artifact.sh <platform> <php-version>
#
# Downloads the PHP prefix artifact from the PHP prefix run that
# .github/prefix-run-id names, once that run is shown to have built today's
# staging inputs, and extracts it into $RUNNER_TEMP/artifact.
set -euo pipefail

platform=$1
pin=$2
run_id=$(cat .github/prefix-run-id)
head_sha=$(gh api "repos/$GITHUB_REPOSITORY/actions/runs/$run_id" --jq .head_sha)
# The paths the PHP prefix workflow rebuilds on (its on.push.paths).
staging_inputs=(
  ".github/php-prefix/**"
  ".github/workflows/php-prefix.yml"
  ".github/scripts/build-php-prefix.sh"
  "crates/ripht-build/src/**"
  "crates/ripht-build/Cargo.toml"
  "crates/ripht-runtime-manifest/src/**"
  "crates/ripht-runtime-manifest/Cargo.toml"
)
if ! git diff --quiet "$head_sha" HEAD -- "${staging_inputs[@]}"; then
  echo "PHP prefix run $run_id built $head_sha; its staging inputs have changed since. Name a newer run in .github/prefix-run-id."
  exit 1
fi

name="php-prefix-$platform-$pin"
gh run download "$run_id" --repo "$GITHUB_REPOSITORY" --name "$name" --dir "$RUNNER_TEMP/download"
(cd "$RUNNER_TEMP/download" && shasum -a 256 -c "$name.tar.gz.sha256")
mkdir "$RUNNER_TEMP/artifact"
tar -xzf "$RUNNER_TEMP/download/$name.tar.gz" -C "$RUNNER_TEMP/artifact"

prefix="$RUNNER_TEMP/artifact/php"
version=$(sed -n 's/^#define PHP_VERSION "\(.*\)"$/\1/p' "$prefix/include/php/main/php_version.h")
[ "$version" = "$pin" ] || { echo "the prefix holds PHP $version, not $pin"; exit 1; }
echo "RIPHT_PHP_SAPI_PREFIX=$prefix" >> "$GITHUB_ENV"
echo "RIPHT_STOCK_PHP=$prefix/bin/php" >> "$GITHUB_ENV"
