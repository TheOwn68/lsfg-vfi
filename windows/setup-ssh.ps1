# Run in an Administrator PowerShell on the Windows 11 laptop:
#   powershell -ExecutionPolicy Bypass -File .\setup-ssh.ps1
# Enables OpenSSH Server and authorizes only the lsfg-vfi test key.

$ErrorActionPreference = 'Stop'

Write-Host '=== Installing OpenSSH Server (if needed) ==='
$cap = Get-WindowsCapability -Online -Name 'OpenSSH.Server~~~~0.0.1.0'
if ($cap.State -ne 'Installed') {
    Add-WindowsCapability -Online -Name 'OpenSSH.Server~~~~0.0.1.0'
}

Write-Host '=== Starting sshd ==='
Set-Service -Name sshd -StartupType Automatic
Start-Service sshd

Write-Host '=== Firewall rule ==='
if (-not (Get-NetFirewallRule -Name 'sshd-lsfg-test' -ErrorAction SilentlyContinue)) {
    New-NetFirewallRule -Name 'sshd-lsfg-test' -DisplayName 'OpenSSH Server (lsfg-vfi test)' `
        -Enabled True -Direction Inbound -Protocol TCP -Action Allow -LocalPort 22 | Out-Null
}

Write-Host '=== Authorizing key ==='
$sshDir = Join-Path $env:USERPROFILE '.ssh'
$auth = Join-Path $sshDir 'authorized_keys'
$key = 'ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAID3tuGrGwNJmU8Z/pkgteYap37YHq/g6tPM+ZF18G/Z2 lsfg-vfi-windows-test'
# PowerShell eats parentheses in icacls grant strings, so build the ACL
# argument in a variable first. Repair ownership in case a previous run
# removed inheritance without granting access.
$userAcl = "$($env:USERNAME):(F)"
$systemAcl = 'SYSTEM:(F)'
# Repair unconditionally: Test-Path itself throws on an ACL-locked file,
# so grant access before testing anything. Errors on a missing file are fine.
New-Item -ItemType Directory -Force -Path $sshDir | Out-Null
takeown.exe /F $sshDir 2>$null | Out-Null
icacls.exe $sshDir /grant:r $userAcl 2>$null | Out-Null
takeown.exe /F $auth 2>$null | Out-Null
icacls.exe $auth /grant:r $userAcl 2>$null | Out-Null
try {
    $existing = Get-Content $auth -Raw -ErrorAction Stop
} catch {
    $existing = ''
}
if ($existing -notmatch [regex]::Escape($key)) {
    Add-Content -Path $auth -Value $key
}
icacls.exe $sshDir /inheritance:r | Out-Null
icacls.exe $sshDir /grant:r $userAcl | Out-Null
icacls.exe $sshDir /grant:r $systemAcl | Out-Null
icacls.exe $auth /inheritance:r | Out-Null
icacls.exe $auth /grant:r $userAcl | Out-Null
icacls.exe $auth /grant:r $systemAcl | Out-Null
Write-Host "authorized_keys ACL repaired; key present: $((Get-Content $auth -Raw).Contains('ssh-ed25519'))"

Write-Host '=== Network ==='
Get-NetIPAddress -AddressFamily IPv4 | Where-Object { $_.IPAddress -notlike '127.*' } |
    Select-Object InterfaceAlias, IPAddress | Format-Table -AutoSize
Write-Host "USERNAME=$env:USERNAME"
Write-Host 'Done. Tell the other side: the IPv4 address and USERNAME above.'
