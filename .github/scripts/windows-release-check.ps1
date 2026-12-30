<#
Installs a Windows release from its packaged files and checks what it ships.

    -Dist        a package-windows-release output: SHA256SUMS, the two zips, the sources
    -Php         the PHP version the zips must carry
    -Installer   scripts/install.ps1, run for PHP 8.5 (the branch it installs)

PHP 8.5 is installed by install.ps1 from -Dist twice: with pwsh -File, and the way its
users run it, `irm | iex` in Windows PowerShell 5.1 with a relative RIPHT_HOME. The other
branches are unzipped the same way install.ps1 lays them out. Then:

    php -v, PHP_VERSION      the banner and constant name -Php
    php.exe                  a hard link to the release's ripht.exe
    a script file            runs with its arguments, and exit(3) exits 3
    PHP_BINARY               runs PHP again
    ripht run -r             runs PHP
    ripht setup --from       installs the release's PHP build; run again, it reports
                             already_installed, and worker.exe is bin\ripht.exe with its
                             sha256 in ripht-runtime.json; store paths stay under 248
    ripht composer           runs an @php script on the release's PHP and ends with its code
    ripht serve              a sample app answers 200
    ripht use                installs the prefix zip from a local server, and
                             ripht doctor --cargo then passes in that project
    NOTICE                   names ripht.exe, runtime/prefix/ and the prefix zip
    the prefix zip           holds php8embed.lib, the headers and the link plan
    iconv                    UTF-8 to ISO-8859-1 and back, and an ISO-8859-1 document
                             through DOM (libxml2's iconv)
    smoke.ps1                modules, JIT compiled and off, stdout bytes, system DLLs only
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory)] [string] $Dist,
    [Parameter(Mandatory)] [string] $Php,
    [Parameter(Mandatory)] [string] $Installer
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

$failures = [Collections.Generic.List[string]]::new()
function Assert-That([bool] $Condition, [string] $Message) {
    if ($Condition) { Write-Host "ok: $Message"; return }
    $failures.Add($Message)
    Write-Host "::error::$Message"
}

function Invoke-Program([string] $Path, [string[]] $Arguments) {
    $output = & $Path @Arguments 2>&1 | ForEach-Object { "$_" }
    [pscustomobject]@{ Code = $LASTEXITCODE; Text = ($output -join "`n") }
}

$Dist = (Resolve-Path -LiteralPath $Dist).Path
$summed = foreach ($line in Get-Content -LiteralPath (Join-Path $Dist 'SHA256SUMS')) {
    $sha, $name = $line -split '  ', 2
    $actual = (Get-FileHash -Algorithm SHA256 -LiteralPath (Join-Path $Dist $name)).Hash.ToLowerInvariant()
    Assert-That ($actual -eq $sha) "SHA256SUMS matches $name"
    $name
}
foreach ($file in Get-ChildItem -LiteralPath $Dist -File | Where-Object Name -ne 'SHA256SUMS') {
    Assert-That (@($summed) -contains $file.Name) "SHA256SUMS lists $($file.Name)"
}

$zip = @(Get-ChildItem -LiteralPath $Dist -Filter "ripht-*-php$Php-windows-x86_64.zip" | Where-Object { -not $_.Name.StartsWith('ripht-prefix-') })
$prefixZip = @(Get-ChildItem -LiteralPath $Dist -Filter "ripht-prefix-*-php$Php-windows-x86_64.zip")
if ($zip.Count -ne 1 -or $prefixZip.Count -ne 1) { throw "$Dist holds no single ripht and ripht-prefix zip for PHP $Php" }
$name = [IO.Path]::GetFileNameWithoutExtension($zip[0].Name)
$version = ($name -replace '^ripht-', '') -replace "-php$([regex]::Escape($Php))-windows-x86_64$", ''

