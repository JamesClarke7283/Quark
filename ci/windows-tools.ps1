# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 James David Clarke
#
# Prepares a Windows job of .gitlab-ci.yml: Rust, Trunk, the Tauri CLI, WiX
# and Microsoft's compiler, linker and SDK. To be dot-sourced, because it sets
# the environment:
#
#   . ci\windows-tools.ps1 [-Tests] [-Arm64]
#
# With -Tests come Node.js, Go and Python too, which some tests drive and skip
# themselves without; with -Arm64 what a build for ARM needs in addition.
#
# The runner's jobs run as LocalService, which may not install anything. So
# Microsoft's packages are unpacked rather than installed: the packages, and
# the servers, are those of the Visual Studio Build Tools installer, and their
# licence applies. Everything goes to a directory next to the checkout, which
# is kept between jobs: only the first job downloads it.
param([switch]$Tests, [switch]$Arm64)

$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'

# Trunk's and Tauri's versions are those of ci/tools.sh and README.md.
$trunkVersion = '0.22.2'
$tauriVersion = '2.12.1'
$vcPackage = '14.44.17.14'
$sdkBuild = '26100'
$llvmMingw = '20261215'
$nodeVersion = '22.24.0'
$goVersion = '1.27.5'
$pythonVersion = '3.13.17'

