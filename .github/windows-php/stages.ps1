<#
Runs the ripht-php stages the Windows floor supports under a release ripht.exe and a release
test-host.exe, judged the way tests/run.php judges them:

    report stages   ripht.exe run tests\<stage>.php exits 0 and its last JSON report has ok === true;
                    console_endpoint runs with RIPHT_CONSOLE_SESSION_CONFIG naming the console
                    crate's session config fixture
    test-host       the report stages run.php runs under the test host run as
                    test-host.exe tests\<stage>.php [args], judged the same way
    examples        ripht.exe run examples\<name>.php exits 0 and stdout holds the example's marker
    std_streaming   the stdin sentinel is written and stdin closed, stderr stays unread for 150 ms,
                    the stdout sentinels precede the report, and the 256 KiB i % 251 stderr
                    payload is compared byte-exact

Every stage runs in its own process from -Root with a 60 s timeout. Every tests\*.php except
run.php and every examples\*.php must be listed below as must-pass or deferred; an unlisted
script, or a listed one that does not exist, fails the run before any stage starts.
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory)] [string] $Ripht,
    [Parameter(Mandatory)] [string] $TestHost,
    [Parameter(Mandatory)] [string] $Root
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

$TimeoutSeconds = 60
$TailBytes = 2048

# The report stages the Windows floor runs.
$ReportStages = @(
    'caps_enums', 'carried_scope', 'channel', 'console_endpoint', 'contract', 'debug_redaction',
    'duplex', 'duplex_finish', 'duplex_virtual_time', 'duplex_flush', 'fd_read_cap',
    'fiber_local', 'fiber_local_bench', 'fiber_local_cancel', 'fiber_local_churn', 'fingerprint',
    'fingerprint_fail_closed', 'generality', 'idle', 'memory', 'native_registration', 'net_local',
    'offload', 'parallel_guard', 'primitives', 'progress', 'scheduler', 'scope_reap', 'signals',
    'supervision_context', 'teardown_fault', 'unwind'
)

# The report stages that run under the test host, each with the arguments after its script, as
# tests/run.php assigns them: the duplex stages open its echo endpoint, offload calls its offload
# jobs, signals needs a host with no signals endpoint, and fingerprint_fail_closed needs a host
# started without a fingerprint secret.
$TestHostStages = @{
    'duplex'                  = @()
    'duplex_finish'           = @()
    'duplex_virtual_time'     = @()
    'duplex_flush'            = @()
    'fingerprint_fail_closed' = @('--no-fp-secret')
    'offload'                 = @()
    'signals'                 = @()
}

# Environment a report stage needs beyond the runner's own. The console_endpoint stage sends the
# console crate's session config fixture verbatim.
$SessionConfig = (Resolve-Path (Join-Path $PSScriptRoot '..\..\crates\ripht-console\tests\fixtures\session-config.json')).Path
$StageEnvironment = @{
    'console_endpoint' = @{ 'RIPHT_CONSOLE_SESSION_CONFIG' = $SessionConfig }
}

# The examples the Windows floor runs, each with the marker its stdout must hold.
$Examples = [ordered]@{
    'plain_app'         = '"sources"'
    'streaming'         = '"streamed_count"'
    'supervision'       = 'cancelled:Deadline'
    'capabilities'      = 'Good day, Grace.'
    'interop'           = 'amp-coroutine-ran'
    'config_resolution' = '"secret_masked"'
    'fiber_local'       = '"mixed": false'
}

# Scripts the Windows floor does not run yet, with the reason each waits.
$process = 'crosses a process through runProcess, pcntl or posix'
$Deferred = @{
    'tests\signals_host'            = 'opens the signals endpoint, which Windows does not register'
    'tests\boot_file'               = $process
    'tests\cancel_cleanup'          = $process
    'tests\carrier'                 = $process
    'tests\config_root_boot'        = $process
    'tests\config_secrets'          = $process
    'tests\crossing_fidelity'       = $process
    'tests\endpoint_registry'       = 'runs under the test host, and its fork-child case opens echo inside runProcess'
    'tests\io_robustness'           = $process
    'tests\runprocess'              = $process
    'tests\secret_out_of_band'      = $process
    'tests\supervision_edges'       = $process
    'tests\testing'                 = $process
    'tests\threw_trace'             = $process
    'tests\transport'               = $process
    'examples\remote_call'          = $process
    'examples\worker_pool'          = $process
}

