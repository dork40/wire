# test-installer.ps1 <wire-rs.exe>: installs it into a temporary folder, updates it while it runs, and tries what must fail.
# For the CI job. It changes nothing outside of that folder.
param([Parameter(Mandatory)][string]$Program)
$ErrorActionPreference = 'Stop'
$installer = Join-Path $PSScriptRoot '..\..\install-wire-rs.ps1'
$work = Join-Path ([IO.Path]::GetTempPath()) ('wire-installer-' + [Guid]::NewGuid().ToString('N'))
$bin = Join-Path $work 'a folder with spaces'
New-Item -ItemType Directory -Force -Path $bin | Out-Null
$env:WIRE_RS_BIN = $bin
$env:WIRE_NO_UPDATE_CHECK = '1'
$env:LOCALAPPDATA = Join-Path $work 'data'
$running = $null

function Assert([bool]$Good, [string]$What) { if (-not $Good) { throw "FAILED: $What" } }
function Write-Sum([string]$Of) {
    Set-Content -LiteralPath "$Of.sha256" -Value ((Get-FileHash -LiteralPath $Of).Hash.ToLower() + '  wire-rs.exe')
}
function Test-Refused([string]$Source, [string]$Reason) {
    $said = ''
    try { & $installer $Source | Out-Null } catch { $said = "$_" }
    Assert ($said -match $Reason) "'$Source' was not refused with '$Reason' but '$said'"
}

try {
    $dist = Join-Path $work 'wire-rs-windows-x86_64.exe'
    Copy-Item -LiteralPath $Program -Destination $dist
    Write-Sum $dist
    $target = Join-Path $bin 'wire-rs.exe'
    Set-Content -LiteralPath (Join-Path $bin 'wire.exe') -Value 'the Python one'

    $said = (& $installer $dist) -join "`n"
    Assert ($said -match 'Installed .*wire') "it said: $said"
    Assert ((Get-FileHash -LiteralPath $target).Hash -eq (Get-FileHash -LiteralPath $dist).Hash) 'another program'

    # It waits for input that never comes.
    $start = New-Object Diagnostics.ProcessStartInfo $target
    $start.UseShellExecute = $false
    $start.RedirectStandardInput = $true
    $running = [Diagnostics.Process]::Start($start)
    Start-Sleep -Seconds 2
    Assert (-not $running.HasExited) 'the program did not stay open'
    & $installer $dist | Out-Null
    Assert (-not $running.HasExited) 'the update ended the running program'
    Assert (Test-Path -LiteralPath $target) 'no program after the update'
    $running.Kill()
    $running.WaitForExit()
    & $installer $dist | Out-Null
    $left = (Get-ChildItem -LiteralPath $bin -Force | Sort-Object Name | ForEach-Object Name) -join ' '
    Assert ($left -eq 'wire.exe wire-rs.exe' -or $left -eq 'wire-rs.exe wire.exe') "left behind: $left"
    Assert ((Get-Content -LiteralPath (Join-Path $bin 'wire.exe')) -eq 'the Python one') 'it touched wire'

    $before = (Get-FileHash -LiteralPath $target).Hash
    $bad = Join-Path $work 'bad.exe'
    Copy-Item -LiteralPath $dist -Destination $bad
    Copy-Item -LiteralPath "$dist.sha256" -Destination "$bad.sha256"
    Add-Content -LiteralPath $bad -Value 'x'
    Test-Refused $bad 'checksum'
    Test-Refused 'http://127.0.0.1/x' 'Only https'
    Test-Refused (Join-Path $work 'missing.exe') 'missing.exe'
    Assert ((Get-FileHash -LiteralPath $target).Hash -eq $before) 'a refused program was installed'
    Write-Output "ok: PowerShell $($PSVersionTable.PSVersion)"
} finally {
    if ($running -and -not $running.HasExited) { $running.Kill(); $running.WaitForExit() }
    Remove-Item -LiteralPath $work -Recurse -Force -ErrorAction SilentlyContinue
}