$riphtHome = Join-Path $env:RUNNER_TEMP "ripht-home-$Php"
if ($Php.StartsWith('8.5.')) {
    $tagged = Join-Path $env:RUNNER_TEMP 'install.ps1'
    (Get-Content -Raw -LiteralPath $Installer).Replace('@RIPHT_RELEASE_TAG@', "v$version") | Set-Content -LiteralPath $tagged -Encoding utf8NoBOM
    $env:RIPHT_HOME = $riphtHome
    $env:RIPHT_INSTALL_FROM = $Dist
    & pwsh -NoProfile -File $tagged
    Assert-That ($LASTEXITCODE -eq 0) 'install.ps1 installs from the release files'

    Push-Location -LiteralPath $env:RUNNER_TEMP
    $env:RIPHT_HOME = "ripht-home-5-$Php"
    & powershell.exe -NoProfile -Command "Get-Content -Raw -LiteralPath '$tagged' | Invoke-Expression"
    Assert-That ($LASTEXITCODE -eq 0) 'Windows PowerShell 5.1 installs through Invoke-Expression'
    Assert-That (Test-Path -LiteralPath (Join-Path $env:RUNNER_TEMP "ripht-home-5-$Php\bin\php.exe") -PathType Leaf) 'a relative RIPHT_HOME installs under the shell location'
    Pop-Location
    Remove-Item Env:RIPHT_INSTALL_FROM, Env:RIPHT_HOME
} else {
    $releases = Join-Path $riphtHome 'releases'
    $bin = Join-Path $riphtHome 'bin'
    New-Item -ItemType Directory -Force -Path $releases, $bin | Out-Null
    Expand-Archive -LiteralPath $zip[0].FullName -DestinationPath $releases
    $env:RIPHT_HOME = $riphtHome
    $setup = Invoke-Program (Join-Path $releases "$name\bin\ripht.exe") @('setup', '--from', (Join-Path $releases $name))
    Remove-Item Env:RIPHT_HOME
    Assert-That ($setup.Code -eq 0) "ripht setup --from installs the release's PHP build ($($setup.Text))"
    foreach ($command in 'ripht.exe', 'php.exe') {
        New-Item -ItemType HardLink -Path (Join-Path $bin $command) -Target (Join-Path $releases "$name\bin\ripht.exe") | Out-Null
    }
}

$release = Join-Path $riphtHome "releases\$name"
$phpExe = Join-Path $riphtHome 'bin\php.exe'
$riphtExe = Join-Path $riphtHome 'bin\ripht.exe'

