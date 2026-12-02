<#
.SYNOPSIS
    Build the Windows ibis installer.
.DESCRIPTION
    Compiles scripts/installer/ibis.iss with Inno Setup using an already-built
    ibis executable and staged Windows runtime.
#>
[CmdletBinding()]
param(
    [string]$Version,
    [Parameter(Mandatory = $true)]
    [string]$BuildDir,
    [string]$OutputSuffix = ''
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

$RepoRoot = Split-Path -Parent (Split-Path -Parent $PSScriptRoot)
$InstallerScript = Join-Path $RepoRoot 'scripts\installer\ibis.iss'
$ResolvedBuildDir = if ([System.IO.Path]::IsPathRooted($BuildDir)) {
    [System.IO.Path]::GetFullPath($BuildDir)
} else {
    [System.IO.Path]::GetFullPath((Join-Path $RepoRoot $BuildDir))
}

if (-not $Version) {
    $versionLine = Get-Content (Join-Path $RepoRoot 'Cargo.toml') | Where-Object { $_ -match '^\s*version\s*=\s*"([^"]+)"' } | Select-Object -First 1
    if (-not $versionLine) { throw 'Could not find package version in Cargo.toml.' }
    $Version = [regex]::Match($versionLine, '^\s*version\s*=\s*"([^"]+)"').Groups[1].Value
}

function Find-InnoCompiler {
    $cmd = Get-Command 'ISCC.exe' -ErrorAction SilentlyContinue
    if ($cmd) { return $cmd.Source }
    $candidates = @()
    if ($env:LOCALAPPDATA) { $candidates += Join-Path $env:LOCALAPPDATA 'Programs\Inno Setup 6\ISCC.exe' }
    if (${env:ProgramFiles(x86)}) { $candidates += Join-Path ${env:ProgramFiles(x86)} 'Inno Setup 6\ISCC.exe' }
    if ($env:ProgramFiles) { $candidates += Join-Path $env:ProgramFiles 'Inno Setup 6\ISCC.exe' }
    foreach ($path in $candidates) {
        if ($path -and (Test-Path -LiteralPath $path)) { return $path }
    }
    throw 'Inno Setup compiler not found. Install Inno Setup 6.3 or newer, then re-run this script.'
}

$manifestPath = Join-Path $ResolvedBuildDir 'runtime-manifest.json'
foreach ($required in @(
    (Join-Path $ResolvedBuildDir 'ibis.exe'),
    (Join-Path $ResolvedBuildDir 'libmpv-2.dll'),
    (Join-Path $ResolvedBuildDir 'prerequisites\vc_redist.x64.exe'),
    $manifestPath,
    $InstallerScript
)) {
    if (-not (Test-Path -LiteralPath $required)) {
        throw "Required file missing: $required (run stage-windows-runtime.ps1 first)"
    }
}

$runtime = Get-Content -LiteralPath $manifestPath -Raw | ConvertFrom-Json
if ($runtime.vcRuntimeVersion -notmatch '^\d+\.\d+\.\d+\.\d+$') {
    throw 'Invalid vcRuntimeVersion in runtime-manifest.json.'
}

$iscc = Find-InnoCompiler
$outputBaseFilename = "ibis-$Version$OutputSuffix-Setup"
& $iscc `
    /Qp `
    "/DAppVersion=$Version" `
    "/DVcRuntimeVersion=$($runtime.vcRuntimeVersion)" `
    "/DAppSourceDir=$ResolvedBuildDir" `
    "/DAppOutputDir=$ResolvedBuildDir" `
    "/DAppOutputBaseFilename=$outputBaseFilename" `
    $InstallerScript
if ($LASTEXITCODE -ne 0) { throw "Inno Setup failed with exit code $LASTEXITCODE." }

Write-Host "Installer built: $(Join-Path $ResolvedBuildDir "$outputBaseFilename.exe")"
