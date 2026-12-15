# Installs (or updates) wire with voice and screen sharing.
#   irm https://raw.githubusercontent.com/dork40/wire/main/install-wire.ps1 | iex
# Safe to run again: it only adds what's missing and reinstalls wire itself.
param(
    [string]$Source = 'https://github.com/dork40/wire/archive/refs/heads/main.zip'
)
$ErrorActionPreference = 'Stop'

if (-not (Get-Command py -ErrorAction SilentlyContinue)) {
    if (Get-Command winget -ErrorAction SilentlyContinue) {
        Write-Host 'Installing Python 3.13 with winget...'
        winget install -e --id Python.Python.3.13 --scope user --accept-source-agreements --accept-package-agreements
        $env:Path = [Environment]::GetEnvironmentVariable('Path', 'User') + ';' + [Environment]::GetEnvironmentVariable('Path', 'Machine')
    }
    if (-not (Get-Command py -ErrorAction SilentlyContinue)) {
        throw 'Install Python 3.11+ from python.org, then run this again.'
    }
}

# A running wire server would lock its files during the reinstall
$servers = @(Get-CimInstance Win32_Process | Where-Object {
    $_.ExecutablePath -like '*pipx\venvs\wire-messenger*' -and
    $_.CommandLine -match 'wire-server\.py|wire-server\.exe'
})
$servers | ForEach-Object { Stop-Process -Id $_.ProcessId -Force -ErrorAction SilentlyContinue }

$env:PIPX_DEFAULT_BACKEND = 'pip'
py -m pip install --user --upgrade --quiet pipx
if ($LASTEXITCODE) { throw 'Could not install pipx.' }
py -m pipx ensurepath | Out-Null
# Reinstall cleanly; your account and settings live in %LOCALAPPDATA%\Wire and are kept
py -m pipx uninstall wire-messenger 2>$null | Out-Null
py -m pipx install $Source
if ($LASTEXITCODE) { throw 'wire did not install; see the messages above.' }
$wire = Join-Path $env:USERPROFILE '.local\bin\wire.exe'
if (Test-Path $wire) { Write-Host "Installed $(& $wire --version). Open a new terminal and run: wire" }
else { Write-Host 'Wire installed. Open a new terminal and run: wire' }
