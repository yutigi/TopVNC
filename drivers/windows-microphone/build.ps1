<#
.SYNOPSIS
Builds the TopVNC Microphone driver package into drivers/windows-microphone/build.
.DESCRIPTION
Needs Visual Studio 2022 with C++ and a Windows 10.0.26100 SDK. The driver kit
comes from Microsoft's NuGet package, checked against a pinned hash, and is only
unpacked, not installed. Installs, signs and changes nothing on this computer.
.PARAMETER Wdk
An unpacked Microsoft.Windows.WDK.x64 package to use instead of downloading it.
#>
[CmdletBinding()]
param([string]$Wdk, [string]$Version = '0.0.0.1', [switch]$Analyze)

$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
$kit = '10.0.26100.0'
$wdkVersion = '10.0.26100.6584'
$wdkHash = 'C393D03DFB640B5C92F546B32F6770EF68CD3AAF691956E7D66D8E2C28A1B55E'
$build = Join-Path $PSScriptRoot 'build'
$package = Join-Path $build 'package'
$objects = Join-Path $build 'obj'
New-Item -ItemType Directory -Force $package, $objects | Out-Null

function Invoke-Tool([string]$Tool, [string[]]$Arguments) {
    & $Tool @Arguments | Out-Host
    if ($LASTEXITCODE -ne 0) { throw "$(Split-Path -Leaf $Tool) failed with exit code $LASTEXITCODE" }
}

if (-not $Wdk) {
    $Wdk = Join-Path $build "wdk-$wdkVersion"
    if (-not (Test-Path "$Wdk\c")) {
        $archive = Join-Path $build 'wdk.zip'
        Invoke-WebRequest -OutFile $archive "https://api.nuget.org/v3-flatcontainer/microsoft.windows.wdk.x64/$wdkVersion/microsoft.windows.wdk.x64.$wdkVersion.nupkg"
        if ((Get-FileHash $archive -Algorithm SHA256).Hash -ne $wdkHash) { throw 'The downloaded driver kit does not match its pinned hash.' }
        Expand-Archive $archive $Wdk -Force
        Remove-Item $archive
    }
}
$c = Join-Path $Wdk 'c'

$vswhere = "${env:ProgramFiles(x86)}\Microsoft Visual Studio\Installer\vswhere.exe"
$vs = & $vswhere -latest -version '[17.0,)' -products * -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath
if (-not $vs) { throw 'Visual Studio 2022 with C++ was not found.' }
# Take the compiler's environment for this process only.
cmd /c "`"$vs\VC\Auxiliary\Build\vcvars64.bat`" $kit >nul 2>&1 && set" | ForEach-Object {
    if ($_ -match '^(PATH|INCLUDE|LIB|LIBPATH)=(.*)$') { Set-Item "env:$($Matches[1])" $Matches[2] }
}
if ($env:INCLUDE -notlike "*$kit*") { throw "The Windows $kit SDK was not found." }

Write-Host '== Driver logic tests'
Invoke-Tool cl @('/nologo', '/std:c++17', '/W4', '/WX', '/EHsc', '/O2', "/Fo$objects\", "/Fe$objects\tests.exe", "$PSScriptRoot\tests\tests.cpp")
Invoke-Tool "$objects\tests.exe" @()

Write-Host '== Driver'
$sdkInclude = "${env:ProgramFiles(x86)}\Windows Kits\10\Include\$kit"
$compile = @(
    '/nologo', '/c', '/kernel', '/std:c++17', '/W4', '/WX', '/O2', '/Oy-', '/Zi', '/GS', '/guard:cf', '/Gz', '/Zp8', '/GF', '/Gy',
    '/Zc:wchar_t', '/Zc:inline', '/D_WIN64', '/D_AMD64_', '/DAMD64', '/DDEPRECATE_DDK_FUNCTIONS=1', '/DUNICODE', '/D_UNICODE',
    '/DPC_IMPLEMENTATION', '/D_WIN32_WINNT=0x0A00', '/DWINVER=0x0A00', '/DNTDDI_VERSION=0x0A000008', '/D_NEW_DELETE_OPERATORS_',
    # The kit's own headers do not pass /W4.
    '/external:W0', "/external:I$c\Include\$kit\km", "/external:I$c\Include\$kit\km\crt", "/external:I$c\Include\$kit\shared",
    "/external:I$sdkInclude\km", "/external:I$sdkInclude\shared",
    "/Fo$objects\", "/Fd$objects\driver.pdb", "$PSScriptRoot\src\driver.cpp")
if ($Analyze) { $compile += '/analyze', '/analyze:external-', '/analyze:WX-' }
Invoke-Tool cl $compile
$lib = "$c\Lib\$kit\km\x64"
Invoke-Tool link @(
    '/nologo', '/DRIVER', '/KERNEL', '/SUBSYSTEM:NATIVE,10.00', '/ENTRY:GsDriverEntry', '/MACHINE:X64', '/NODEFAULTLIB',
    '/RELEASE', '/DEBUG:FULL', '/OPT:REF', '/OPT:ICF', '/INCREMENTAL:NO', '/GUARD:CF', '/MERGE:_TEXT=.text;_PAGE=PAGE', '/WX',
    "/PDB:$package\topvnc-microphone.pdb", "/OUT:$package\topvnc-microphone.sys", "/LIBPATH:$lib",
    "$objects\driver.obj", 'BufferOverflowFastFailK.lib', 'ntoskrnl.lib', 'hal.lib', 'wmilib.lib', 'portcls.lib', 'stdunk.lib', 'ks.lib', 'ksguid.lib', 'libcntpr.lib')

Write-Host '== Package'
Copy-Item "$PSScriptRoot\topvnc-microphone.inf" $package -Force
$inf = "$package\topvnc-microphone.inf"
Invoke-Tool "$c\bin\$kit\x64\stampinf.exe" @('-f', $inf, '-d', '*', '-v', $Version, '-a', 'amd64')
# /w holds the package to the rules for Windows Drivers.
Invoke-Tool "$c\tools\$kit\x64\infverif.exe" @('/v', '/w', $inf)
Invoke-Tool "$c\bin\$kit\x86\Inf2Cat.exe" @("/driver:$package", '/os:10_VB_X64,10_CO_X64,10_NI_X64,10_GE_X64', '/uselocaltime')
# Creates the device on a test computer.
Copy-Item "$c\tools\$kit\x64\devcon.exe" $build -Force
Write-Host "Built $package. It is not signed, so Windows will not load it yet."