$Latin1 = [Text.Encoding]::GetEncoding(28591)
$StdinSentinel = [Text.Encoding]::ASCII.GetBytes('STD-STDIN-INPUT-bytes')

# --- completeness -----------------------------------------------------------------------

$classified = [Collections.Generic.HashSet[string]]::new([StringComparer]::Ordinal)
foreach ($name in $ReportStages) { [void] $classified.Add("tests\$name") }
[void] $classified.Add('tests\std_streaming')
foreach ($name in $Examples.Keys) { [void] $classified.Add("examples\$name") }
foreach ($name in $Deferred.Keys) {
    if (-not $classified.Add($name)) { throw "$name is listed as both must-pass and deferred" }
}
foreach ($name in $TestHostStages.Keys) {
    if ($ReportStages -notcontains $name) { throw "test-host stage $name is not a report stage" }
}

$present = [Collections.Generic.HashSet[string]]::new([StringComparer]::Ordinal)
foreach ($dir in 'tests', 'examples') {
    foreach ($file in Get-ChildItem -LiteralPath (Join-Path $Root $dir) -Filter '*.php' -File) {
        if ($dir -eq 'tests' -and $file.Name -eq 'run.php') { continue }
        [void] $present.Add("$dir\$($file.BaseName)")
    }
}

$unclassified = @($present | Where-Object { -not $classified.Contains($_) } | Sort-Object)
$missing = @($classified | Where-Object { -not $present.Contains($_) } | Sort-Object)
foreach ($name in $unclassified) { Write-Host "::error::$name.php is neither a must-pass nor a deferred Windows stage" }
foreach ($name in $missing) { Write-Host "::error::$name.php is listed but does not exist" }
if ($unclassified.Count -gt 0 -or $missing.Count -gt 0) {
    Write-Host 'stage classification is incomplete; list every script in stages.ps1'
    exit 1
}

# --- one stage process -------------------------------------------------------------------

# A stage runs as `ripht.exe run <script>`, or with -OnTestHost as `test-host.exe <script>
# [arguments]`. The std-streaming stage (-Std) gets the stdin sentinel and a 150 ms stderr hold,
# so its 256 KiB stderr write parks; every other stage sees stdin EOF at once.
function Invoke-Stage(
    [string] $Script, [switch] $Std, [hashtable] $Environment = @{},
    [switch] $OnTestHost, [string[]] $Arguments = @()
) {
    if ($OnTestHost) {
        $start = [Diagnostics.ProcessStartInfo]::new($TestHost)
        $start.ArgumentList.Add($Script)
        foreach ($argument in $Arguments) { $start.ArgumentList.Add($argument) }
    } else {
        $start = [Diagnostics.ProcessStartInfo]::new($Ripht)
        $start.ArgumentList.Add('run')
        $start.ArgumentList.Add($Script)
    }
    $start.WorkingDirectory = $Root
    foreach ($name in $Environment.Keys) { $start.Environment[$name] = $Environment[$name] }
    $start.UseShellExecute = $false
    $start.RedirectStandardInput = $true
    $start.RedirectStandardOutput = $true
    $start.RedirectStandardError = $true

    $clock = [Diagnostics.Stopwatch]::StartNew()
    $child = [Diagnostics.Process]::Start($start)
    if ($Std) { $child.StandardInput.BaseStream.Write($StdinSentinel, 0, $StdinSentinel.Length) }
    $child.StandardInput.Close()
    $stdout = [IO.MemoryStream]::new()
    $stderr = [IO.MemoryStream]::new()
    $outCopy = $child.StandardOutput.BaseStream.CopyToAsync($stdout)
    if ($Std) { Start-Sleep -Milliseconds 150 }
    $errCopy = $child.StandardError.BaseStream.CopyToAsync($stderr)

    $timedOut = -not $child.WaitForExit($TimeoutSeconds * 1000)
    if ($timedOut) { $child.Kill($true) }
    [void] $outCopy.Wait(5000)
    [void] $errCopy.Wait(5000)
    $child.WaitForExit()

    [pscustomobject]@{
        TimedOut = $timedOut
        Code     = $child.ExitCode
        Stdout   = $stdout.ToArray()
        Stderr   = $stderr.ToArray()
        Seconds  = '{0:F2}' -f $clock.Elapsed.TotalSeconds
    }
}

