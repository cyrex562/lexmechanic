<#
.SYNOPSIS
    Builds the web UI and server, then runs a test server on this machine.

.DESCRIPTION
    For trying the browser UI, and remote access, without the desktop app.

      Local      127.0.0.1 only, no login (the default). Open it in a browser here.
      Tailscale  127.0.0.1 only, login required, your tailnet name trusted. You then
                 run `tailscale serve` yourself (the command is printed; this script
                 never changes Tailscale's configuration).
      Lan        every interface, login required, plain HTTP. Windows Firewall will
                 ask the first time; other devices on your network can reach it.

    The library defaults to a scratch folder under target\ -- point -Library at a
    copy if you want real books. The server runs in the background; its process id
    is saved so -Stop ends exactly that server and nothing else (an installed
    Lexmechanic keeps running).

.EXAMPLE
    .\scripts\deploy-test-web.ps1
    .\scripts\deploy-test-web.ps1 -Mode Tailscale
    .\scripts\deploy-test-web.ps1 -Mode Lan -Port 8095 -SkipBuild
    .\scripts\deploy-test-web.ps1 -AddUser alice
    .\scripts\deploy-test-web.ps1 -Stop
#>
[CmdletBinding()]
param(
    [ValidateSet('Local', 'Tailscale', 'Lan')]
    [string]$Mode = 'Local',
    [int]$Port = 8090,
    [string]$Library,
    # Your tailnet name, e.g. mybox.tail1234.ts.net. Detected with `tailscale status` when omitted.
    [string]$TrustedHost,
    # Add (or re-add) a login and exit. Prompts for the password; it is never on the command line.
    [string]$AddUser,
    [switch]$ReadOnly,
    # Server folders allowed in the remote folder browser (repeatable). Empty disables it.
    [string[]]$BrowseRoot = @(),
    [switch]$SkipBuild,
    [switch]$Stop
)

$ErrorActionPreference = 'Stop'
$Repo = Split-Path -Parent $PSScriptRoot
$Target = if ($env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR } else { Join-Path $Repo 'target' }
$Server = Join-Path $Target 'release\lexmechanic_srv.exe'
$Dist = Join-Path $Repo 'web\dist'
$State = Join-Path $Target 'web-test-server'
$PidFile = Join-Path $State 'server.pid'
$LogFile = Join-Path $State 'server.log'
if (-not $Library) { $Library = Join-Path $Target 'web-test-library' }

function Stop-TestServer {
    if (-not (Test-Path $PidFile)) { Write-Host 'No test server is recorded as running.'; return }
    $id = [int](Get-Content $PidFile -Raw)
    # Only the process this script started: same id, our binary, our static dir.
    $proc = Get-CimInstance Win32_Process -Filter "ProcessId=$id" -ErrorAction SilentlyContinue
    if ($proc -and $proc.Name -eq 'lexmechanic_srv.exe' -and $proc.CommandLine -like "*$Dist*") {
        Stop-Process -Id $id -Force
        Write-Host "Stopped the test server (pid $id)."
    } else {
        Write-Host "The recorded test server (pid $id) is no longer running."
    }
    Remove-Item $PidFile -ErrorAction SilentlyContinue
}

if ($Stop) { Stop-TestServer; return }

$Library = [IO.Path]::GetFullPath($Library)
if ($Library -match '^[Zz]:') { throw 'Refusing to run against Z: (the NAS is read-only). Use a local copy.' }
New-Item -ItemType Directory -Force $State, $Library | Out-Null

# --- build -------------------------------------------------------------------
if (-not $SkipBuild) {
    Write-Host '== Building the web UI'
    Push-Location (Join-Path $Repo 'web')
    try {
        if (-not (Test-Path node_modules)) { npm ci; if ($LASTEXITCODE) { throw 'npm ci failed' } }
        node scripts/copy-pdfjs-assets.mjs; if ($LASTEXITCODE) { throw 'copying the PDF.js assets failed' }
        npm run build; if ($LASTEXITCODE) { throw 'the web build failed' }
    } finally { Pop-Location }

    Write-Host '== Building the server (release)'
    $pdfium = Join-Path $Target 'pdfium\bin'
    if (-not $env:LEXMECHANIC_PDFIUM -and (Test-Path $pdfium)) { $env:LEXMECHANIC_PDFIUM = $pdfium }
    Push-Location $Repo
    try {
        cargo build --release -p lexmechanic_srv -p lexmechanic_scraper_worker
        if ($LASTEXITCODE) { throw 'the server build failed' }
    } finally { Pop-Location }
}
if (-not (Test-Path $Server)) { throw "No server at $Server -- run without -SkipBuild first." }
if (-not (Test-Path (Join-Path $Dist 'index.html'))) { throw "No web build at $Dist -- run without -SkipBuild first." }

# --- users ---------------------------------------------------------------------
function Get-Users {
    $json = & $Server users list --json --library $Library 2>$null
    if ($LASTEXITCODE -or -not $json) { return @() }
    return @($json | ConvertFrom-Json)
}

if ($AddUser) {
    $addArgs = @('users', 'add', '--library', $Library)
    if ($ReadOnly) { $addArgs += '--readonly' }
    # `--` inside the array: Windows PowerShell 5.1 can drop a bare `--` given to
    # a native program. The server prompts for the password itself (no echo, asked twice).
    $addArgs += @('--', $AddUser)
    & $Server @addArgs
    exit $LASTEXITCODE
}

$needsLogin = $Mode -ne 'Local'
if ($needsLogin -and (Get-Users).Count -eq 0) {
    $name = Read-Host 'This mode needs a login. User name to create'
    if (-not $name) { throw 'No user created; the server will not start without one.' }
    $addArgs = @('users', 'add', '--library', $Library, '--', $name)
    & $Server @addArgs
    if ($LASTEXITCODE) { throw 'Adding the user failed.' }
}

# --- start ---------------------------------------------------------------------
Stop-TestServer | Out-Null

$serverArgs = @($Library, '--static-dir', $Dist, '--port', $Port)
foreach ($root in $BrowseRoot) {
    if ($root -and $root.Trim()) { $serverArgs += @('--browse-root', $root.Trim()) }
}
switch ($Mode) {
    'Local' { $serverArgs += @('--listen-on', '127.0.0.1') }
    'Tailscale' {
        if (-not $TrustedHost) {
            $ts = Get-Command tailscale -ErrorAction SilentlyContinue
            if (-not $ts) { throw 'tailscale is not on PATH; pass -TrustedHost <name>.ts.net' }
            $TrustedHost = ((& tailscale status --json | ConvertFrom-Json).Self.DNSName).TrimEnd('.')
            if (-not $TrustedHost) { throw 'Could not read this machine''s tailnet name; pass -TrustedHost.' }
        }
        $serverArgs += @('--listen-on', '127.0.0.1', '--auth', '--trusted-host', $TrustedHost)
    }
    'Lan' { $serverArgs += @('--listen-on', '0.0.0.0', '--auth') }
}

Write-Host "== Starting: lexmechanic_srv $($serverArgs -join ' ')"
# No -RedirectStandardOutput here: with it, Start-Process creates the child with
# handle inheritance on, so the server would also hold this script's own
# stdout/stderr, and anything capturing this script's output (a pipe, `*> file`
# in a parent shell, CI) would wait until the server exits. Without it,
# Start-Process goes through ShellExecute, which inherits no handles; cmd does
# the log redirection instead. (Not Win32_Process.Create: a process WMI starts
# fails to load the server's DLLs, STATUS_DLL_NOT_FOUND.)
$quoted = ($serverArgs | ForEach-Object { if ("$_" -match '\s') { "`"$_`"" } else { "$_" } }) -join ' '
$cmdArgs = "/d /c `"`"$Server`" $quoted > `"$LogFile`" 2> `"$LogFile.err`"`""
$wrapper = Start-Process -FilePath "$env:SystemRoot\System32\cmd.exe" -ArgumentList $cmdArgs `
    -WorkingDirectory $Repo -WindowStyle Hidden -PassThru
$wrapperId = $wrapper.Id

# Wait until it answers (or dies). The pid we record is the server's own, a
# child of the cmd wrapper; stopping it ends the wrapper too.
$up = $false
$serverId = $null
foreach ($i in 1..40) {
    Start-Sleep -Milliseconds 250
    if (-not $serverId) {
        $child = Get-CimInstance Win32_Process -Filter "ParentProcessId=$wrapperId AND Name='lexmechanic_srv.exe'" -ErrorAction SilentlyContinue
        if ($child) { $serverId = @($child)[0].ProcessId; Set-Content -Path $PidFile -Value $serverId }
    }
    if ($serverId -and -not (Get-Process -Id $serverId -ErrorAction SilentlyContinue)) { break }
    if (-not $serverId -and -not (Get-Process -Id $wrapperId -ErrorAction SilentlyContinue)) { break }
    try {
        $r = Invoke-WebRequest -UseBasicParsing -Uri "http://127.0.0.1:$Port/ajax/library-info" -TimeoutSec 2 -ErrorAction Stop
        $up = $true; break
    } catch {
        if ($_.Exception.Response) { $up = $true; break }   # 401/303 also means it is serving
    }
}
if (-not $up) {
    Write-Host "The server did not come up. Last log lines:" -ForegroundColor Red
    Get-Content "$LogFile.err", $LogFile -Tail 20 -ErrorAction SilentlyContinue
    Remove-Item $PidFile -ErrorAction SilentlyContinue
    exit 1
}

Write-Host ''
Write-Host "Test server running (pid $serverId), library: $Library" -ForegroundColor Green
Write-Host "  Logs:  $LogFile"
switch ($Mode) {
    'Local' { Write-Host "  Open:  http://127.0.0.1:$Port/" }
    'Tailscale' {
        Write-Host "  Here:  http://127.0.0.1:$Port/  (login required)"
        Write-Host ''
        Write-Host '  To reach it from your other devices, run once (this script does not):'
        Write-Host "    tailscale serve --bg --https=443 http://127.0.0.1:$Port" -ForegroundColor Yellow
        Write-Host "  then open https://$TrustedHost/"
        Write-Host "  Undo later with: tailscale serve --https=443 off"
    }
    'Lan' {
        $ips = Get-NetIPAddress -AddressFamily IPv4 -ErrorAction SilentlyContinue |
            Where-Object { $_.IPAddress -notlike '127.*' -and $_.IPAddress -notlike '169.254.*' } | ForEach-Object IPAddress
        foreach ($ip in $ips) { Write-Host "  Open:  http://${ip}:$Port/  (login required, plain HTTP)" }
    }
}
Write-Host "  Stop:  .\scripts\deploy-test-web.ps1 -Stop"
