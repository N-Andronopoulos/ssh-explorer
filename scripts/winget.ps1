# Writes the winget description of a finished build to dist\winget. Uploads nothing.
param(
    [Parameter(Mandatory)] [string]$Repository, # owner/name on GitHub
    [Parameter(Mandatory)] [string]$Tag         # for example v0.1.0
)
$ErrorActionPreference = 'Stop'
$root = Split-Path $PSScriptRoot
$id = 'NAndronopoulos.SSHExplorer'
$schema = '1.28.0'

$versions = foreach ($file in 'Cargo.toml', 'setup\Cargo.toml') {
    $text = Get-Content (Join-Path $root $file) -Raw
    [regex]::Match($text, '(?m)^version = "([^"]+)"').Groups[1].Value
}
$version = $versions[0]
if ($versions[1] -ne $version) { throw "Cargo.toml has $version but setup\Cargo.toml has $($versions[1])." }
if ($Tag -ne "v$version") { throw "The tag is $Tag but the version is $version." }

$setup = Join-Path $root 'dist\ssh-explorer-setup.exe'
$hash = (Get-FileHash $setup -Algorithm SHA256).Hash
$page = "https://github.com/$Repository"
$out = Join-Path $root 'dist\winget'
New-Item -ItemType Directory -Force $out | Out-Null

function Write-Manifest([string]$Name, [string]$Kind, [string]$Body) {
    $head = "# yaml-language-server: `$schema=https://aka.ms/winget-manifest.$Kind.$schema.schema.json`n" +
        "PackageIdentifier: $id`nPackageVersion: $version`n"
    $tail = "`nManifestType: $Kind`nManifestVersion: $schema`n"
    $text = ($head + $Body.Trim() + $tail) -replace "`r`n", "`n"
    [IO.File]::WriteAllText((Join-Path $out $Name), $text)
}

Write-Manifest "$id.yaml" 'version' 'DefaultLocale: en-US'
Write-Manifest "$id.installer.yaml" 'installer' @"
Platform:
- Windows.Desktop
MinimumOSVersion: 10.0.22000.0
InstallerType: exe
Scope: user
InstallModes:
- interactive
- silent
InstallerSwitches:
  Silent: /quiet
  SilentWithProgress: /quiet
UpgradeBehavior: install
ProductCode: ssh-explorer
Installers:
- Architecture: x64
  InstallerUrl: $page/releases/download/$Tag/ssh-explorer-setup.exe
  InstallerSha256: $hash
"@
Write-Manifest "$id.locale.en-US.yaml" 'defaultLocale' @"
PackageLocale: en-US
Publisher: Nikolas Andronopoulos
PackageName: SSH folders for Explorer
PackageUrl: $page
License: MIT
LicenseUrl: $page/blob/$Tag/LICENSE
ShortDescription: Browse ssh:// addresses in Windows 11 Explorer like any other folder.
Tags:
- explorer
- sftp
- ssh
"@
Write-Host "Ready: dist\winget ($id $version)"
