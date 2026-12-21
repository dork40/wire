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

# Screen sharing's default (native) engine captures and encodes on the GPU with
# FFmpeg and shows shares in mpv (GPU decode, lowest delay). Both are optional:
# without them wire falls back to its built-in engine and viewer.
if (Get-Command winget -ErrorAction SilentlyContinue) {
    $ffmpeg = (Get-Command ffmpeg -ErrorAction SilentlyContinue) -or
        (Test-Path (Join-Path $env:LOCALAPPDATA 'Microsoft\WinGet\Links\ffmpeg.exe')) -or
        (Get-ChildItem (Join-Path $env:LOCALAPPDATA 'Microsoft\WinGet\Packages') -Filter 'Gyan.FFmpeg*' -ErrorAction SilentlyContinue)
    if (-not $ffmpeg) {
        Write-Host 'Installing FFmpeg (GPU screen sharing) with winget...'
        winget install -e --id Gyan.FFmpeg --accept-source-agreements --accept-package-agreements | Out-Null
    }
    $mpv = (Get-Command mpv -ErrorAction SilentlyContinue) -or (Test-Path (Join-Path $env:ProgramFiles 'MPV Player\mpv.exe'))
    if (-not $mpv) {
        Write-Host 'Installing mpv (low-latency share viewer) with winget...'
        winget install -e --id shinchiro.mpv --accept-source-agreements --accept-package-agreements | Out-Null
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
