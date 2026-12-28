#!/usr/bin/env bash
# Usage: php-packages-nightly.sh [--releases FILE]
#
# Says which prebuilt PHP packages this commit needs built, and why. It starts
# and pushes nothing. --releases reads PHP's newest releases from FILE, php.net's
# answers keyed by branch. GITHUB_REPOSITORY names the repository whose runs count,
# and RUNNER_TEMP receives php-releases.patch when PHP has a newer release.
#
# Writes to GITHUB_OUTPUT:
#   commit   the commit compared
#   branch   the branch to push php-releases.patch on, or nothing
#   unix     true when php-prefix.yml has something to build
#   windows  true when windows-php-prefix.yml has something to build
#   stuck    the workflows that failed twice on the same inputs
set -euo pipefail

. .github/scripts/prefix-staging.sh

api=repos/$GITHUB_REPOSITORY
runs_url=https://github.com/$GITHUB_REPOSITORY/actions/runs
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

say() { printf '%s\n' "$@" | tee -a "${GITHUB_STEP_SUMMARY:-/dev/null}"; }

# The paths a prefix-artifact script lists after an opening line, one per line.
listed() {
  local paths
  paths=$(awk -v opener="$2" '$0 == opener { inside = 1; next } $0 == ")" { inside = 0 } inside' "$1" | tr -d "\"', ")
  [ -n "$paths" ] || { echo "$1 lists no paths after $2" >&2; return 1; }
  printf '%s\n' "$paths"
}

# The dependencies each Unix package's staging tool resolves to in a checkout.
staging_deps() {
  local target
  for target in x86_64-unknown-linux-gnu aarch64-unknown-linux-gnu x86_64-apple-darwin aarch64-apple-darwin; do
    echo "$target"
    # shellcheck disable=SC2119 # unversioned reads the pipe
    CARGO_BUILD_TARGET=$target "$1/.github/scripts/build-php-prefix.sh" --staging-deps | unversioned || return 1
  done
}

# difference <run commit> <workflow> <reviewed commit or ''> <path>...
#
# Prints what this checkout would build otherwise than the run's commit did.
difference() {
  local commit=$1 workflow=$2 reviewed=$3 changed status=0
  shift 3
  changed=$(staging_changes "$commit" "$reviewed" "$@") || status=$?
  if [ "$status" = 2 ]; then
    # The reviewed commit speaks for an older run than this one.
    changed=$(staging_changes "$commit" '' "$@") || return 1
  elif [ "$status" != 0 ]; then
    return 1
  fi
  if [ -n "$changed" ]; then
    printf '%s\n' "$changed"
    return
  fi
  # windows-prefix-artifact.ps1 compares no dependencies, so neither does this.
  [ "$workflow" = php-prefix.yml ] || return 0
  [ -f "$work/deps" ] || staging_deps . > "$work/deps" || return 1
  if [ ! -f "$work/$commit.deps" ]; then
    mkdir "$work/$commit"
    git archive "$commit" | tar -x -C "$work/$commit" || return 1
    staging_deps "$work/$commit" > "$work/$commit.deps" || return 1
  fi
  diff "$work/$commit.deps" "$work/deps" | grep '^[<>]' | sort -u || true
}