# The last JSON object on stdout whose opening brace starts a line, tried from the last
# candidate backward; the first that decodes is the report (Check::lastReport).
function Get-LastReport([string] $Text) {
    $offset = $Text.Length
    while ($offset -gt 0) {
        $open = $Text.LastIndexOf('{', $offset - 1)
        if ($open -lt 0) { return $null }
        $offset = $open
        if ($open -ne 0 -and $Text[$open - 1] -ne "`n") { continue }
        try {
            $decoded = $Text.Substring($open).Trim() | ConvertFrom-Json -AsHashtable
        } catch {
            continue
        }
        if ($decoded -is [Collections.IDictionary]) { return $decoded }
    }
    return $null
}

function Get-ReportFailure([string] $Text) {
    $report = Get-LastReport $Text
    if ($null -eq $report) { return 'stdout carries no JSON report' }
    if ($report.Contains('ok') -and $report['ok'] -is [bool] -and $report['ok']) { return $null }
    return 'the JSON report has ok !== true'
}

function Get-Skipped([string] $Text) {
    $report = Get-LastReport $Text
    if ($null -eq $report -or -not $report.Contains('skipped')) { return @() }
    return @($report['skipped'] | Where-Object { $_ -is [string] })
}

function Get-ExitFailure($Result) {
    if ($Result.TimedOut) { return "timed out after $($Result.Seconds) s" }
    if ($Result.Code -ne 0) { return "exit code $($Result.Code)" }
    return $null
}

function Get-StdStreamingFailure($Result, [string] $Text) {
    $marker = $Text.IndexOf('STD-STDOUT-MARKER;', [StringComparison]::Ordinal)
    foreach ($sentinel in 'STD-STDOUT-MARKER;', 'STD-STDIN-OK', 'STD-BACKPRESSURE-PARKED') {
        if (-not $Text.Contains($sentinel)) { return "stdout is missing $sentinel" }
    }
    $reportFailure = Get-ReportFailure $Text
    if ($null -ne $reportFailure) { return $reportFailure }
    $report = $Text.LastIndexOf("`n{", [StringComparison]::Ordinal)
    if ($marker -gt $report) { return "the stdout marker at $marker follows the report at $report" }

    $payloadLength = 262144
    $err = $Latin1.GetString($Result.Stderr)
    $beginMark = "STD-ERR-BEGIN`n"
    $begin = $err.IndexOf($beginMark, [StringComparison]::Ordinal)
    if ($begin -lt 0) { return 'stderr is missing the BEGIN sentinel' }
    $payloadStart = $begin + $beginMark.Length
    $end = $err.IndexOf("`nSTD-ERR-END", $payloadStart, [StringComparison]::Ordinal)
    if ($end -lt 0) { return 'stderr is missing the END sentinel' }
    $length = $end - $payloadStart
    if ($length -ne $payloadLength) { return "stderr payload is $length bytes, expected $payloadLength" }

    $expected = [byte[]]::new($payloadLength)
    for ($i = 0; $i -lt $payloadLength; $i++) { $expected[$i] = [byte]($i % 251) }
    if (-not [string]::Equals($err.Substring($payloadStart, $length), $Latin1.GetString($expected), [StringComparison]::Ordinal)) {
        return 'stderr payload differs from i % 251'
    }
    return $null
}

