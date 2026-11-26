# Builds effectcraft-helper-ofx in release and packs it for people who install it into an
# installed EffectCraft:
#
#   dist\effectcraft-helper-ofx-<version>-windows-x64.zip
#   dist\effectcraft-helper-ofx-<version>-windows-x64.zip.sha256
#
# The zip holds effectcraft-helper-ofx.exe, README.md, NOTICE, LICENSE-MIT, LICENSE-APACHE,
# LICENSE-OpenFX.txt and licenses\*. <version> is the workspace version in Cargo.toml.
#
#   .\package.ps1            # build and pack
#   .\package.ps1 -NoBuild   # pack what target\release holds
param([switch]$NoBuild)
$ErrorActionPreference = "Stop"
$Repo = $PSScriptRoot
Set-Location $Repo

# the workspace version (the first `version = "…"` after [workspace.package])
$toml = Get-Content (Join-Path $Repo "Cargo.toml") -Raw
if ($toml -notmatch '(?ms)^\[workspace\.package\].*?^version\s*=\s*"([^"]+)"') { throw "no workspace version in Cargo.toml" }
$Version = $Matches[1]
$Name = "effectcraft-helper-ofx-$Version-windows-x64"

if (-not $NoBuild) {
    & cargo build --release -p effectcraft-helper-ofx
    if ($LASTEXITCODE -ne 0) { throw "cargo build failed" }
}
$Exe = Join-Path $Repo "target\release\effectcraft-helper-ofx.exe"
if (-not (Test-Path $Exe)) { throw "$Exe is missing (build first)" }

$Dist = Join-Path $Repo "dist"
$Stage = Join-Path $Dist $Name
if (Test-Path $Stage) { Remove-Item -Recurse -Force $Stage }
New-Item -ItemType Directory -Force (Join-Path $Stage "licenses") | Out-Null
Copy-Item $Exe $Stage
foreach ($f in "README.md", "NOTICE", "LICENSE-MIT", "LICENSE-APACHE", "LICENSE-OpenFX.txt") {
    Copy-Item (Join-Path $Repo $f) $Stage
}
Copy-Item (Join-Path $Repo "licenses\*") (Join-Path $Stage "licenses")

$Zip = Join-Path $Dist "$Name.zip"
if (Test-Path $Zip) { Remove-Item -Force $Zip }
Compress-Archive -Path (Join-Path $Stage "*") -DestinationPath $Zip
Remove-Item -Recurse -Force $Stage

# `sha256sum -c` format: "<hash>  <file name>"
$Hash = (Get-FileHash -Algorithm SHA256 $Zip).Hash.ToLowerInvariant()
Set-Content -NoNewline -Encoding ascii -Path "$Zip.sha256" -Value "$Hash  $Name.zip`n"
Write-Host "$Zip"
Write-Host "SHA-256 $Hash"
