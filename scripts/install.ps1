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
    Set-StrictMode -Version 2

    # Throws rather than exits: under `irm | iex`, exit would close the caller's shell.
    function Fail([string] $Message) {
        throw "Ripht: $Message"
    }

    $tag = '@RIPHT_RELEASE_TAG@'
    if ($tag -notmatch '^v[0-9][A-Za-z0-9.-]*$') { Fail 'Use the installer attached to a Ripht release.' }

    if ($env:PROCESSOR_ARCHITECTURE -ne 'AMD64' -or -not [Environment]::Is64BitOperatingSystem) {
        Fail 'The Ripht installer for Windows supports x86_64.'
    }
    $platform = 'windows-x86_64'

    $riphtHome = $env:RIPHT_HOME
    if (-not $riphtHome) {
        if (-not $env:USERPROFILE) { Fail 'Set USERPROFILE or RIPHT_HOME before installing Ripht.' }
        $riphtHome = Join-Path $env:USERPROFILE '.ripht'
    }
    $riphtHome = [IO.Path]::GetFullPath($riphtHome)

    $scratch = Join-Path ([IO.Path]::GetTempPath()) ("ripht-install-" + [Guid]::NewGuid().ToString('N'))
    New-Item -ItemType Directory -Path $scratch | Out-Null
    try {
        $base = "https://github.com/riphtstack/ripht/releases/download/$tag"
        [Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12
        function Get-ReleaseFile([string] $Name) {
            $target = Join-Path $scratch $Name
            if ($env:RIPHT_INSTALL_FROM) {
                Copy-Item -LiteralPath (Join-Path $env:RIPHT_INSTALL_FROM $Name) -Destination $target
            } else {
                Invoke-WebRequest -UseBasicParsing -Uri "$base/$Name" -OutFile $target -TimeoutSec 600
            }
            $target
        }

        try { $sums = Get-ReleaseFile 'SHA256SUMS' } catch { Fail "Couldn't download the checksums for $tag." }
        $pattern = '^([0-9a-fA-F]{64})  (ripht-' + [regex]::Escape($tag.Substring(1)) + '-php8\.5\.[0-9]+-' + $platform + '\.zip)$'
        $entries = @(Get-Content -LiteralPath $sums | ForEach-Object { if ($_ -match $pattern) { [pscustomobject]@{ Sha = $Matches[1].ToLowerInvariant(); Name = $Matches[2] } } })
        if ($entries.Count -ne 1) { Fail "Couldn't find one PHP 8.5 download for $platform in $tag." }
        $entry = $entries[0]

        [Console]::Error.WriteLine("Downloading PHP 8.5 for $platform...")
        try { $archive = Get-ReleaseFile $entry.Name } catch { Fail "Couldn't download PHP 8.5 for $platform." }
        if ((Get-FileHash -Algorithm SHA256 -LiteralPath $archive).Hash.ToLowerInvariant() -ne $entry.Sha) {
            Fail 'The PHP download failed its checksum check.'
        }

        $name = [IO.Path]::GetFileNameWithoutExtension($entry.Name)
        try { Expand-Archive -LiteralPath $archive -DestinationPath $scratch } catch { Fail "Couldn't unpack the PHP download." }
        $release = Join-Path $scratch $name
        if (-not (Test-Path -LiteralPath (Join-Path $release 'bin\ripht.exe') -PathType Leaf)) {
            Fail 'The download is missing the Ripht executable.'
        }

        [Console]::Error.WriteLine('Installing Ripht and PHP...')
        $releases = Join-Path $riphtHome 'releases'
        $installed = Join-Path $releases $name
        $bin = Join-Path $riphtHome 'bin'
        New-Item -ItemType Directory -Force -Path $releases, $bin | Out-Null
        if (Test-Path -LiteralPath $installed) { Remove-Item -LiteralPath $installed -Recurse -Force }
        Move-Item -LiteralPath $release -Destination $installed
        $ripht = Join-Path $installed 'bin\ripht.exe'
        foreach ($command in 'ripht.exe', 'php.exe') {
            $link = Join-Path $bin $command
            if (Test-Path -LiteralPath $link) { Remove-Item -LiteralPath $link -Force }
            New-Item -ItemType HardLink -Path $link -Target $ripht | Out-Null
        }
    } finally {
        Remove-Item -LiteralPath $scratch -Recurse -Force -ErrorAction SilentlyContinue
    }

    Write-Host ''
    Write-Host 'Add Ripht to this shell:'
    if ($env:RIPHT_HOME) { Write-Host "  `$env:RIPHT_HOME = '$($riphtHome -replace "'", "''")'" }
    Write-Host "  `$env:Path = '$($bin -replace "'", "''");' + `$env:Path"
}
