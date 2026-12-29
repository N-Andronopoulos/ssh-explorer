# Builds everything and leaves one file to run: dist\ssh-explorer-setup.exe
$ErrorActionPreference = 'Stop'
$root = Split-Path $PSScriptRoot
Push-Location $root
try {
    cargo build --release
    if ($LASTEXITCODE) { throw 'The plugin did not build.' }
    cargo build --release -p ssh-explorer-setup
    if ($LASTEXITCODE) { throw 'The setup program did not build.' }
    New-Item -ItemType Directory -Force dist | Out-Null
    Copy-Item target\release\ssh-explorer-setup.exe dist\ -Force
    Write-Host 'Ready: dist\ssh-explorer-setup.exe'
} finally {
    Pop-Location
}
