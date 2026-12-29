# For later: Wire 2 for Windows is not released, so without an argument this finds nothing. ../../install-wire.ps1 is the one for users.
# Installs or updates wire. One program in %USERPROFILE%\.local\bin (or WIRE_BIN); no administrator, no other packages.
#   powershell -ExecutionPolicy Bypass -File install-windows.ps1 <folder or https address>    takes wire-windows-x86_64.exe and
#                                                                                         SHA256SUMS from there
# Wire 1.x (the Python version) is replaced. Its account, contacts, history and settings stay and are copied first.
param([string]$From = '')

# In a block of its own, so that nothing is left behind in the window it was piped into.
& {
    param([string]$From)
    $ErrorActionPreference = 'Stop'
    $ProgressPreference = 'SilentlyContinue' # it makes downloads many times slower in PowerShell 5
    $repo = 'dork40/wire'
    $file = 'wire-windows-x86_64.exe'

    $system = if ($env:PROCESSOR_ARCHITEW6432) { $env:PROCESSOR_ARCHITEW6432 } else { $env:PROCESSOR_ARCHITECTURE }
    if ($system -ne 'AMD64') { throw "There is no wire for $system yet." }
    if ([Environment]::OSVersion.Version.Major -lt 10) { throw 'wire needs Windows 10 or newer.' }

    $bin = if ($env:WIRE_BIN) { $env:WIRE_BIN } else { Join-Path $env:USERPROFILE '.local\bin' }
    New-Item -ItemType Directory -Force -Path $bin | Out-Null
    $target = Join-Path $bin 'wire.exe'

    function Get-Part([string]$Source, [string]$To) {
        if ($Source -match '^https://') {
            [Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12
            try { Invoke-WebRequest -UseBasicParsing -Uri $Source -OutFile $To }
            catch { throw "Could not get ${Source}: $($_.Exception.Message) Right after a release it can take some minutes." }
        } elseif ($Source -match '^[a-zA-Z][a-zA-Z0-9+.-]+://') {
            throw 'Only https addresses.'
        } else {
            Copy-Item -LiteralPath $Source -Destination $To
        }
    }

    # In the same folder, so that the last step only renames.
    $new = Join-Path $bin ('.wire.' + [Guid]::NewGuid().ToString('N'))
    New-Item -ItemType Directory -Path $new | Out-Null
    try {
        if (-not $From) {
            $manifest = Join-Path $new 'manifest'
            Get-Part "https://raw.githubusercontent.com/$repo/main/release-manifest-2.json" $manifest
            $release = (Get-Content -LiteralPath $manifest -Raw | ConvertFrom-Json).version
            if ($release -notmatch '^\d+\.\d+\.\d+$') { throw 'The release information cannot be read.' }
            $From = "https://github.com/$repo/releases/download/v$release"
        }
        $program = Join-Path $new 'wire.exe'
        $sums = Join-Path $new 'sums'
        Get-Part "$From/SHA256SUMS" $sums
        Get-Part "$From/$file" $program
        $line = Get-Content -LiteralPath $sums | Where-Object { ($_ -split '\s+')[1] -eq $file }
        $wanted = if ($line) { (@($line)[0] -split '\s+')[0] }
        $found = (Get-FileHash -LiteralPath $program -Algorithm SHA256).Hash
        if (-not $wanted -or $wanted -ne $found) { throw 'The checksum does not match; nothing was installed.' }
        $version = & $program --version
        if ($LASTEXITCODE -ne 0) { throw 'The program does not start on this system; nothing was installed.' }

        # Wire 1.x lives in an environment of pipx.
        $venvs = @((Join-Path $env:USERPROFILE 'pipx\venvs'), (Join-Path $env:USERPROFILE '.local\pipx\venvs'), (Join-Path $env:LOCALAPPDATA 'pipx\pipx\venvs'), (Join-Path $env:LOCALAPPDATA 'pipx\venvs'))
        if ($env:PIPX_HOME) { $venvs = @(Join-Path $env:PIPX_HOME 'venvs') + $venvs }
        $python = @($venvs | ForEach-Object { Join-Path $_ 'wire-messenger' } | Where-Object { Test-Path -LiteralPath $_ })
        if ($python) {
            $data = Join-Path $env:LOCALAPPDATA 'Wire'
            if (Test-Path -LiteralPath $data) {
                $copy = "$data-before-2.0"
                for ($n = 2; Test-Path -LiteralPath $copy; $n++) { $copy = "$data-before-2.0-$n" }
                # %LOCALAPPDATA% belongs to this user alone, and so does what is made in it.
                New-Item -ItemType Directory -Path $copy | Out-Null
                Get-ChildItem -LiteralPath $data -Force | Where-Object Name -ne 'release-signing-key' |
                    Copy-Item -Destination $copy -Recurse -Force
                Write-Output "Your account, contacts, history and settings were copied to $copy"
            }
        }

        # Left by an update while wire was running.
        Get-ChildItem -LiteralPath $bin -Filter 'wire.old-*.exe' | Remove-Item -Force -ErrorAction SilentlyContinue
        # A running program cannot be replaced, but it can be renamed.
        $old = $null
        if (Test-Path -LiteralPath $target) {
            $old = Join-Path $bin ('wire.old-' + [Guid]::NewGuid().ToString('N') + '.exe')
            Move-Item -LiteralPath $target -Destination $old
        }
        try {
            Move-Item -LiteralPath $program -Destination $target
        } catch {
            if ($old) { Move-Item -LiteralPath $old -Destination $target }
            throw
        }
        if ($old) { Remove-Item -LiteralPath $old -Force -ErrorAction SilentlyContinue }
        foreach ($folder in $python) {
            Remove-Item -LiteralPath $folder -Recurse -Force -ErrorAction SilentlyContinue
            Remove-Item -LiteralPath (Join-Path $bin 'wire-server.exe') -Force -ErrorAction SilentlyContinue
            if (Test-Path -LiteralPath $folder) { Write-Output "Wire 1.x is still open. Close it, then delete $folder" }
            else { Write-Output 'Wire 1.x was removed.' }
        }
    } finally {
        Remove-Item -LiteralPath $new -Recurse -Force -ErrorAction SilentlyContinue
    }

    Write-Output "Installed $version in $bin"
    $user = [Environment]::GetEnvironmentVariable('Path', 'User')
    if ((("$env:Path;$user") -split ';').TrimEnd('\') -contains $bin.TrimEnd('\')) {
        Write-Output 'Run: wire'
    } elseif ($env:WIRE_BIN) {
        Write-Output "$bin is not in your PATH; run $target"
    } else {
        [Environment]::SetEnvironmentVariable('Path', (@($user, $bin) | Where-Object { $_ }) -join ';', 'User')
        Write-Output 'Open a new terminal and run: wire'
    }
} $From