function Format-Tail([string] $Label, [byte[]] $Bytes) {
    $text = [Text.Encoding]::UTF8.GetString($Bytes)
    if ($text.Length -gt $TailBytes) { $text = '...' + $text.Substring($text.Length - $TailBytes) }
    $text = $text.Trim()
    if ($text -eq '') { return "    ${Label}: (empty)" }
    return "    ${Label}:`n" + (($text -split "`r?`n" | ForEach-Object { "      $_" }) -join "`n")
}

# --- the run -----------------------------------------------------------------------------

$plan = [Collections.Generic.List[object]]::new()
foreach ($name in $ReportStages) { $plan.Add([pscustomobject]@{ Name = $name; Script = "tests\$name.php"; Kind = 'report'; Marker = '' }) }
$plan.Add([pscustomobject]@{ Name = 'std_streaming'; Script = 'tests\std_streaming.php'; Kind = 'std'; Marker = '' })
foreach ($name in $Examples.Keys) { $plan.Add([pscustomobject]@{ Name = $name; Script = "examples\$name.php"; Kind = 'example'; Marker = $Examples[$name] }) }

$width = ($plan | ForEach-Object { $_.Script.Length } | Measure-Object -Maximum).Maximum
$failed = [Collections.Generic.List[string]]::new()
$skipped = 0

foreach ($stage in $plan) {
    $isStd = $stage.Kind -eq 'std'
    $onTestHost = $stage.Kind -eq 'report' -and $TestHostStages.Contains($stage.Name)
    $arguments = if ($onTestHost) { [string[]] $TestHostStages[$stage.Name] } else { @() }
    $environment = if ($StageEnvironment.Contains($stage.Name)) { $StageEnvironment[$stage.Name] } else { @{} }
    $result = Invoke-Stage $stage.Script -Std:$isStd -Environment $environment -OnTestHost:$onTestHost -Arguments $arguments
    $text = [Text.Encoding]::UTF8.GetString($result.Stdout)
    $failure = Get-ExitFailure $result
    if ($null -eq $failure) {
        $failure = switch ($stage.Kind) {
            'report'  { Get-ReportFailure $text }
            'std'     { Get-StdStreamingFailure $result $text }
            'example' { if ($text.Contains($stage.Marker)) { $null } else { "stdout is missing the marker $($stage.Marker)" } }
        }
    }

    $hostName = if ($onTestHost) { 'test-host' } else { 'ripht' }
    $line = '{0,-4}  {1}  {2,-9}  {3,6} s' -f $(if ($null -eq $failure) { 'PASS' } else { 'FAIL' }), $stage.Script.PadRight($width), $hostName, $result.Seconds
    if ($null -eq $failure) {
        Write-Host $line
        foreach ($case in Get-Skipped $text) {
            Write-Host "      SKIP  $case"
            $skipped++
        }
        continue
    }
    $failed.Add($stage.Name)
    Write-Host "$line  $failure"
    Write-Host "::error::$($stage.Script): $failure"
    Write-Host (Format-Tail 'stdout' $result.Stdout)
    if (-not $isStd) { Write-Host (Format-Tail 'stderr' $result.Stderr) }
}

Write-Host ''
Write-Host "deferred on Windows: $($Deferred.Count) script(s)"
foreach ($name in $Deferred.Keys | Sort-Object) { Write-Host ('  {0}  {1}' -f $name.PadRight(32), $Deferred[$name]) }

$total = $plan.Count
$summary = "$($total - $failed.Count)/$total stages passed"
if ($skipped -gt 0) { $summary += "; $skipped case(s) skipped" }
if ($failed.Count -gt 0) { $summary += '; FAILED: ' + ($failed -join ', ') }
Write-Host ''
Write-Host $summary
exit $(if ($failed.Count -eq 0) { 0 } else { 1 })
