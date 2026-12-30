# Wire on Windows: installs or updates wire 1.9.0, the newest version there. Wire 2 is for Linux for now.
#   irm https://raw.githubusercontent.com/dork40/wire/main/install-wire.ps1 | iex
# It needs Python 3.11 to 3.14 and gets 3.13 with winget if there is none. Your account and settings in %LOCALAPPDATA%\Wire stay.
param([string]$Source = 'https://github.com/dork40/wire/archive/refs/tags/v1.9.0.zip')

# In a block of its own, so that nothing is left behind in the window it was piped into.
& {
    param([string]$Source)
    $ErrorActionPreference = 'Stop'
    Write-Output 'Wire 2 is for Linux for now. On Windows the newest version is 1.9.0, which talks to Wire 2 as well.'

    $wire = Join-Path $env:USERPROFILE '.local\bin\wire.exe'
    if (Test-Path -LiteralPath $wire) {
        $found = "$(& $wire --version)"
        if ($found -match '^Wire v1\.9\.') { Write-Output "$found is installed already. Nothing was changed. Run: wire"; return }
        if ($found -match '^wire [2-9]') { throw "$wire is $found. Remove that file first if you want 1.9.0. Nothing was changed." }
    }

    # The newest Python may be too new for the packages wire 1.9.0 needs.
    function Find-Python {
        $versions = '3.13', '3.14', '3.12', '3.11'
        if (Get-Command py -ErrorAction SilentlyContinue) {
            $list = (py -0) -join "`n"
            foreach ($version in $versions) {
                if ($list -match ([regex]::Escape($version) + '(?![\d]|-32|-arm)')) {
                    return "$(py "-$version" -c 'import sys; print(sys.executable)')"
                }
            }
        }
        # Where it is without the launcher.
        foreach ($folder in "$env:LOCALAPPDATA\Programs\Python", $env:ProgramFiles) {
            foreach ($version in $versions) {
                $program = Join-Path $folder "Python$($version -replace '\.')\python.exe"
                if (Test-Path -LiteralPath $program) { return $program }
            }
        }
    }
    $python = Find-Python
    if (-not $python -and (Get-Command winget -ErrorAction SilentlyContinue)) {
        Write-Output 'Installing Python 3.13 with winget...'
        winget install -e --id Python.Python.3.13 --source winget --scope user --accept-source-agreements --accept-package-agreements
        $env:Path = [Environment]::GetEnvironmentVariable('Path', 'User') + ';' + [Environment]::GetEnvironmentVariable('Path', 'Machine')
        $python = Find-Python
    }
    if (-not $python) { throw 'Install Python 3.13 from python.org, then run this again. Nothing was changed.' }

    # A running wire server would lock its files.
    Get-CimInstance Win32_Process | Where-Object {
        $_.ExecutablePath -like '*pipx*\venvs\wire-messenger*' -and $_.CommandLine -match 'wire-server\.py|wire-server\.exe'
    } | ForEach-Object { Stop-Process -Id $_.ProcessId -Force -ErrorAction SilentlyContinue }

    $env:PIPX_DEFAULT_BACKEND = 'pip'
    & $python -m pip install --user --upgrade --quiet pipx
    if ($LASTEXITCODE) { throw 'Could not install pipx.' }
    & $python -m pipx ensurepath | Out-Null
    # pipx can be told to put its commands somewhere else.
    $bin = & $python -m pipx environment --value PIPX_BIN_DIR
    if ($bin) { $wire = Join-Path $bin 'wire.exe' }
    & $python -m pipx install --force $Source
    if ($LASTEXITCODE) { throw 'wire did not install; see the messages above.' }
    if (Test-Path -LiteralPath $wire) { Write-Output "Installed $(& $wire --version). Open a new terminal and run: wire" }
    else { Write-Output 'wire is installed. Open a new terminal and run: wire' }
} $Source
