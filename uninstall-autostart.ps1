# Removes the gigachat-openai autostart entry (and optionally the second key).
# Usage: .\uninstall-autostart.ps1 [-RemoveKey2]
param([switch]$RemoveKey2)

$path = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Run'
$name = 'gigachat-openai'

if (Get-ItemProperty -Path $path -Name $name -ErrorAction SilentlyContinue) {
    Remove-ItemProperty -Path $path -Name $name
    Write-Host "Autostart removed."
} else {
    Write-Host "Autostart was not set."
}

if ($RemoveKey2) {
    [Environment]::SetEnvironmentVariable('GIGACHAT_AUTH_KEY_2', $null, 'User')
    Write-Host "GIGACHAT_AUTH_KEY_2 removed for the current user."
}