# compare <title> <workflow> <package prefix> <run id file> <reviewed file> <path>...
#
# Finds the newest run on any branch that built this commit's inputs. Sets
# needed when the packages want building, and adds to stuck when two runs in a
# row failed on these inputs.
compare() {
  local title=$1 workflow=$2 package=$3 selected_file=$4 reviewed_file=$5
  local reviewed selected id commit state changed expires reason='' failed='' failures=0
  shift 5
  needed=false
  reviewed=$(tr -d '[:space:]' < "$reviewed_file")
  selected=$(tr -d '[:space:]' < "$selected_file")
  say '' "### $title"
  gh api "$api/actions/workflows/$workflow/runs?per_page=50" \
    --jq '.workflow_runs[] | [.id, .head_sha, (if .status == "completed" then .conclusion else "running" end)] | @tsv' > "$work/runs"
  while IFS=$'\t' read -r id commit state <&3; do
    # A commit this checkout does not hold can't be selected.
    git cat-file -e "$commit^{commit}" 2> /dev/null || continue
    changed=$(difference "$commit" "$workflow" "$reviewed" "$@")
    if [ -n "$changed" ]; then
      if [ "$state" = success ] && [ -z "$reason" ]; then
        reason="Run [$id]($runs_url/$id), the newest that succeeded, built ${commit:0:9}. Since then these changed:"$'\n\n```\n'"$(head -20 <<< "$changed")"$'\n```'
      fi
      continue
    fi
    case $state in
      running)
        say "Nothing to start: run [$id]($runs_url/$id) is building these inputs."
        return
        ;;
      success)
        expires=$(gh api "$api/actions/runs/$id/artifacts?per_page=100" |
          jq -r --arg package "$package" '[.artifacts[] | select(.name | startswith($package)) | .expires_at] | min // empty')
        # A Windows run that only smoked another run's packages holds none.
        [ -n "$expires" ] || continue
        if jq -en --arg expires "$expires" '($expires | fromdateiso8601) > now + 30 * 86400' > /dev/null; then
          say "Nothing to build: run [$id]($runs_url/$id) built the same inputs at ${commit:0:9}, and its packages last until ${expires%T*}."
          if [ "$id" = "$selected" ]; then
            say "CI uses that run ($selected_file)."
          else
            say "CI uses run $selected. To select the newer one, write $id to $selected_file and empty $reviewed_file."
            git merge-base --is-ancestor "$commit" HEAD || say "Merge ${commit:0:9} into main first; CI looks for the commit a run built."
          fi
          return
        fi
        reason="Run [$id]($runs_url/$id) built the same inputs, but its packages expire on ${expires%T*}."
        break
        ;;
      *)
        failures=$((failures + 1))
        failed="$failed [$id]($runs_url/$id)"
        ;;
    esac
  done 3< "$work/runs"

  say "${reason:-No run that succeeded is held by this checkout.}" ''
  # One retry covers a download or runner that failed. A second failure needs a person.
  if [ "$failures" -ge 2 ]; then
    stuck="$stuck $workflow"
    say "**Not started again:** these runs failed on the same inputs:$failed. Fix what failed, or start it by hand: \`gh workflow run $workflow --ref main\`."
    return
  fi
  needed=true
  say "**Needs building** with $workflow.${failed:+ This is the one retry after$failed.}"
  say "When it succeeds, write its run id to $selected_file and empty $reviewed_file."
}

git diff --quiet HEAD || { echo "php-packages-nightly: commit or stash the changes in this checkout first" >&2; exit 1; }
unix_paths=$(listed .github/scripts/prefix-artifact.sh 'staging_inputs=(')
windows_paths=$(listed .github/scripts/windows-prefix-artifact.ps1 "\$inputs = @(")
commit=$(git rev-parse HEAD)
branch='' unix=false windows=false stuck=''

say '## PHP packages' '' "Compared $(git log -1 --format='%h (%s)')."

cargo xtask php-security-floor --update "$@" > "$work/releases"
raised=$(git diff --name-only -- '.github/*/recipe.*.json')
# GITHUB_TOKEN may not push a change to a workflow file.
git diff -- . ':!.github/workflows' > "$RUNNER_TEMP/php-releases.patch"
if [ -n "$raised" ]; then
  # shellcheck disable=SC2086 # one recipe path per word
  branch=ci/php-$(jq -r .php_version $raised | sort -u | paste -sd - -)
fi
git restore .
# shellcheck disable=SC2016 # a Markdown fence, not a command
say '' '### PHP releases' '```' "$(cat "$work/releases")" '```'

if [ -n "$branch" ]; then
  existing=$(gh api "$api/git/matching-refs/heads/$branch" --jq ".[] | select(.ref == \"refs/heads/$branch\") | .ref")
  if [ -n "$existing" ]; then
    say "The recipes name an older PHP, and branch \`$branch\` already raises it. Nothing to start. Its runs:"
    say "$(gh api "$api/actions/runs?branch=$branch&per_page=10" --jq '.workflow_runs[] | "- [\(.name) \(.id)](\(.html_url)): \(.conclusion // .status)"')"
    branch=''
  else
    unix=true windows=true
    say "The recipes name an older PHP. **Needs building:** every package, on the new branch \`$branch\`."
  fi
  # shellcheck disable=SC2016 # Markdown backticks, not a command
  say '' 'When both builds succeed, on that branch:' \
    '1. Run `cargo xtask php-security-floor --update` to raise the versions in ci.yml and release.yml.' \
    '2. Write the run ids to .github/prefix-run-id and .github/windows-prefix-run-id, and empty both staging-reviewed files.' \
    '3. Fix the tests that compare the old release with the new one, then merge without squashing or rebasing: CI looks for the commit the runs built.'
else
  set -f # git expands the globs in the paths
  # shellcheck disable=SC2086 # one path per word
  compare 'Linux and macOS' php-prefix.yml php-prefix- .github/prefix-run-id .github/prefix-staging-reviewed $unix_paths
  unix=$needed
  # shellcheck disable=SC2086 # one path per word
  compare Windows windows-php-prefix.yml windows-php-prefix- .github/windows-prefix-run-id .github/windows-prefix-staging-reviewed $windows_paths
  windows=$needed
fi

printf '%s\n' "commit=$commit" "branch=$branch" "unix=$unix" "windows=$windows" "stuck=${stuck# }" |
  tee -a "${GITHUB_OUTPUT:-/dev/null}"
