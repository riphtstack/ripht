<#
Asserts what a release ripht.exe linked against the Windows PHP prefix must do.

    run -r version       stdout is exactly <craft php-version>Windows, exit 0
    run -r argv, exit(3) the script sees its arguments, exit 3
    run -m               every crafted extension and Zend OPcache load; mbregex is mbstring's
                         mb_ereg, a build option run -m never lists
    run -r extensions    sessions start, msgpack packs, pgsql and pdo_pgsql load, and intl
                         collates with ICU's data
    run -r binary bytes  stdout is 61 0a 62 0a (no text-mode \r\n translation)
    dumpbin /dependents  system DLLs only: no php8.dll, no dynamic C runtime

ripht.exe is started through System.Diagnostics.Process with an argument list, so stdout is
read as raw bytes and no shell rewrites the PHP source.
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory)] [string] $Ripht,
    [Parameter(Mandatory)] [string] $Prefix,
    [Parameter(Mandatory)] [string] $CraftFile
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

$failures = [Collections.Generic.List[string]]::new()

function Invoke-Ripht([string[]] $Arguments) {
    $start = [Diagnostics.ProcessStartInfo]::new($Ripht)
    foreach ($argument in $Arguments) { $start.ArgumentList.Add($argument) }
    $start.UseShellExecute = $false
    $start.RedirectStandardInput = $true
    $start.RedirectStandardOutput = $true
    $start.RedirectStandardError = $true

    $process = [Diagnostics.Process]::Start($start)
    $process.StandardInput.Close()
    $stderr = $process.StandardError.ReadToEndAsync()
    $stdout = [IO.MemoryStream]::new()
    $process.StandardOutput.BaseStream.CopyTo($stdout)
    $process.WaitForExit()

    [pscustomobject]@{
        Code   = $process.ExitCode
        Bytes  = $stdout.ToArray()
        Stdout = [Text.Encoding]::UTF8.GetString($stdout.ToArray())
        Stderr = $stderr.Result
    }
}

function Assert-That([bool] $Condition, [string] $Message, $Result) {
    if ($Condition) {
        Write-Host "ok: $Message"
        return
    }
    $detail = if ($Result) { " (exit $($Result.Code); stdout '$($Result.Stdout)'; stderr '$($Result.Stderr.Trim())')" } else { '' }
    $failures.Add("$Message$detail")
    Write-Host "::error::$Message$detail"
}

$phpVersion = (Select-String -LiteralPath $CraftFile -Pattern '^php-version:\s*"?([^"\s]+)"?').Matches[0].Groups[1].Value
$build = Get-Content -LiteralPath (Join-Path $Prefix 'ripht\build.json') -Raw | ConvertFrom-Json

$lock = Get-Content -LiteralPath (Join-Path $Prefix 'ripht\build-lock.json') -Raw | ConvertFrom-Json
$tools = @($lock.artifacts | Where-Object { $_.kind -eq 'tool' -and $_.sha256 -cmatch '^[a-f0-9]{64}$' })
foreach ($name in 'jom', 'meson', 'nasm', 'ninja', 'python-win', 'strawberry-perl', 'winflexbison') {
    Assert-That ($tools.name -contains $name) "the build lock records the SHA-256 of $name" $null
}
$plan = Get-Content -LiteralPath (Join-Path $Prefix 'lib\ripht-link-plan.json') -Raw | ConvertFrom-Json
Assert-That ($plan.directives -contains 'rustc-link-lib=dylib=mswsock') 'the PHP link plan includes mswsock' $null

$version = Invoke-Ripht @('run', '-r', 'echo PHP_VERSION, PHP_OS_FAMILY;')
Assert-That ($version.Code -eq 0 -and $version.Stdout -ceq "$($phpVersion)Windows") "run -r prints exactly $($phpVersion)Windows and exits 0" $version

$argv = Invoke-Ripht @('run', '-r', 'echo implode(chr(124), array_slice($argv, 1)); exit(3);', '--', 'alpha', 'beta')
Assert-That ($argv.Code -eq 3 -and $argv.Stdout -ceq 'alpha|beta') 'run -r receives its arguments and exit(3) exits 3' $argv

$modules = Invoke-Ripht @('run', '-m')
$loaded = @($modules.Stdout -split "`r?`n" | ForEach-Object { $_.Trim().ToLowerInvariant() } | Where-Object { $_ })
Assert-That ($modules.Code -eq 0) 'run -m exits 0' $modules
# PHP 8.4 builds OPcache as the crafted extension `opcache`, which run -m lists as Zend OPcache.
# mbregex is a build option of mbstring, which run -m lists under mbstring.
foreach ($module in @($build.extensions | Where-Object { $_ -ne 'opcache' -and $_ -ne 'mbregex' }) + 'Zend OPcache') {
    Assert-That ($loaded -contains $module.ToLowerInvariant()) "run -m lists $module" $null
}
if ($build.extensions -contains 'mbregex') {
    $mbregex = Invoke-Ripht @('run', '-r', 'echo function_exists(''mb_ereg'') ? ''yes'' : ''no'';')
    Assert-That ($mbregex.Code -eq 0 -and $mbregex.Stdout -ceq 'yes') "mbstring has mb_ereg (got '$($mbregex.Stdout)')" $mbregex
}

