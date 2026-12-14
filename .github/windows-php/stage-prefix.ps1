<#
Stages a Ripht Windows PHP prefix from a finished static-php-cli craft.

    <Prefix>\lib\*.lib             buildroot\lib, the static archive preferred over an import stub
    <Prefix>\include\php\...       php-src headers, then spc's installed headers over them
    <Prefix>\ripht\spc-config-libs.txt
    <Prefix>\ripht\build.json      provenance

static-php-cli's header install (src/Package/Target/php/windows.php, installPhpHeadersForWindows)
copies only main, Zend, TSRM, sapi\embed and the enabled extensions' top-level headers, so
main\streams, win32, sapi\cli and ext\standard\... are missing. The php-src tree fills them;
spc's copy is laid over it because spc patches some headers (zend_atomic.h) while installing
them. The two configuration headers are copied last, exactly as spc does, so neither overlay
can leave a stale one.

The self-check reads the header lists from build_contract.rs, so the prefix is refused here
for the same header the Rust build would refuse it for.
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory)] [string] $SpcRoot,
    [Parameter(Mandatory)] [string] $Prefix,
    [Parameter(Mandatory)] [string] $CraftFile,
    [Parameter(Mandatory)] [string] $SpcConfigLibs,
    [Parameter(Mandatory)] [string] $SpcSha,
    [Parameter(Mandatory)] [string] $Extensions,
    [Parameter(Mandatory)] [string] $ContractSource
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

$buildRoot = Join-Path $SpcRoot 'buildroot'
$phpSource = Join-Path $SpcRoot 'source\php-src'
$libOut = Join-Path $Prefix 'lib'
$includeOut = Join-Path $Prefix 'include\php'
$riphtOut = Join-Path $Prefix 'ripht'

foreach ($required in @($buildRoot, $phpSource)) {
    if (-not (Test-Path -LiteralPath $required -PathType Container)) {
        throw "stage-prefix: $required does not exist; the craft did not finish"
    }
}
if (Test-Path -LiteralPath $Prefix) {
    throw "stage-prefix: $Prefix already exists; stage into an empty path"
}
New-Item -ItemType Directory -Path $libOut, $includeOut, $riphtOut | Out-Null

# Libraries. spc can leave X.lib (possibly a DLL import library) beside X_a.lib (the static
# archive); the link plan resolves X.lib to X_a.lib, and the stub is not shipped at all.
$libraries = Get-ChildItem -LiteralPath (Join-Path $buildRoot 'lib') -Filter '*.lib' -File
$names = @($libraries | ForEach-Object { $_.Name.ToLowerInvariant() })
foreach ($library in $libraries) {
    $stem = [IO.Path]::GetFileNameWithoutExtension($library.Name)
    if (-not $stem.EndsWith('_a', [StringComparison]::OrdinalIgnoreCase) -and
        $names -contains "$($stem)_a.lib".ToLowerInvariant()) {
        Write-Host "skip $($library.Name): $($stem)_a.lib is the static archive"
        continue
    }
    Copy-Item -LiteralPath $library.FullName -Destination $libOut
}

