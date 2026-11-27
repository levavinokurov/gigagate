# Sets up autostart of gigachat-openai at Windows logon (hidden window).
# Usage: .\install-autostart.ps1 [-Key2 <GigaChat 4 key>]
# If -Key2 is given, it is saved as the user environment variable GIGACHAT_AUTH_KEY_2,
# so the program starts both servers (8790 and 8791) at logon.
param([string]$Key2 = '')

$root = Split-Path -Parent $MyInvocation.MyCommand.Path
$exe  = Join-Path $root 'gigachat-openai.exe'
if (-not (Test-Path $exe)) {
    $exe = Join-Path $root 'target\release\gigachat-openai.exe'
}

if (-not (Test-Path $exe)) {
    Write-Error "Not found: $exe. Build first: cargo build --release"
    exit 1
}

if ($Key2) {
    [Environment]::SetEnvironmentVariable('GIGACHAT_AUTH_KEY_2', $Key2, 'User')
    Write-Host "Saved GIGACHAT_AUTH_KEY_2 for the current user."
}

$path  = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Run'
$name  = 'gigachat-openai'
$value = "powershell.exe -WindowStyle Hidden -Command `"Start-Process '$exe' -ArgumentList '--server' -WorkingDirectory '$root' -WindowStyle Hidden`""

Set-ItemProperty -Path $path -Name $name -Value $value
Write-Host "Autostart set: $exe"
Write-Host "The program will start at Windows logon."