$extensions = Invoke-Ripht @('run', '-r', 'session_start(); $_SESSION[''n''] = 1; echo session_status() === PHP_SESSION_ACTIVE ? ''session'' : ''no-session'', '','', bin2hex(msgpack_pack([1])), '','', (int) (extension_loaded(''pgsql'') && extension_loaded(''pdo_pgsql'')), '','', (new Collator(''sv_SE''))->compare(''z'', "\u{e4}");')
Assert-That ($extensions.Code -eq 0 -and $extensions.Stdout -ceq 'session,9101,1,-1') "sessions start, msgpack packs, pgsql and pdo_pgsql load, and intl collates Swedish (got '$($extensions.Stdout)')" $extensions

$jit = Invoke-Ripht @('run', '-d', 'opcache.enable_cli=1', '-r', '$status = opcache_get_status(false); echo isset($status[''jit'']) ? (int) $status[''jit''][''enabled''] : ''none'';')
Assert-That ($jit.Code -eq 0 -and $jit.Stdout -ceq '0') "run -r reports compiled JIT that is off (got '$($jit.Stdout)')" $jit

$binary = Invoke-Ripht @('run', '-r', 'echo chr(97), chr(10), chr(98), chr(10);')
$hex = ($binary.Bytes | ForEach-Object { $_.ToString('x2') }) -join ' '
Assert-That ($binary.Code -eq 0 -and $hex -eq '61 0a 62 0a') "run -r writes stdout bytes 61 0a 62 0a (got '$hex')" $binary

# dumpbin ships with the MSVC toolset the build used; vswhere names its location.
$vswhere = Join-Path ${env:ProgramFiles(x86)} 'Microsoft Visual Studio\Installer\vswhere.exe'
$vsPath = & $vswhere -latest -products * -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath
$vcVersion = (Get-Content -LiteralPath (Join-Path $vsPath 'VC\Auxiliary\Build\Microsoft.VCToolsVersion.default.txt') -Raw).Trim()
$dumpbin = Join-Path $vsPath "VC\Tools\MSVC\$vcVersion\bin\Hostx64\x64\dumpbin.exe"
$dependents = & $dumpbin /nologo /dependents $Ripht
if ($LASTEXITCODE -ne 0) {
    throw "dumpbin /dependents $Ripht exited $LASTEXITCODE"
}
$dlls = @($dependents | ForEach-Object { $_.Trim() } | Where-Object { $_ -match '^[\w.-]+\.dll$' })
Write-Host "ripht.exe imports: $($dlls -join ', ')"
Assert-That ($dlls.Count -gt 0) 'dumpbin lists the imported DLLs' $null
$system32 = Join-Path $env:SystemRoot 'System32'
foreach ($dll in $dlls) {
    $name = $dll.ToLowerInvariant()
    $dynamicRuntime = $name -match '^(php\d*\.dll|vcruntime\d+(_\d+)?\.dll|msvcp\d+.*\.dll|ucrtbase.*\.dll|api-ms-win-crt-.*)$'
    # api-ms-win-core-* are API set contracts the loader resolves; they have no file.
    $system = $name.StartsWith('api-ms-win-core-') -or (Test-Path -LiteralPath (Join-Path $system32 $dll) -PathType Leaf)
    Assert-That (-not $dynamicRuntime -and $system) "ripht.exe imports only system DLLs: $dll" $null
}

if ($build.cl_banner) {
    $cl = Join-Path $vsPath "VC\Tools\MSVC\$vcVersion\bin\Hostx64\x64\cl.exe"
    $clBanner = (& $cl 2>&1 | ForEach-Object { "$_" } | Where-Object { $_ -match 'Compiler Version' } | Select-Object -First 1)
    # Objects compiled with /GL link only with the MSVC that produced them; a prefix
    # reused from an older run can predate the image's compiler.
    Write-Host "prefix compiler: $($build.cl_banner)"
    Write-Host "smoke compiler:  $clBanner"
    if ($clBanner -ne $build.cl_banner) {
        Write-Host '::warning::the smoke compiler differs from the one that built the prefix'
    }
}

if ($failures.Count -gt 0) {
    Write-Host "$($failures.Count) smoke assertion(s) failed"
    exit 1
}
Write-Host 'all smoke assertions passed'
exit 0
