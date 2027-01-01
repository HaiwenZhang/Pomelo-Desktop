# Wait for the view-save barrier and for Windows to release the running image.
Wait-Process -Id $env:POMELO_PID -ErrorAction SilentlyContinue
$exe = $env:POMELO_EXE
$setup = $env:POMELO_SETUP
$backup = Join-Path (Split-Path -Parent $setup) 'previous.exe'
$session = $env:POMELO_UPDATE_SESSION
Remove-Item Env:POMELO_UPDATE_SESSION
Remove-Item Env:POMELO_UPDATE_FAILED -ErrorAction SilentlyContinue
$backedUp = $false
try {
    Copy-Item -LiteralPath $exe -Destination $backup -ErrorAction Stop
    $backedUp = $true
    $dir = Split-Path -Parent $exe
    $process = Start-Process -FilePath $setup -ArgumentList "/SILENT /NORESTART /DIR=`"$dir`"" -PassThru -Wait -ErrorAction Stop
    if ($process.ExitCode -ne 0) { throw "Setup failed" }
    $env:POMELO_UPDATE_SESSION = $session
    $updated = Start-Process -FilePath $exe -PassThru -ErrorAction Stop
    if ($updated.WaitForExit(500)) { throw "Launch failed" }
} catch {
    if ($backedUp) {
        try {
            Copy-Item -LiteralPath $backup -Destination $exe -Force -ErrorAction Stop
        } catch {
            # Keep the backup intact if the installed file is still locked.
            $exe = $backup
        }
    }
    $env:POMELO_UPDATE_FAILED = '1'
    $env:POMELO_UPDATE_SESSION = $session
    Start-Process -FilePath $exe -ErrorAction Stop
    if ($exe -eq $backup) { return }
}
Remove-Item -LiteralPath $setup -Force
if ($backedUp) { Remove-Item -LiteralPath $backup -Force }
Remove-Item -LiteralPath (Split-Path -Parent $setup)