$tools = Join-Path ($env:CI_BUILDS_DIR -replace '/', '\') 'quark-tools'
$downloads = "$tools\downloads"
$vs = "$tools\vs"
$sdk = "$tools\sdk"
$env:RUSTUP_HOME = "$tools\rustup"
$env:CARGO_HOME = "$tools\cargo"
New-Item -ItemType Directory -Force $downloads, "$env:CARGO_HOME\bin" | Out-Null

function Invoke-Checked([string]$Program) {
    & $Program @args
    if ($LASTEXITCODE) { throw "$Program failed with code $LASTEXITCODE" }
}

function Get-Verified([string]$Url, [string]$Sha256, [string]$Path) {
    New-Item -ItemType Directory -Force (Split-Path $Path) | Out-Null
    Invoke-Checked curl.exe -fsSL --retry 5 -o $Path $Url
    $sum = (Get-FileHash $Path -Algorithm SHA256).Hash
    if ($sum -ne $Sha256) { throw "The checksum of $Url is $sum, not $Sha256." }
}

# Runs a step once: its marker says that it has been done.
function Install-Once([string]$Name, [scriptblock]$Step) {
    $marker = "$tools\$Name.done"
    if (Test-Path $marker) { return }
    Write-Host "Installing $Name"
    & $Step
    New-Item -ItemType File -Force $marker | Out-Null
}

# A build directory only ever grows. Start afresh before it fills the disk.
if ((Test-Path target) -and (Get-PSDrive C).Free -lt 25GB) {
    Write-Host 'Less than 25 GB are free: starting afresh.'
    Remove-Item -Recurse -Force target
}

# Finds a package in what Visual Studio's channel offers at the moment, which
# comes with addresses and checksums.
$vsPackages = $null
function Get-VsPackage([string]$Id) {
    if (-not $script:vsPackages) {
        Invoke-Checked curl.exe -fsSL --retry 5 -o "$downloads\channel.json" https://aka.ms/vs/17/release/channel
        $channel = Get-Content -Raw "$downloads\channel.json" | ConvertFrom-Json
        $manifest = $channel.channelItems | Where-Object id -eq 'Microsoft.VisualStudio.Manifests.VisualStudio'
        Invoke-Checked curl.exe -fsSL --retry 5 -o "$downloads\packages.json" $manifest.payloads[0].url
        # ConvertFrom-Json of Windows PowerShell refuses a document of this size.
        Add-Type -AssemblyName System.Web.Extensions
        $json = New-Object System.Web.Script.Serialization.JavaScriptSerializer
        $json.MaxJsonLength = [int]::MaxValue
        $script:vsPackages = $json.DeserializeObject([IO.File]::ReadAllText("$downloads\packages.json"))['packages']
    }
    foreach ($package in $script:vsPackages) {
        if ($package['id'] -eq $Id -and (-not $package['language'] -or $package['language'] -in 'neutral', 'en-US')) {
            return $package
        }
    }
    throw "Visual Studio's channel no longer offers $Id."
}

function Install-Vsix([string]$Id) {
    New-Item -ItemType Directory -Force $vs | Out-Null
    foreach ($payload in (Get-VsPackage $Id)['payloads']) {
        $file = "$downloads\$Id.zip"
        Get-Verified $payload['url'] $payload['sha256'] $file
        # tar is bsdtar, which reads ZIP archives.
        Invoke-Checked tar.exe -xf $file -C $vs --strip-components 1 Contents
        Remove-Item $file
    }
}

function Install-Sdk([string[]]$Names) {
    $payloads = @{}
    foreach ($payload in (Get-VsPackage "Win11SDK_10.0.$sdkBuild")['payloads']) {
        $payloads[($payload['fileName'] -split '[/\\]')[-1]] = $payload
    }
    $folder = "$downloads\sdk"
    $unpacked = "$downloads\sdk-unpacked"
    foreach ($name in $Names) {
        $msi = "$folder\$name"
        Get-Verified $payloads[$name]['url'] $payloads[$name]['sha256'] $msi
        # The cabinets a package needs are named in it.
        $text = [Text.Encoding]::GetEncoding(28591).GetString([IO.File]::ReadAllBytes($msi))
        $cabinets = [regex]::Matches($text, '[0-9a-f]{32}\.cab') | ForEach-Object Value | Sort-Object -Unique
        foreach ($cabinet in $cabinets) {
            if (-not (Test-Path "$folder\$cabinet")) {
                Get-Verified $payloads[$cabinet]['url'] $payloads[$cabinet]['sha256'] "$folder\$cabinet"
            }
        }
        # `msiexec /a` would need the Windows Installer service. WiX's library
        # unpacks a package without it.
        $package = New-Object Microsoft.Deployment.WindowsInstaller.Package.InstallPackage `
            $msi, ([Microsoft.Deployment.WindowsInstaller.DatabaseOpenMode]::ReadOnly), $folder, $unpacked
        try { $package.ExtractFiles() } finally { $package.Close() }
    }
    $include = Get-ChildItem $unpacked -Recurse -Directory -Filter Include | Select-Object -First 1
    if (-not $include) { throw 'The SDK packages hold no Include directory.' }
    if (Test-Path $sdk) { Remove-Item -Recurse -Force $sdk }
    Move-Item $include.Parent.FullName $sdk
    Remove-Item -Recurse -Force $folder, $unpacked
}

# WiX goes where Tauri looks for it, in the version Tauri asks for. Its library
# also unpacks the SDK.
$wix = "$env:LOCALAPPDATA\tauri\WixTools314"
if (-not (Test-Path "$wix\light-wix.exe")) {
    Write-Host 'Installing WiX 3.14.1'
    Get-Verified 'https://github.com/wixtoolset/wix3/releases/download/wix3141rtm/wix314-binaries.zip' `
        '6ac824e1642d6f7277d0ed7ea09411a508f6116ba6fae0aa5f2c7daa2ff43d31' "$downloads\wix.zip"
    New-Item -ItemType Directory -Force $wix | Out-Null
    Invoke-Checked tar.exe -xf "$downloads\wix.zip" -C $wix
    # WiX's linker ends by validating the package through the Windows Installer
    # service, which refuses LocalService, and Tauri has no setting to leave
    # that out. A wrapper under the linker's name adds the option.
    Move-Item -Force "$wix\light.exe" "$wix\light-wix.exe"
    Copy-Item "$wix\light.exe.config" "$wix\light-wix.exe.config"
    Add-Type -OutputType ConsoleApplication -OutputAssembly "$wix\light.exe" -TypeDefinition @'
using System;
using System.Diagnostics;
using System.IO;
using System.Linq;
static class Light {
    static int Main(string[] args) {
        var folder = AppDomain.CurrentDomain.BaseDirectory;
        var start = new ProcessStartInfo(Path.Combine(folder, "light-wix.exe"));
        start.UseShellExecute = false;
        start.Arguments = "-sval " + string.Join(" ", args.Select(a => "\"" + a + "\""));
        using (var light = Process.Start(start)) {
            light.WaitForExit();
            return light.ExitCode;
        }
    }
}
'@
}

Install-Once "sdk-$sdkBuild" {
    Add-Type -Path "$wix\Microsoft.Deployment.WindowsInstaller.dll"
    Add-Type -Path "$wix\Microsoft.Deployment.WindowsInstaller.Package.dll"
    Install-Sdk @(
        'Universal CRT Headers Libraries and Sources-x86_en-us.msi'
        'Windows SDK Desktop Headers x86-x86_en-us.msi'
        'Windows SDK Desktop Headers x64-x86_en-us.msi'
        'Windows SDK Desktop Headers arm64-x86_en-us.msi'
        'Windows SDK OnecoreUap Headers x86-x86_en-us.msi'
        'Windows SDK OnecoreUap Headers x64-x86_en-us.msi'
        'Windows SDK OnecoreUap Headers arm64-x86_en-us.msi'
        'Windows SDK Desktop Libs x64-x86_en-us.msi'
        'Windows SDK Desktop Libs arm64-x86_en-us.msi'
        'Windows SDK for Windows Store Apps Headers-x86_en-us.msi'
        'Windows SDK for Windows Store Apps Headers OnecoreUap-x86_en-us.msi'
        'Windows SDK for Windows Store Apps Libs-x86_en-us.msi'
        'Windows SDK for Windows Store Apps Tools-x86_en-us.msi'
    )
}
Install-Once "msvc-$vcPackage" {
    foreach ($part in 'CRT.Headers.base',
        'Tools.HostX64.TargetX64.base', 'Tools.HostX64.TargetX64.Res.base',
        'CRT.x64.Desktop.base', 'CRT.x64.Store.base',
        'Tools.HostX64.TargetARM64.base', 'Tools.HostX64.TargetARM64.Res.base',
        'CRT.ARM64.Desktop.base', 'CRT.ARM64.Store.base') {
        Install-Vsix "Microsoft.VC.$vcPackage.$part"
    }
}
Install-Once "trunk-$trunkVersion" {
    Get-Verified "https://github.com/trunk-rs/trunk/releases/download/v$trunkVersion/trunk-x86_64-pc-windows-msvc.zip" `
        'd8bb35a396c6bc3df97ce108b945cb4b2f15f71b8be0972efd48b5e02664bcef' "$downloads\trunk.zip"
    Invoke-Checked tar.exe -xf "$downloads\trunk.zip" -C "$env:CARGO_HOME\bin"
}
Install-Once "tauri-$tauriVersion" {
    Get-Verified "https://github.com/tauri-apps/tauri/releases/download/tauri-cli-v$tauriVersion/cargo-tauri-x86_64-pc-windows-msvc.zip" `
        'd3919ebe0bf7013dd98293862784dd37b8f76db2d650e13a3ec11c5dd799c519' "$downloads\tauri.zip"
    Invoke-Checked tar.exe -xf "$downloads\tauri.zip" -C "$env:CARGO_HOME\bin"
}

# What Visual Studio's x64 command prompt would set. Cargo finds the tools for
# ARM through VSINSTALLDIR and WindowsSdkDir.
$vc = (Get-ChildItem "$vs\VC\Tools\MSVC" -Directory | Select-Object -First 1).FullName
$sdkVersion = (Get-ChildItem "$sdk\Include" -Directory | Select-Object -First 1).Name
$env:VSINSTALLDIR = "$vs\"
$env:VCINSTALLDIR = "$vs\VC\"
$env:VCToolsInstallDir = "$vc\"
$env:VCToolsVersion = Split-Path $vc -Leaf
$env:WindowsSdkDir = "$sdk\"
$env:WindowsSDKVersion = "$sdkVersion\"
$env:VSCMD_ARG_HOST_ARCH = 'x64'
$env:VSCMD_ARG_TGT_ARCH = 'x64'
$env:INCLUDE = (@("$vc\include") + ('ucrt', 'shared', 'um', 'winrt', 'cppwinrt' |
    ForEach-Object { "$sdk\Include\$sdkVersion\$_" })) -join ';'
$env:LIB = "$vc\lib\x64;$sdk\Lib\$sdkVersion\ucrt\x64;$sdk\Lib\$sdkVersion\um\x64"
$env:PATH = "$env:CARGO_HOME\bin;$vc\bin\Hostx64\x64;$sdk\bin\$sdkVersion\x64;$env:PATH"

if ($Tests) {
    $node = "$tools\node-$nodeVersion"
    Install-Once "node-$nodeVersion" {
        Get-Verified "https://nodejs.org/dist/v$nodeVersion/node-v$nodeVersion-win-x64.zip" `
            '4263b6f719b291ceec663d4416100e745429f3981e76eb97d362409e635e3366' "$downloads\node.zip"
        New-Item -ItemType Directory -Force $node | Out-Null
        Invoke-Checked tar.exe -xf "$downloads\node.zip" -C $node --strip-components 1
    }
    $go = "$tools\go-$goVersion"
    Install-Once "go-$goVersion" {
        Get-Verified "https://go.dev/dl/go$goVersion.windows-amd64.zip" `
            'd32fac0b088b92c35df5c230fd5e8a71f3b68c5196c5c53dd349cbcb989e1847' "$downloads\go.zip"
        New-Item -ItemType Directory -Force $go | Out-Null
        Invoke-Checked tar.exe -xf "$downloads\go.zip" -C $go --strip-components 1
    }
    # The Python Software Foundation's package for build machines: complete, and
    # without an installer.
    $python = "$tools\python-$pythonVersion"
    Install-Once "python-$pythonVersion" {
        Get-Verified "https://api.nuget.org/v3-flatcontainer/python/$pythonVersion/python.$pythonVersion.nupkg" `
            'dce409744b088f94c6e37ba41f8100c384c27e029e843237364c602d30d475e5' "$downloads\python.zip"
        New-Item -ItemType Directory -Force $python | Out-Null
        Invoke-Checked tar.exe -xf "$downloads\python.zip" -C $python --strip-components 1 tools
    }
    # Python first: Windows has a `python` of its own that only opens the store.
    $env:PATH = "$python;$env:PATH;$node;$go\bin"
    Invoke-Checked node --version
    Invoke-Checked go version
    Invoke-Checked python --version
}

# `ring` compiles its C code for Windows on ARM with Clang only.
if ($Arm64) {
    Install-Once "clang-$llvmMingw" {
        Get-Verified "https://github.com/mstorsjo/llvm-mingw/releases/download/$llvmMingw/llvm-mingw-$llvmMingw-ucrt-x86_64.zip" `
            '3a8a99a53ba23f48e8f9c41214e3170a97aeb1b0b7d9dd2eb4e2c514669a2797' "$downloads\llvm.zip"
        Invoke-Checked tar.exe -xf "$downloads\llvm.zip" -C $tools
        Remove-Item "$downloads\llvm.zip"
    }
    $env:PATH += ";$tools\llvm-mingw-$llvmMingw-ucrt-x86_64\bin"
    # LIB holds the libraries for x64, which build scripts are linked with.
    # The linker looks in these first, for what is built for ARM only.
    $env:CARGO_TARGET_AARCH64_PC_WINDOWS_MSVC_RUSTFLAGS = ("$vc\lib\arm64",
        "$sdk\Lib\$sdkVersion\ucrt\arm64", "$sdk\Lib\$sdkVersion\um\arm64" |
        ForEach-Object { "-Lnative=$_" }) -join ' '
}

if (-not (Test-Path "$env:CARGO_HOME\bin\rustup.exe")) {
    Write-Host 'Installing Rust'
    Invoke-Checked curl.exe -fsSL --retry 5 -o "$downloads\rustup-init.exe" https://static.rust-lang.org/rustup/dist/x86_64-pc-windows-msvc/rustup-init.exe
    Invoke-Checked "$downloads\rustup-init.exe" -y --quiet --profile minimal --default-toolchain none --no-modify-path
}
# The current stable; the components are in rust-toolchain.toml.
Invoke-Checked rustup --quiet toolchain install
Invoke-Checked rustup --quiet update --no-self-update stable
Invoke-Checked rustc --version
Invoke-Checked trunk --version
Invoke-Checked cargo tauri --version
