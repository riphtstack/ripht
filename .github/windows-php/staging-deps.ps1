# The normal dependencies and features used by ripht-prefix. A release can
# change a workspace version without changing its staging code.
$dependencies = cargo tree --locked -p ripht-build --features cli -e normal --prefix none --format '{p} [{f}]'
if ($LASTEXITCODE -ne 0) { throw "Cargo couldn't resolve the Windows PHP staging dependencies" }
$dependencies -replace ' \([A-Za-z]:[\\/].*?\)(?= \[)' -replace ' \(\*\)$' -replace '^(ripht-[a-z-]+) v[^ ]+ ', '$1 ' |
    Sort-Object -CaseSensitive -Unique
