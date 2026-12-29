# install-wire.ps1 as somebody new runs it, piped into the window, and again. For throwaway computers: it really installs.
$ErrorActionPreference = 'Stop'
# GitHub's computers have places of their own for pipx, other people don't.
Remove-Item Env:PIPX_* -ErrorAction SilentlyContinue
$script = Get-Content -Raw (Join-Path $PSScriptRoot '..\install-wire.ps1')
$wire = Join-Path $env:USERPROFILE '.local\bin\wire.exe'
if (Test-Path -LiteralPath $wire) { throw 'wire is here already' }

$said = ($script | Invoke-Expression | Out-String)
$said
if ($said -notmatch 'Wire 2 is for Linux for now' -or $said -notmatch 'Installed Wire v1\.9\.0') { throw 'FAILED: a new installation' }
if ((& $wire --version) -ne 'Wire v1.9.0') { throw 'FAILED: the command' }
$time = (Get-Item -LiteralPath $wire).LastWriteTimeUtc

$said = ($script | Invoke-Expression | Out-String)
$said
if ($said -notmatch 'Nothing was changed') { throw 'FAILED: the second time' }
if ((Get-Item -LiteralPath $wire).LastWriteTimeUtc -ne $time) { throw 'FAILED: the second time changed something' }
"ok: PowerShell $($PSVersionTable.PSVersion)"