$banner = Invoke-Program $phpExe @('-v')
Assert-That ($banner.Code -eq 0 -and $banner.Text.StartsWith("PHP $Php ")) "php -v names PHP $Php (got '$(($banner.Text -split "`n")[0])')"
$constant = Invoke-Program $phpExe @('-r', 'echo PHP_VERSION;')
Assert-That ($constant.Text -ceq $Php) "PHP_VERSION is $Php (got '$($constant.Text)')"

Assert-That ((& fsutil hardlink list $phpExe | Measure-Object).Count -ge 3) 'php.exe, ripht.exe and the release binary are one file'

$script = Join-Path $env:RUNNER_TEMP "argv-$Php.php"
Set-Content -LiteralPath $script -Value '<?php echo implode(",", array_slice($argv, 1)); exit(3);' -Encoding utf8NoBOM
$run = Invoke-Program $phpExe @($script, 'alpha', 'beta')
Assert-That ($run.Code -eq 3 -and $run.Text -ceq 'alpha,beta') "a script file sees its arguments and exit(3) exits 3 (exit $($run.Code), '$($run.Text)')"

$binary = (Invoke-Program $phpExe @('-r', 'echo PHP_BINARY;')).Text
$again = Invoke-Program $binary @('-r', 'echo PHP_VERSION;')
Assert-That ($again.Text -ceq $Php) "PHP_BINARY ($binary) runs PHP $Php"

$iconvScript = Join-Path $env:RUNNER_TEMP "iconv-$Php.php"
Set-Content -LiteralPath $iconvScript -Encoding utf8NoBOM -Value @'
<?php
$latin1 = iconv('UTF-8', 'ISO-8859-1', "caf\u{e9}");
$document = new DOMDocument();
$document->loadXML("<?xml version=\"1.0\" encoding=\"ISO-8859-1\"?><a>caf\xe9</a>");
echo bin2hex($latin1), ' ', bin2hex(iconv('ISO-8859-1', 'UTF-8', $latin1)), ' ', bin2hex($document->documentElement->textContent);
'@
$iconv = Invoke-Program $phpExe @($iconvScript)
Assert-That ($iconv.Text -ceq '636166e9 636166c3a9 636166c3a9') "iconv converts UTF-8 and ISO-8859-1 both ways, and DOM reads ISO-8859-1 (got '$($iconv.Text)')"

$riphtRun = Invoke-Program $riphtExe @('run', '-r', 'echo PHP_VERSION;')
Assert-That ($riphtRun.Text -ceq $Php) 'ripht run -r runs PHP'

$env:RIPHT_HOME = $riphtHome
$setupErr = Join-Path $env:RUNNER_TEMP "setup-$Php.err"
$repeatJson = & $riphtExe setup --from $release --json 2> $setupErr | Out-String
$repeatCode = $LASTEXITCODE
if ($repeatCode -ne 0) {
    Get-Content -LiteralPath $setupErr | Write-Host
    throw "a second ripht setup --from exited $repeatCode"
}
$repeat = $repeatJson | ConvertFrom-Json
$published = $repeat.ok -and $repeat.PSObject.Properties['data'] -and $repeat.data.already_installed
Assert-That $published 'a second ripht setup --from reports already_installed'
$store = Join-Path $riphtHome 'runtimes'
$build = @(if ($published) { Get-ChildItem -LiteralPath $store -Recurse -Directory -Filter $repeat.data.build_id })
Assert-That ($build.Count -eq 1) "the build store holds the installed build"
if ($build.Count -eq 1) {
    $worker = (Get-FileHash -Algorithm SHA256 -LiteralPath (Join-Path $build[0].FullName 'worker.exe')).Hash.ToLowerInvariant()
    $launcher = (Get-FileHash -Algorithm SHA256 -LiteralPath (Join-Path $release 'bin\ripht.exe')).Hash.ToLowerInvariant()
    $runtimeProfile = Get-Content -Raw -LiteralPath (Join-Path $build[0].FullName 'ripht-runtime.json') | ConvertFrom-Json
    Assert-That ($worker -eq $launcher -and $worker -eq $runtimeProfile.artifact_digests.worker) "worker.exe is bin\ripht.exe, and ripht-runtime.json records its sha256 ($worker)"
}
$longest = (Get-ChildItem -LiteralPath $store -Recurse -Force | ForEach-Object { $_.FullName.Length } | Measure-Object -Maximum).Maximum
Assert-That ($longest -lt 248) "every build store path is shorter than 248 characters (longest $longest)"

$project = Join-Path $env:RUNNER_TEMP "composer-$Php"
New-Item -ItemType Directory -Force -Path $project | Out-Null
Set-Content -LiteralPath (Join-Path $project 'composer.json') -Value "{`"scripts`": {`"probe`": `"@php probe.php $Php`"}}" -Encoding utf8NoBOM
Set-Content -LiteralPath (Join-Path $project 'probe.php') -Value '<?php exit(PHP_VERSION === $argv[1] ? 7 : 1);' -Encoding utf8NoBOM
$composer = Invoke-Program $riphtExe @('composer', "--working-dir=$project", 'run-script', 'probe')
Assert-That ($composer.Code -eq 7) "ripht composer runs a script on PHP $Php and ends with its code (exit $($composer.Code), '$($composer.Text)')"

$app = Join-Path $env:RUNNER_TEMP "serve-app-$Php"
New-Item -ItemType Directory -Force -Path (Join-Path $app 'public') | Out-Null
Set-Content -LiteralPath (Join-Path $app 'public\index.php') -Value '<?php echo "served ", PHP_VERSION;' -Encoding utf8NoBOM
$listener = [Net.Sockets.TcpListener]::new([Net.IPAddress]::Loopback, 0)
$listener.Start()
$port = $listener.LocalEndpoint.Port
$listener.Stop()
$server = Start-Process -FilePath $riphtExe -ArgumentList @('serve', "`"$app`"", '--address', "127.0.0.1:$port") -PassThru -NoNewWindow `
    -RedirectStandardOutput (Join-Path $env:RUNNER_TEMP "serve-$Php.out") -RedirectStandardError (Join-Path $env:RUNNER_TEMP "serve-$Php.err")
$body = $null
try {
    foreach ($attempt in 1..60) {
        try {
            $response = Invoke-WebRequest -UseBasicParsing -Uri "http://127.0.0.1:$port/" -TimeoutSec 5
            if ($response.StatusCode -eq 200) { $body = $response.Content; break }
        } catch {
            if ($server.HasExited) { break }
            Start-Sleep -Milliseconds 500
        }
    }
} finally {
    if (-not $server.HasExited) { Stop-Process -Id $server.Id -Force }
}
Assert-That ($body -ceq "served $Php") "ripht serve answers 200 with the app's output (got '$body')"
if ($body -cne "served $Php") { Get-Content -LiteralPath (Join-Path $env:RUNNER_TEMP "serve-$Php.err") -ErrorAction SilentlyContinue | Write-Host }

$branch = ($Php -split '\.')[0..1] -join '.'
$served = Join-Path $env:RUNNER_TEMP "served-$Php"
$crate = Join-Path $env:RUNNER_TEMP "crate-$Php"
New-Item -ItemType Directory -Force -Path $served, (Join-Path $crate 'src') | Out-Null
New-Item -ItemType Junction -Path (Join-Path $served "v$version") -Target $Dist | Out-Null
Set-Content -LiteralPath (Join-Path $crate 'Cargo.toml') -Value "[package]`nname = `"cedar-web`"`nversion = `"0.0.0`"`nedition = `"2024`"" -Encoding utf8NoBOM
Set-Content -LiteralPath (Join-Path $crate 'src\main.rs') -Value 'fn main() {}' -Encoding utf8NoBOM
Set-Content -LiteralPath (Join-Path $crate 'ripht.toml') -Value '' -Encoding utf8NoBOM
Set-Content -LiteralPath (Join-Path $riphtHome 'config.toml') -Value "[release]`nbase_url = 'http://127.0.0.1:$port'" -Encoding utf8NoBOM
$useErr = Join-Path $env:RUNNER_TEMP "use-$Php.err"
$files = Start-Process -FilePath python -ArgumentList @('-m', 'http.server', $port, '--bind', '127.0.0.1', '--directory', "`"$served`"") -PassThru -NoNewWindow `
    -RedirectStandardOutput (Join-Path $env:RUNNER_TEMP "files-$Php.out") -RedirectStandardError (Join-Path $env:RUNNER_TEMP "files-$Php.err")
try {
    foreach ($attempt in 1..60) {
        try { Invoke-WebRequest -UseBasicParsing -Uri "http://127.0.0.1:$port/v$version/SHA256SUMS" -TimeoutSec 5 | Out-Null; break }
        catch { Start-Sleep -Milliseconds 500 }
    }
    $use = Start-Process -FilePath $riphtExe -ArgumentList @('use', $branch) -WorkingDirectory $crate -PassThru -NoNewWindow `
        -RedirectStandardOutput (Join-Path $env:RUNNER_TEMP "use-$Php.out") -RedirectStandardError $useErr
    $null = $use.Handle # Without it, ExitCode stays empty.
    $ended = $use.WaitForExit(180000)
    if (-not $ended) { Stop-Process -Id $use.Id -Force }
} finally {
    Stop-Process -Id $files.Id -Force
}
Assert-That ($ended -and $use.ExitCode -eq 0) "ripht use $branch installs the release's prefix zip ($(Get-Content -Raw -LiteralPath $useErr))"
Push-Location -LiteralPath $crate
$doctor = Invoke-Program $riphtExe @('doctor', '--cargo')
Pop-Location
Assert-That ($doctor.Code -eq 0) "ripht doctor --cargo passes after ripht use ($($doctor.Text))"
Remove-Item -LiteralPath (Join-Path $riphtHome 'config.toml')
Remove-Item Env:RIPHT_HOME

$notice = Get-Content -Raw -LiteralPath (Join-Path $release 'NOTICE')
Assert-That ($notice.Contains("bin/ripht.exe statically links PHP $Php ")) 'NOTICE names bin/ripht.exe and the PHP version'
Assert-That ($notice.Contains("runtime/prefix/ and $([IO.Path]::GetFileNameWithoutExtension($prefixZip[0].Name)).zip carry its static PHP build")) 'NOTICE names runtime/prefix/ and the prefix zip'

$prefixes = Join-Path $env:RUNNER_TEMP "ripht-prefix-$Php"
Expand-Archive -LiteralPath $prefixZip[0].FullName -DestinationPath $prefixes
$prefix = Join-Path $prefixes ([IO.Path]::GetFileNameWithoutExtension($prefixZip[0].Name))
foreach ($file in 'lib\php8embed.lib', 'lib\ripht-link-plan.json', 'include\php\main\php_version.h', 'include\php\sapi\cli\cli.h', 'ripht\build.json', 'ripht\build-lock.json', 'ripht\ripht-recipe.json', 'NOTICE') {
    Assert-That (Test-Path -LiteralPath (Join-Path $prefix $file) -PathType Leaf) "the prefix zip holds $file"
}

& (Join-Path $PSScriptRoot '..\windows-php\smoke.ps1') -Ripht $riphtExe -Prefix $prefix -CraftFile (Join-Path $PSScriptRoot "..\windows-php\craft.windows-$branch.yml")
Assert-That ($LASTEXITCODE -eq 0) 'smoke.ps1 passes against the installed ripht.exe'

if ($failures.Count -gt 0) { throw "$($failures.Count) Windows release check(s) failed" }
