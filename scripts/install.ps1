# Installs Ripht and PHP 8.5 for Windows x86_64 from a Ripht release.
#
#   irm https://github.com/riphtstack/ripht/releases/download/<tag>/install.ps1 | iex
#
# RIPHT_HOME chooses the install directory (default: %USERPROFILE%\.ripht).
# RIPHT_INSTALL_FROM installs from a directory holding a release's SHA256SUMS
# and Windows zip instead of downloading them.

# The script block keeps the settings and variables below out of the caller's session.
& {
    $ErrorActionPreference = 'Stop'
    $ProgressPreference = 'SilentlyContinue'
    Set-StrictMode -Version 2

    # Throws rather than exits: under `irm | iex`, exit would close the caller's shell.
    function Fail([string] $Message) {
        throw "Ripht: $Message"
    }

    $tag = '@RIPHT_RELEASE_TAG@'
    if ($tag -notmatch '^v[0-9][A-Za-z0-9.-]*$') { Fail 'Use the installer attached to a Ripht release.' }

    # A 32-bit PowerShell on 64-bit Windows reports x86 and keeps the machine's in PROCESSOR_ARCHITEW6432.
    $architecture = if ($env:PROCESSOR_ARCHITEW6432) { $env:PROCESSOR_ARCHITEW6432 } else { $env:PROCESSOR_ARCHITECTURE }
    if ($architecture -ne 'AMD64') { Fail 'The Ripht installer for Windows supports x86_64.' }
    $platform = 'windows-x86_64'

    $riphtHome = $env:RIPHT_HOME
    if (-not $riphtHome) {
        if (-not $env:USERPROFILE) { Fail 'Set USERPROFILE or RIPHT_HOME before installing Ripht.' }
        $riphtHome = Join-Path $env:USERPROFILE '.ripht'
    }
    # Resolved against the shell's location, which a cd changes and the process directory does not follow.
    $riphtHome = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($riphtHome)

    # Unpacked inside RIPHT_HOME, so moving the release into place never crosses a volume.
    New-Item -ItemType Directory -Force -Path $riphtHome | Out-Null
    $scratch = Join-Path $riphtHome ('.install-' + [Guid]::NewGuid().ToString('N'))
    New-Item -ItemType Directory -Path $scratch | Out-Null
    $protocols = [Net.ServicePointManager]::SecurityProtocol
    try {
        $base = "https://github.com/riphtstack/ripht/releases/download/$tag"
        [Net.ServicePointManager]::SecurityProtocol = $protocols -bor [Net.SecurityProtocolType]::Tls12
        function Get-ReleaseFile([string] $Name) {
            $target = Join-Path $scratch $Name
            if ($env:RIPHT_INSTALL_FROM) {
                Copy-Item -LiteralPath (Join-Path $env:RIPHT_INSTALL_FROM $Name) -Destination $target
            } else {
                Invoke-WebRequest -UseBasicParsing -Uri "$base/$Name" -OutFile $target -TimeoutSec 600
            }
            $target
        }

        # A file a running ripht.exe holds can't be deleted, but it can be renamed aside.
        function Remove-Replaced([string] $Path) {
            if (-not (Test-Path -LiteralPath $Path)) { return }
            try {
                Remove-Item -LiteralPath $Path -Recurse -Force
            } catch {
                Move-Item -LiteralPath $Path -Destination (Join-Path $scratch ('replaced-' + [Guid]::NewGuid().ToString('N')))
            }
        }

        try { $sums = Get-ReleaseFile 'SHA256SUMS' } catch { Fail "Couldn't download the checksums for ${tag}: $($_.Exception.Message)" }
        $pattern = '^([0-9a-fA-F]{64})  (ripht-' + [regex]::Escape($tag.Substring(1)) + '-php8\.5\.[0-9]+-' + $platform + '\.zip)$'
        $entries = @(Get-Content -LiteralPath $sums | ForEach-Object { if ($_ -match $pattern) { [pscustomobject]@{ Sha = $Matches[1].ToLowerInvariant(); Name = $Matches[2] } } })
        if ($entries.Count -ne 1) { Fail "Couldn't find one PHP 8.5 download for $platform in $tag." }
        $entry = $entries[0]

        [Console]::Error.WriteLine("Downloading PHP 8.5 for $platform...")
        try { $archive = Get-ReleaseFile $entry.Name } catch { Fail "Couldn't download PHP 8.5 for ${platform}: $($_.Exception.Message)" }
        if ((Get-FileHash -Algorithm SHA256 -LiteralPath $archive).Hash.ToLowerInvariant() -ne $entry.Sha) {
            Fail 'The PHP download failed its checksum check.'
        }

        $name = [IO.Path]::GetFileNameWithoutExtension($entry.Name)
        try { Expand-Archive -LiteralPath $archive -DestinationPath $scratch } catch { Fail "Couldn't unpack the PHP download: $($_.Exception.Message)" }
        $release = Join-Path $scratch $name
        if (-not (Test-Path -LiteralPath (Join-Path $release 'bin\ripht.exe') -PathType Leaf)) {
            Fail 'The download is missing the Ripht executable.'
        }

        [Console]::Error.WriteLine('Installing Ripht and PHP...')
        $releases = Join-Path $riphtHome 'releases'
        $installed = Join-Path $releases $name
        $bin = Join-Path $riphtHome 'bin'
        New-Item -ItemType Directory -Force -Path $releases, $bin | Out-Null
        Remove-Replaced $installed
        Move-Item -LiteralPath $release -Destination $installed
        $ripht = Join-Path $installed 'bin\ripht.exe'
        # setup reads the home from RIPHT_HOME; it gets the resolved path, and the caller's value is restored.
        $callerHome = $env:RIPHT_HOME
        $env:RIPHT_HOME = $riphtHome
        try {
            & $ripht setup --from $installed
            $setup = $LASTEXITCODE
        } finally {
            $env:RIPHT_HOME = $callerHome
        }
        if ($setup -ne 0) { Fail "ripht setup couldn't install PHP (exit $setup)." }
        foreach ($command in 'ripht.exe', 'php.exe') {
            $link = Join-Path $bin $command
            Remove-Replaced $link
            New-Item -ItemType HardLink -Path $link -Target $ripht | Out-Null
        }
    } finally {
        [Net.ServicePointManager]::SecurityProtocol = $protocols
        Remove-Item -LiteralPath $scratch -Recurse -Force -ErrorAction SilentlyContinue
    }

    Write-Host ''
    Write-Host 'Add Ripht to this shell:'
    if ($env:RIPHT_HOME) { Write-Host "  `$env:RIPHT_HOME = '$($riphtHome -replace "'", "''")'" }
    Write-Host "  `$env:Path = '$($bin -replace "'", "''");' + `$env:Path"
}
