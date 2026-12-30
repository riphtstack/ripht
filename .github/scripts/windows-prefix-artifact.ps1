<#
Downloads the pinned Windows PHP prefix for one PHP version and checks it.

The run named in .github/windows-prefix-run-id must be a successful Windows PHP prefix run
whose commit is in this checkout's history, with no Windows prefix input changed since, and
its prefix must hold the PHP version asked for. Prints the prefix directory.

A commit in .github/windows-prefix-staging-reviewed holds Windows prefix input changes a
reviewer found to change nothing a staged Windows prefix holds, so the run's prefix still
fits: the inputs are compared from that commit instead of the run's. Empty the file when
pinning a newer run.

    windows-prefix-artifact.ps1 -Php 8.5.14 -Destination <empty directory>
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory)] [string] $Php,
    [Parameter(Mandatory)] [string] $Destination
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

$run = (Get-Content -Raw -LiteralPath .github/windows-prefix-run-id).Trim()
if ($run -notmatch '^[0-9]+$') { throw '.github/windows-prefix-run-id holds no run id' }

$info = gh run view $run --repo $env:GITHUB_REPOSITORY --json workflowName,headSha,conclusion | ConvertFrom-Json
if ($LASTEXITCODE -ne 0) { throw "gh couldn't read run $run" }
if ($info.workflowName -ne 'Windows PHP prefix' -or $info.conclusion -ne 'success') {
    throw "run $run is not a successful Windows PHP prefix run"
}

git merge-base --is-ancestor $info.headSha HEAD
if ($LASTEXITCODE -ne 0) { throw "run $run built $($info.headSha), which is not in this checkout's history" }

# Everything the Windows prefix job reads to build and stage a prefix.
$inputs = @(
    '.cargo/config.toml',
    '.github/windows-php',
    '.github/workflows/windows-php-prefix.yml',
    'crates/ripht-build/src',
    'crates/ripht-build/Cargo.toml',
    'crates/ripht-runtime-manifest/src',
    'crates/ripht-runtime-manifest/Cargo.toml'
)
$since = $info.headSha
# An empty file reads as $null.
$reviewed = "$(Get-Content -Raw -LiteralPath .github/windows-prefix-staging-reviewed)".Trim()
if ($reviewed) {
    git merge-base --is-ancestor $info.headSha $reviewed 2>$null
    $after = $LASTEXITCODE -eq 0
    git merge-base --is-ancestor $reviewed HEAD 2>$null
    if (-not $after -or $LASTEXITCODE -ne 0) {
        throw ".github/windows-prefix-staging-reviewed names $reviewed, which is not a commit between run $run's $($info.headSha) and this checkout. Empty it, or name a commit on this branch."
    }
    $since = $reviewed
}
git diff --quiet $since HEAD -- @inputs
if ($LASTEXITCODE -ne 0) {
    throw "the Windows prefix inputs changed since $since, after run $run built $($info.headSha); name a newer run in .github/windows-prefix-run-id"
}

$branch = ($Php -split '\.')[0..1] -join '.'
gh run download $run --repo $env:GITHUB_REPOSITORY --name "windows-php-prefix-$branch" --dir $Destination
if ($LASTEXITCODE -ne 0) { throw "run $run has no windows-php-prefix-$branch artifact" }

$record = Join-Path $Destination 'ripht-prefix.deps'
$recorded = Get-Content -LiteralPath $record
$resolved = .github/windows-php/staging-deps.ps1
if (Compare-Object -CaseSensitive $recorded $resolved) {
    throw "the Windows PHP staging dependencies differ from run $run; name a newer run in .github/windows-prefix-run-id"
}

$header = Join-Path $Destination 'include/php/main/php_version.h'
$version = (Select-String -LiteralPath $header -Pattern '^#define PHP_VERSION "([^"]+)"').Matches[0].Groups[1].Value
if ($version -ne $Php) { throw "run $run's windows-php-prefix-$branch holds PHP $version, not $Php" }

(Resolve-Path -LiteralPath $Destination).Path
