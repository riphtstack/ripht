#!/usr/bin/env bash
# Usage: prefix-artifact.sh <platform> <php-version>
#
# Downloads the PHP prefix artifact from the PHP prefix run that
# .github/prefix-run-id names, once that run is shown to have built this
# checkout's staging inputs with the dependencies this checkout resolves, and
# extracts it into $RUNNER_TEMP/artifact.
#
# A commit in .github/prefix-staging-reviewed holds staging-input changes a
# reviewer found to change nothing a staged prefix holds, so the run's artifacts
# still fit: the staging inputs are compared from that commit instead of the
# run's. Empty the file when pinning a newer run.
set -euo pipefail

platform=$1
pin=$2
run_id=$(cat .github/prefix-run-id)
run=$(gh api "repos/$GITHUB_REPOSITORY/actions/runs/$run_id" --jq '.head_sha + " " + .path')
head_sha=${run%% *}
workflow=${run#* }
if [ "$workflow" != .github/workflows/php-prefix.yml ]; then
  echo "run $run_id is a run of $workflow, not of .github/workflows/php-prefix.yml. Name a PHP prefix run in .github/prefix-run-id."
  exit 1
fi
if ! git cat-file -e "$head_sha^{commit}" 2> /dev/null; then
  echo "PHP prefix run $run_id built $head_sha, a commit this checkout does not hold. Name a run of a commit on this branch in .github/prefix-run-id."
  exit 1
fi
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
since=$head_sha
reviewed=$(tr -d '[:space:]' < .github/prefix-staging-reviewed)
if [ -n "$reviewed" ]; then
  if ! git merge-base --is-ancestor "$head_sha" "$reviewed" 2> /dev/null ||
    ! git merge-base --is-ancestor "$reviewed" HEAD 2> /dev/null; then
    echo ".github/prefix-staging-reviewed names $reviewed, which is not a commit between PHP prefix run $run_id's $head_sha and this checkout. Empty it, or name a commit on this branch."
    exit 1
  fi
  since=$reviewed
fi
if ! git diff --quiet "$since" HEAD -- "${staging_inputs[@]}"; then
  echo "PHP prefix run $run_id built $head_sha; its staging inputs have changed since ${reviewed:-then}. Name a newer run in .github/prefix-run-id."
  exit 1
fi

name="php-prefix-$platform-$pin"
gh run download "$run_id" --repo "$GITHUB_REPOSITORY" --name "$name" --dir "$RUNNER_TEMP/download"
(cd "$RUNNER_TEMP/download" && shasum -a 256 -c "$name.tar.gz.sha256")
mkdir "$RUNNER_TEMP/artifact"
tar -xpzf "$RUNNER_TEMP/download/$name.tar.gz" -C "$RUNNER_TEMP/artifact"

recorded="$RUNNER_TEMP/artifact/ripht-prefix.deps"
if [ ! -f "$recorded" ]; then
  echo "PHP prefix run $run_id records no ripht-prefix.deps. Name a newer run in .github/prefix-run-id."
  exit 1
fi
# A workspace crate's own version label changes with every release and no
# byte of the built PHP with it; its source is a staging input, checked above.
unversioned() { sed -E 's/^(ripht-[a-z-]+) v[^ ]+ /\1 /' "$@"; }
resolved=$(.github/scripts/build-php-prefix.sh --staging-deps | unversioned)
if ! changed=$(diff <(unversioned "$recorded") - <<< "$resolved"); then
  echo "PHP prefix run $run_id staged with other ripht-prefix dependencies than this checkout resolves (< the run, > this checkout):"
  echo "$changed"
  echo "Run the PHP prefix workflow on this commit and name that run in .github/prefix-run-id."
  exit 1
fi

prefix="$RUNNER_TEMP/artifact/php"
version=$(sed -n 's/^#define PHP_VERSION "\(.*\)"$/\1/p' "$prefix/include/php/main/php_version.h")
[ "$version" = "$pin" ] || { echo "the prefix holds PHP $version, not $pin"; exit 1; }
echo "RIPHT_PHP_SAPI_PREFIX=$prefix" >> "$GITHUB_ENV"
echo "RIPHT_STOCK_PHP=$prefix/bin/php" >> "$GITHUB_ENV"
