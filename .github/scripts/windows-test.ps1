# Usage: windows-test.ps1 '<cargo test arguments>'
#
# Runs one test suite. When it fails, prints what can keep Windows from starting
# a process; the printing starts none of its own until the last line. The suite
# runs once more only when Windows started none of the programs that failed
# (0xc0000142); a failed test is never run again.
param([Parameter(Mandatory)][string] $Suite)

$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $false

function Show-ProcessLimits {
    $processes = @(Get-Process)
    $handles = ($processes | Measure-Object -Property HandleCount -Sum).Sum
    Write-Output "$($processes.Count) processes hold $handles handles. The most common:"
    $processes | Group-Object -Property ProcessName -NoElement | Sort-Object -Property Count -Descending | Select-Object -First 12 | ForEach-Object { "  $($_.Count) $($_.Name)" }

    $memory = Get-CimInstance -ClassName Win32_OperatingSystem
    Write-Output "Commit left: $([int]($memory.FreeVirtualMemory / 1024)) of $([int]($memory.TotalVirtualMemorySize / 1024)) MB"

    $windows = (Get-ItemProperty -Path 'HKLM:\SYSTEM\CurrentControlSet\Control\Session Manager\SubSystems').Windows
    Write-Output "Desktop heap limits in KB: $([regex]::Match($windows, 'SharedSection=\S+').Value)"

    $user32 = Add-Type -Name User32 -Namespace Ripht -PassThru -MemberDefinition '[DllImport("user32.dll")] public static extern uint GetGuiResources(IntPtr process, uint kind);'
    $objects = 0
    foreach ($process in $processes) {
        try { $objects += $user32::GetGuiResources($process.Handle, 1) } catch { continue }
    }
    Write-Output "USER objects in the processes this job may open: $objects"

    & $env:ComSpec /d /c exit 0
    Write-Output "A new process exits with 0x$('{0:x8}' -f $LASTEXITCODE)"
}

$arguments = -split $Suite
foreach ($attempt in 1, 2) {
    cargo xtask test-suite @arguments
    if ($LASTEXITCODE -eq 0) { exit 0 }

    $failed = $LASTEXITCODE
    $status = '{0:x8}' -f $failed
    Write-Output "cargo test $Suite exited with 0x$status"
    try { Show-ProcessLimits } catch { Write-Output "Reading the process limits failed: $_" }
    if ($status -ne 'c0000142') { break }
    if ($attempt -eq 1) { Write-Output "::warning::Windows did not start the programs that failed in cargo test $Suite. Running it once more." }
}
exit $failed
