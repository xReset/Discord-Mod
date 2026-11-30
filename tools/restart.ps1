# Restart Discord without inheriting an elevated terminal's permissions.
$ErrorActionPreference = 'Stop'
$shell = New-Object -ComObject Shell.Application
[int]$desktopHwnd = 0
$desktop = $shell.Windows().FindWindowSW(0, 0, 8, [ref]$desktopHwnd, 1)
if (-not $desktop) { throw 'Could not find the desktop Explorer shell to relaunch Discord.' }

$discord = Get-Process -Name Discord -ErrorAction SilentlyContinue
if ($discord) {
    $discord | Stop-Process -ErrorAction SilentlyContinue
    Wait-Process -Name Discord -Timeout 10 -ErrorAction SilentlyContinue
}
if (Get-Process -Name Discord -ErrorAction SilentlyContinue | Where-Object { -not $_.HasExited }) {
    throw 'Discord did not exit.'
}
$desktop.Document.Application.ShellExecute("$env:LOCALAPPDATA\Discord\Update.exe", '--processStart Discord.exe', '', 'open', 1)
'LAUNCH REQUESTED'
