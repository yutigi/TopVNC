<#
.SYNOPSIS
Installs the unsigned driver from build.ps1 in a test VM, or removes it.
.DESCRIPTION
Only for a virtual machine that you can throw away; it refuses to run elsewhere.
It trusts a test certificate and loads a kernel driver that nobody has reviewed.
Take a checkpoint first. Before installing, turn Secure Boot off in the VM's
settings, run `bcdedit /set testsigning on` in the VM, and restart it.

Copy build\package, build\devcon.exe and this script to one folder in the VM.
.PARAMETER Remove
Removes the device, its driver package and the test certificate.
#>
#Requires -RunAsAdministrator
[CmdletBinding()]
param([switch]$Remove)

$ErrorActionPreference = 'Stop'
$subject = 'CN=TopVNC driver test'
$hardware = 'ROOT\TopVNCMicrophone'

$system = Get-CimInstance Win32_ComputerSystem
if ("$($system.Manufacturer) $($system.Model)" -notmatch 'Virtual|VMware|QEMU|KVM|Xen|Parallels') {
    throw "This is not a virtual machine ($($system.Manufacturer) $($system.Model)). Nothing was changed."
}
$devcon = Join-Path $PSScriptRoot 'devcon.exe'
$package = Join-Path $PSScriptRoot 'package'
$stores = 'Root', 'TrustedPublisher', 'My'

if ($Remove) {
    & $devcon remove $hardware
    Get-WindowsDriver -Online | Where-Object { (Split-Path -Leaf $_.OriginalFileName) -eq 'topvnc-microphone.inf' } |
        ForEach-Object { pnputil /delete-driver $_.Driver /uninstall }
    foreach ($store in $stores) {
        Get-ChildItem "Cert:\LocalMachine\$store" | Where-Object Subject -eq $subject | Remove-Item
    }
    return
}

if ((bcdedit /enum '{current}' | Out-String) -notmatch 'testsigning\s+Yes') {
    throw 'Test signing is off. Run "bcdedit /set testsigning on" and restart. Nothing was changed.'
}
$certificate = Get-ChildItem Cert:\LocalMachine\My | Where-Object Subject -eq $subject | Select-Object -First 1
if (-not $certificate) {
    $certificate = New-SelfSignedCertificate -Type CodeSigningCert -Subject $subject -CertStoreLocation Cert:\LocalMachine\My
}
$file = Join-Path $env:TEMP 'topvnc-driver-test.cer'
Export-Certificate $certificate -FilePath $file | Out-Null
foreach ($store in 'Root', 'TrustedPublisher') {
    Import-Certificate $file -CertStoreLocation "Cert:\LocalMachine\$store" | Out-Null
}
Remove-Item $file

$signature = Set-AuthenticodeSignature (Join-Path $package 'topvnc-microphone.cat') $certificate -HashAlgorithm SHA256
if ($signature.Status -ne 'Valid') { throw "Could not sign the catalog: $($signature.StatusMessage)" }

$inf = Join-Path $package 'topvnc-microphone.inf'
# A second device would be a second microphone.
$found = & $devcon find $hardware | Out-String
$command = if ($found -match 'ROOT\\') { 'update' } else { 'install' }
& $devcon $command $inf $hardware
if ($LASTEXITCODE -notin 0, 1) { throw "devcon failed with exit code $LASTEXITCODE" }
if ($LASTEXITCODE -eq 1) { Write-Host 'Restart the VM to finish.' }
Get-PnpDevice -Class AudioEndpoint, MEDIA -PresentOnly | Where-Object FriendlyName -Like '*TopVNC*' |
    Format-Table Status, Class, FriendlyName
