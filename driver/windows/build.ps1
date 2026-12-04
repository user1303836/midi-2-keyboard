# Builds the virtual HID driver and puts the driver package into .\package:
#
#   m2kvhid.dll   the driver
#   m2kvhid.inf   its INF
#   m2kvhid.cat   the catalog: the hashes of the two files above; its signature is the
#                 package's signature
#   m2kvhid.cer   the certificate the catalog is signed with (development signing only)
#
# Needs Visual Studio 2022 or its Build Tools with the C++ workload and the "Windows Driver
# Kit" component (for Build Tools: Component.Microsoft.Windows.DriverKit.BuildTools). The
# Windows SDK and Driver Kit themselves are taken from the machine when the WDK is installed;
# otherwise they are fetched once as NuGet packages into the repository's git-ignored
# .tools\wdk (about 1.5 GB, no administrator rights needed).
#
# Signing. Windows installs a driver package only when its catalog is signed by a
# certificate the machine trusts.
#   -Sign dev     (default) a self-signed certificate, created on first use in the current
#                 user's store. Good for this machine and for anyone who chooses to trust
#                 m2kvhid.cer; never for distribution.
#   -Sign none    leaves the catalog unsigned, for a later signing step with a real
#                 certificate (CI, a release).
#   -Thumbprint   signs with that certificate from the current user's store instead.

param(
    [ValidateSet("Release", "Debug")] [string] $Configuration = "Release",
    [ValidateSet("dev", "none")] [string] $Sign = "dev",
    [string] $Thumbprint = ""
)

$ErrorActionPreference = "Stop"
Set-StrictMode -Version Latest
$here = $PSScriptRoot
$tools = Join-Path $here "..\..\.tools"
$packages = Join-Path $tools "wdk"
$kitVersion = "10.0.26100.6584" # the same as WdkPackageVersion in Directory.Build.props

$vswhere = Join-Path ${env:ProgramFiles(x86)} "Microsoft Visual Studio\Installer\vswhere.exe"
if (-not (Test-Path $vswhere)) { throw "Visual Studio (or its Build Tools) is not installed." }
# The 64-bit MSBuild: the kit's packages carry only 64-bit build tools.
$msbuild = & $vswhere -latest -products * -requires Microsoft.Component.MSBuild -find "MSBuild\**\Bin\amd64\MSBuild.exe" | Select-Object -First 1
if (-not $msbuild) { throw "MSBuild was not found." }

$installedKit = Join-Path ${env:ProgramFiles(x86)} "Windows Kits\10\Include\wdf"
if (-not (Test-Path $installedKit)) {
    $nuget = Join-Path $tools "nuget.exe"
    if (-not (Test-Path $nuget)) {
        New-Item $tools -ItemType Directory -Force | Out-Null
        Invoke-WebRequest -UseBasicParsing "https://dist.nuget.org/win-x86-commandline/latest/nuget.exe" -OutFile $nuget
    }
    foreach ($id in "Microsoft.Windows.SDK.CPP", "Microsoft.Windows.SDK.CPP.x64", "Microsoft.Windows.WDK.x64") {
        if (-not (Test-Path (Join-Path $packages "$id.$kitVersion"))) {
            & $nuget install $id -Version $kitVersion -DependencyVersion Ignore -OutputDirectory $packages -NonInteractive -Verbosity quiet
            if ($LASTEXITCODE -ne 0) { throw "Could not fetch $id $kitVersion." }
        }
    }
}

function Find-Tool([string] $name) {
    # A tool of the Windows kits, from the fetched packages or the installed kits.
    $roots = @(
        (Join-Path $packages "Microsoft.Windows.SDK.CPP.$kitVersion\c\bin"),
        (Join-Path $packages "Microsoft.Windows.WDK.x64.$kitVersion\c\bin"),
        (Join-Path ${env:ProgramFiles(x86)} "Windows Kits\10\bin")
    ) | Where-Object { Test-Path $_ }
    $found = Get-ChildItem $roots -Directory |
        Sort-Object { try { [version] $_.Name } catch { [version] "0.0" } } -Descending |
        ForEach-Object { @((Join-Path $_.FullName "x64\$name"), (Join-Path $_.FullName "x86\$name")) } |
        Where-Object { Test-Path $_ } | Select-Object -First 1
    if (-not $found) { throw "$name was not found in the Windows kits." }
    $found
}

& $msbuild (Join-Path $here "m2kvhid.vcxproj") /nologo /v:minimal /p:Configuration=$Configuration /p:Platform=x64
if ($LASTEXITCODE -ne 0) { throw "The driver did not build." }

# The build leaves the package (driver, stamped INF, catalog) in one directory.
$built = Join-Path $here "build\$Configuration\m2kvhid"
$package = Join-Path $here "package"
Remove-Item $package -Recurse -Force -ErrorAction SilentlyContinue
New-Item $package -ItemType Directory | Out-Null
foreach ($file in "m2kvhid.dll", "m2kvhid.inf", "m2kvhid.cat") {
    Copy-Item (Join-Path $built $file) $package
}

$cert = $null
if ($Thumbprint) {
    $cert = Get-Item "Cert:\CurrentUser\My\$Thumbprint"
} elseif ($Sign -eq "dev") {
    $subject = "CN=MIDI 2 Keyboard driver (development)"
    $cert = Get-ChildItem Cert:\CurrentUser\My -CodeSigningCert |
        Where-Object { $_.Subject -eq $subject -and $_.NotAfter -gt (Get-Date).AddDays(30) } |
        Select-Object -First 1
    if (-not $cert) {
        $cert = New-SelfSignedCertificate -Type CodeSigningCert -Subject $subject `
            -CertStoreLocation Cert:\CurrentUser\My -KeyUsage DigitalSignature `
            -HashAlgorithm SHA256 -NotAfter (Get-Date).AddYears(5)
    }
}
if (-not $cert) {
    Write-Host "Package (unsigned): $package"
    return
}

# A user-mode driver needs no signature of its own; the signed catalog vouches for it.
& (Find-Tool "signtool.exe") sign /q /fd SHA256 /sha1 $cert.Thumbprint (Join-Path $package "m2kvhid.cat")
if ($LASTEXITCODE -ne 0) { throw "Signing the catalog failed." }
Export-Certificate -Cert $cert -FilePath (Join-Path $package "m2kvhid.cer") | Out-Null

Write-Host "Package: $package (signed by $($cert.Subject), $($cert.Thumbprint))"
