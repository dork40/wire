# Installs (or updates) wire-rs, the Rust version of Wire, next to the Python one: `wire` stays as it is.
#   powershell -ExecutionPolicy Bypass -File install-wire-rs.ps1                  the newest release
#   powershell -ExecutionPolicy Bypass -File install-wire-rs.ps1 <file or URL>    this program; its checksum is expected
#                                                                                next to it, with .sha256 at the end
# One program in %USERPROFILE%\.local\bin (or WIRE_RS_BIN). No Python, no administrator, no other packages.
param(
    [string]$Source = 'https://github.com/dork40/wire/releases/latest/download/wire-rs-windows-x86_64.exe'
)
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue' # it makes downloads many times slower in PowerShell 5

$system = if ($env:PROCESSOR_ARCHITEW6432) { $env:PROCESSOR_ARCHITEW6432 } else { $env:PROCESSOR_ARCHITECTURE }
if ($system -ne 'AMD64') { throw "There is no wire-rs for $system yet." }
if ([Environment]::OSVersion.Version.Major -lt 10) { throw 'wire-rs needs Windows 10 or newer.' }

$bin = if ($env:WIRE_RS_BIN) { $env:WIRE_RS_BIN } else { Join-Path $env:USERPROFILE '.local\bin' }
New-Item -ItemType Directory -Force -Path $bin | Out-Null
$target = Join-Path $bin 'wire-rs.exe'

function Get-Part([string]$From, [string]$To) {
    if ($From -match '^https://') {
        [Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12
        Invoke-WebRequest -UseBasicParsing -Uri $From -OutFile $To
    } elseif ($From -match '^[a-zA-Z][a-zA-Z0-9+.-]+://') {
        throw 'Only https addresses.'
    } else {
        Copy-Item -LiteralPath $From -Destination $To
    }
}

# In the same folder, so that the last step only renames.
$new = Join-Path $bin ('.wire-rs.' + [Guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Path $new | Out-Null
try {
    $program = Join-Path $new 'wire-rs.exe'
    $sum = Join-Path $new 'sum'
    Get-Part $Source $program
    Get-Part "$Source.sha256" $sum
    $wanted = ((Get-Content -LiteralPath $sum -TotalCount 1) -split '\s+')[0]
    $found = (Get-FileHash -LiteralPath $program -Algorithm SHA256).Hash
    if (-not $wanted -or $wanted -ne $found) { throw 'The checksum does not match; nothing was installed.' }
    $version = & $program --version
    if ($LASTEXITCODE -ne 0) { throw 'The program does not start on this system; nothing was installed.' }

    # Left by an update while wire-rs was running.
    Get-ChildItem -LiteralPath $bin -Filter 'wire-rs.old-*.exe' | Remove-Item -Force -ErrorAction SilentlyContinue
    # A running program cannot be replaced, but it can be renamed.
    $old = $null
    if (Test-Path -LiteralPath $target) {
        $old = Join-Path $bin ('wire-rs.old-' + [Guid]::NewGuid().ToString('N') + '.exe')
        Move-Item -LiteralPath $target -Destination $old
    }
    try {
        Move-Item -LiteralPath $program -Destination $target
    } catch {
        if ($old) { Move-Item -LiteralPath $old -Destination $target }
        throw
    }
    if ($old) { Remove-Item -LiteralPath $old -Force -ErrorAction SilentlyContinue }
} finally {
    Remove-Item -LiteralPath $new -Recurse -Force -ErrorAction SilentlyContinue
}

Write-Output "Installed $version in $bin. Run: wire-rs"
if (($env:Path -split ';').TrimEnd('\') -notcontains $bin.TrimEnd('\')) {
    Write-Output "$bin is not in your PATH; add it, or run $target"
}