function Copy-Headers([string] $From, [string] $To) {
    if (-not (Test-Path -LiteralPath $From -PathType Container)) {
        throw "stage-prefix: header source $From does not exist"
    }
    $root = (Resolve-Path -LiteralPath $From).Path.TrimEnd('\') + '\'
    Get-ChildItem -LiteralPath $From -Filter '*.h' -File -Recurse | ForEach-Object {
        $target = Join-Path $To $_.FullName.Substring($root.Length)
        New-Item -ItemType Directory -Force -Path (Split-Path -Parent $target) | Out-Null
        Copy-Item -LiteralPath $_.FullName -Destination $target -Force
    }
}

foreach ($directory in 'main', 'Zend', 'TSRM', 'win32', 'sapi\embed', 'sapi\cli') {
    Copy-Headers (Join-Path $phpSource $directory) (Join-Path $includeOut $directory)
}
Get-ChildItem -LiteralPath (Join-Path $phpSource 'ext') -Directory | ForEach-Object {
    Copy-Headers $_.FullName (Join-Path $includeOut "ext\$($_.Name)")
}
Copy-Headers (Join-Path $buildRoot 'include\php') $includeOut

Copy-Item -LiteralPath (Join-Path $phpSource 'main\config.w32.h') -Destination (Join-Path $includeOut 'main\php_config.h') -Force
Copy-Item -LiteralPath (Join-Path $phpSource 'Zend\zend_config.w32.h') -Destination (Join-Path $includeOut 'Zend\zend_config.h') -Force

# spc-config output, kept beside the prefix so the plan can be regenerated from the artifact.
Copy-Item -LiteralPath $SpcConfigLibs -Destination (Join-Path $riphtOut 'spc-config-libs.txt')

# Provenance.
$vswhere = Join-Path ${env:ProgramFiles(x86)} 'Microsoft Visual Studio\Installer\vswhere.exe'
$vsPath = & $vswhere -latest -products * -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath
$vcVersion = (Get-Content -LiteralPath (Join-Path $vsPath 'VC\Auxiliary\Build\Microsoft.VCToolsVersion.default.txt') -Raw).Trim()
$cl = Join-Path $vsPath "VC\Tools\MSVC\$vcVersion\bin\Hostx64\x64\cl.exe"
$clBanner = (& $cl 2>&1 | ForEach-Object { "$_" } | Where-Object { $_ -match 'Compiler Version' } | Select-Object -First 1)
# cl.exe without a source file may exit non-zero; its status is not this script's.
$global:LASTEXITCODE = 0
$phpVersion = (Select-String -LiteralPath (Join-Path $includeOut 'main\php_version.h') -Pattern '^#define PHP_VERSION "([^"]+)"').Matches[0].Groups[1].Value

[ordered]@{
    spc_sha            = $SpcSha
    craft_sha256       = (Get-FileHash -LiteralPath $CraftFile -Algorithm SHA256).Hash.ToLowerInvariant()
    runner_image       = $env:ImageOS
    runner_image_version = $env:ImageVersion
    msvc_tools_version = $vcVersion
    cl_banner          = $clBanner
    php_version        = $phpVersion
    thread_safety      = 'nts'
    extensions         = @($Extensions -split ',')
} | ConvertTo-Json | Set-Content -LiteralPath (Join-Path $riphtOut 'build.json') -Encoding utf8NoBOM

# Self-check.
function Get-ContractHeaders([string] $Constant) {
    $source = Get-Content -LiteralPath $ContractSource -Raw
    $pattern = "pub const $Constant\s*:\s*\[&str;\s*(\d+)\]\s*=\s*\[(.*?)\];"
    $match = [regex]::Match($source, $pattern, 'Singleline')
    if (-not $match.Success) {
        throw "stage-prefix: $Constant not found in $ContractSource"
    }
    $body = ($match.Groups[2].Value -split "`n" | Where-Object { $_ -notmatch '^\s*//' }) -join "`n"
    $headers = @([regex]::Matches($body, '"([^"]+)"') | ForEach-Object { $_.Groups[1].Value })
    if ($headers.Count -ne [int] $match.Groups[1].Value) {
        throw "stage-prefix: read $($headers.Count) of $($match.Groups[1].Value) entries of $Constant"
    }
    $headers
}

$problems = [Collections.Generic.List[string]]::new()
foreach ($header in (Get-ContractHeaders 'REQUIRED_PHP_HEADERS') + (Get-ContractHeaders 'WINDOWS_REQUIRED_PHP_HEADERS')) {
    if (-not (Test-Path -LiteralPath (Join-Path $includeOut $header) -PathType Leaf)) {
        $problems.Add("missing include\php\$header")
    }
}
if (-not (Test-Path -LiteralPath (Join-Path $libOut 'php8embed.lib') -PathType Leaf)) {
    $problems.Add('missing lib\php8embed.lib')
}
$config = Get-Content -LiteralPath (Join-Path $includeOut 'main\php_config.h')
if (-not ($config | Where-Object { ($_ -split '\s+' | Where-Object { $_ }) -join ' ' -eq '#define HAVE_JIT 1' })) {
    $problems.Add('main\php_config.h does not declare #define HAVE_JIT 1')
}
$embed = Join-Path $libOut 'php8embed.lib'
if (Test-Path -LiteralPath $embed -PathType Leaf) {
    $lib = Join-Path $vsPath "VC\Tools\MSVC\$vcVersion\bin\Hostx64\x64\lib.exe"
    $members = & $lib /NOLOGO /LIST $embed
    if ($LASTEXITCODE -ne 0) {
        throw "stage-prefix: lib /LIST php8embed.lib exited $LASTEXITCODE"
    }
    if (-not ($members | Where-Object { $_ -match '(^|[\\/])zend_jit\.obj$' })) {
        $problems.Add('lib\php8embed.lib has no zend_jit.obj member')
    }
}

if ($problems.Count -gt 0) {
    $problems | ForEach-Object { Write-Host "::error::stage-prefix: $_" }
    exit 1
}
Write-Host "staged $Prefix (PHP $phpVersion, $((Get-ChildItem -LiteralPath $libOut -Filter '*.lib').Count) libraries)"
exit 0
