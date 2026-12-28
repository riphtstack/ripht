# shellcheck shell=bash
# Compares what a prefix run built with this checkout. Sourced by
# prefix-artifact.sh and php-packages-nightly.sh.

# staging_changes <run commit> <reviewed commit or ''> <path>...
#
# Prints the files under the paths that changed between the run's commit and
# this checkout. A reviewed commit holds changes a reviewer found to change
# nothing a staged prefix holds, so the files are compared from it instead.
# Returns 2 when the reviewed commit is not between the run's and this checkout.
staging_changes() {
  local since=$1 reviewed=$2
  shift 2
  if [ -n "$reviewed" ]; then
    git merge-base --is-ancestor "$since" "$reviewed" 2> /dev/null || return 2
    git merge-base --is-ancestor "$reviewed" HEAD 2> /dev/null || return 2
    since=$reviewed
  fi
  git diff --name-only "$since" HEAD -- "$@"
}

# A workspace crate's own version label changes with every release and no
# byte of the built PHP with it; its source is a staging input.
unversioned() { sed -E 's/^(ripht-[a-z-]+) v[^ ]+ /\1 /' "$@"; }
