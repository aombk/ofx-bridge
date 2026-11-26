# Builds this repository's own test plug-in (apps/effectcraft-helper-ofx/tests/plugins/
# ec_worker_test.cpp) into <Out>\EcWorkerTest.ofx.bundle, next to FilmCraft's test plug-ins.
#
#   tools\build-test-plugin.ps1 [-Out <dir>] [-OfxInclude <OpenFX SDK include folder>]
#
# Out: OFX_BRIDGE_TEST_PLUGINS, else ..\test-plugins next to this repository (where the tests
# look). OfxInclude: OFX_SDK_INCLUDE, else ..\third_party\openfx\include. Needs the MSVC x64 C++
# tools (found with vswhere when cl.exe isn't on PATH).
param([string]$Out = "", [string]$OfxInclude = "")
$ErrorActionPreference = "Stop"
$Repo = Split-Path -Parent $PSScriptRoot
if (-not $Out) { $Out = if ($env:OFX_BRIDGE_TEST_PLUGINS) { $env:OFX_BRIDGE_TEST_PLUGINS } else { Join-Path (Split-Path -Parent $Repo) "test-plugins" } }
if (-not $OfxInclude) { $OfxInclude = if ($env:OFX_SDK_INCLUDE) { $env:OFX_SDK_INCLUDE } else { Join-Path (Split-Path -Parent $Repo) "third_party\openfx\include" } }
if (-not (Test-Path (Join-Path $OfxInclude "ofxCore.h"))) { throw "no ofxCore.h in $OfxInclude (pass -OfxInclude)" }

if (-not (Get-Command cl.exe -ErrorAction SilentlyContinue)) {
    $vswhere = Join-Path ${env:ProgramFiles(x86)} "Microsoft Visual Studio\Installer\vswhere.exe"
    $vs = & $vswhere -latest -products * -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath
    if (-not $vs) { throw "no Visual Studio with the x64 C++ tools" }
    $vcvars = Join-Path $vs "VC\Auxiliary\Build\vcvars64.bat"
    foreach ($line in (cmd /c "`"$vcvars`" >nul 2>&1 && set")) {
        if ($line -match '^([^=]+)=(.*)$') { Set-Item -Path "env:$($Matches[1])" -Value $Matches[2] }
    }
}

$name = "EcWorkerTest"
$src = Join-Path $Repo "apps\effectcraft-helper-ofx\tests\plugins\ec_worker_test.cpp"
$build = Join-Path ([System.IO.Path]::GetTempPath()) "ofx-bridge-test-plugin"
New-Item -ItemType Directory -Force $build | Out-Null
$bin = Join-Path $Out "$name.ofx.bundle\Contents\Win64"
New-Item -ItemType Directory -Force $bin | Out-Null
& cl.exe /nologo /LD /O2 /MD /EHsc /std:c++17 /W3 /utf-8 /D_CRT_SECURE_NO_WARNINGS "/I$OfxInclude" $src "/Fo$build\$name.obj" "/Fe$bin\$name.ofx" /link "/IMPLIB:$build\$name.lib" | Out-Host
if ($LASTEXITCODE -ne 0) { throw "cl failed" }
Write-Host "built $bin\$name.ofx"
