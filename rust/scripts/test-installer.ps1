# test-installer.ps1 <wire.exe>: installs it into a temporary folder, updates it while it runs, and tries what must fail.
# For the CI job. It changes nothing outside of that folder.
param([Parameter(Mandatory)][string]$Program)
$ErrorActionPreference = 'Stop'
$installer = Join-Path $PSScriptRoot '..\..\install-wire.ps1'
$work = Join-Path ([IO.Path]::GetTempPath()) ('wire-installer-' + [Guid]::NewGuid().ToString('N'))
$bin = Join-Path $work 'a folder with spaces'
New-Item -ItemType Directory -Force -Path $bin | Out-Null
$env:WIRE_BIN = $bin
$env:WIRE_NO_UPDATE_CHECK = '1'
$env:LOCALAPPDATA = Join-Path $work 'data'
$running = $null

function Assert([bool]$Good, [string]$What) { if (-not $Good) { throw "FAILED: $What" } }
$name = 'wire-windows-x86_64.exe'
function New-Release([string]$Name) {
    $folder = Join-Path $work $Name
    New-Item -ItemType Directory -Path $folder | Out-Null
    Copy-Item -LiteralPath $Program -Destination (Join-Path $folder $script:name)
    $sum = (Get-FileHash -LiteralPath $Program).Hash.ToLower()
    [IO.File]::WriteAllText((Join-Path $folder 'SHA256SUMS'), "wire 0.0.0`n$sum  $($script:name)`n")
    $folder
}
function Test-Refused([string]$Source, [string]$Reason) {
    $said = ''
    try { & $installer $Source | Out-Null } catch { $said = "$_" }
    Assert ($said -match $Reason) "'$Source' was not refused with '$Reason' but '$said'"
}

try {
    $dist = New-Release 'release'
    $target = Join-Path $bin 'wire.exe'
    # Wire 1.x as pipx leaves it, with data in it.
    $env:PIPX_HOME = Join-Path $work 'pipx'
    $venv = Join-Path $env:PIPX_HOME 'venvs\wire-messenger'
    New-Item -ItemType Directory -Path $venv | Out-Null
    Set-Content -LiteralPath $target -Value 'the Python one'
    Set-Content -LiteralPath (Join-Path $bin 'wire-server.exe') -Value 'the Python one'
    $data = Join-Path $env:LOCALAPPDATA 'Wire'
    New-Item -ItemType Directory -Path $data | Out-Null
    foreach ($part in 'ann.key', 'release-signing-key') { Set-Content -LiteralPath (Join-Path $data $part) -Value $part }

    $said = (& $installer $dist) -join "`n"
    Assert ($said -match 'Installed .*wire') "it said: $said"
    Assert ((Get-FileHash -LiteralPath $target).Hash -eq (Get-FileHash -LiteralPath $Program).Hash) 'another program'
    Assert (-not (Test-Path -LiteralPath $venv)) '1.x is still there'
    Assert ((Get-ChildItem -LiteralPath "$data-before-2.0").Name -eq 'ann.key') 'the copy of the data'
    Assert ((Get-ChildItem -LiteralPath $data).Count -eq 2) 'data gone'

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
    Assert ($left -eq 'wire.exe') "left behind: $left"
    Assert (-not (Test-Path -LiteralPath "$data-before-2.0-2")) 'copied again without a reason'

    $before = (Get-FileHash -LiteralPath $target).Hash
    $bad = New-Release 'bad'
    Add-Content -LiteralPath (Join-Path $bad $name) -Value 'x'
    Test-Refused $bad 'checksum'
    Test-Refused 'http://127.0.0.1/x' 'Only https'
    Test-Refused (Join-Path $work 'missing') 'missing'
    Assert ((Get-FileHash -LiteralPath $target).Hash -eq $before) 'a refused program was installed'
    Write-Output "ok: PowerShell $($PSVersionTable.PSVersion)"
} finally {
    if ($running -and -not $running.HasExited) { $running.Kill(); $running.WaitForExit() }
    Remove-Item -LiteralPath $work -Recurse -Force -ErrorAction SilentlyContinue
}
