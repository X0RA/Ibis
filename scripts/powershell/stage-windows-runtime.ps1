<#
.SYNOPSIS
Stage the complete Windows runtime beside an existing ibis.exe.
.DESCRIPTION
Uses pinned downloads, collects native DLL dependencies recursively, and writes
runtime-manifest.json with the bundled VC++ runtime version. Use a fresh
directory for release builds.
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)][string]$BuildDir,
    [string]$VcpkgRoot = $env:VCPKG_ROOT,
    [string]$MpvDir = $env:MPV_DEV_DIR
)
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest
$repo = Split-Path -Parent (Split-Path -Parent $PSScriptRoot)
$outputDir = [IO.Path]::GetFullPath($BuildDir).TrimEnd('\', '/')
if (-not (Test-Path -LiteralPath "$outputDir/ibis.exe")) { throw 'BuildDir must contain ibis.exe.' }
$systemDlls = @(Get-Content -LiteralPath "$PSScriptRoot/windows-system-dlls.txt" | Where-Object { $_ -and -not $_.StartsWith('#') })
if (-not $VcpkgRoot) { $VcpkgRoot = $env:VCPKG_INSTALLATION_ROOT }
if (-not $VcpkgRoot) { throw 'Set VCPKG_ROOT.' }
if (-not $MpvDir) { $MpvDir = Join-Path $repo 'deps' }
$installed = Join-Path $VcpkgRoot 'installed/x64-windows'
$cache = Join-Path $repo 'deps/downloads'
New-Item -ItemType Directory -Force $cache | Out-Null
$downloads = Get-Content -LiteralPath "$PSScriptRoot/windows-runtime-lock.json" -Raw | ConvertFrom-Json
foreach ($item in $downloads.PSObject.Properties) {
    $file = Join-Path $cache $item.Value.file
    if (-not (Test-Path -LiteralPath $file)) {
        & curl.exe --fail --location --retry 3 --silent --show-error $item.Value.url --output $file
        if ($LASTEXITCODE -ne 0) { throw "Download failed: $($item.Name)" }
    }
    if ((Get-FileHash -LiteralPath $file -Algorithm SHA256).Hash -ne $item.Value.sha256) {
        throw "Checksum mismatch: $file. Remove it and retry; do not package it."
    }
}
$redist = Join-Path $cache $downloads.vcredist.file
$signature = Get-AuthenticodeSignature -LiteralPath $redist
if ($signature.Status -ne 'Valid' -or $signature.SignerCertificate.Subject -notmatch 'O=Microsoft Corporation') {
    throw 'VC++ redistributable must have a valid Microsoft signature.'
}

function Copy-RuntimeContents([string]$Source, [string]$Destination, [string]$Filter = '*') {
    $items = @(Get-ChildItem -LiteralPath $Source -Filter $Filter)
    if (-not $items.Count) { throw "No runtime files found in $Source ($Filter)." }
    foreach ($item in $items) {
        Copy-Item -LiteralPath $item.FullName -Destination $Destination -Recurse -Force
    }
}

$extract = Join-Path $cache ([guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Force $extract | Out-Null
try {
    $destination = Join-Path $extract 'payload'
    New-Item -ItemType Directory $destination | Out-Null
    Copy-Item -LiteralPath "$outputDir/ibis.exe" -Destination "$destination/ibis.exe"
    Expand-Archive -LiteralPath (Join-Path $cache $downloads.exiftool.file) -DestinationPath "$extract/exiftool"
    Expand-Archive -LiteralPath (Join-Path $cache $downloads.ffmpeg.file) -DestinationPath "$extract/ffmpeg"
    Expand-Archive -LiteralPath (Join-Path $cache $downloads.vulkan.file) -DestinationPath "$extract/vulkan"
    $exif = @(Get-ChildItem -LiteralPath "$extract/exiftool" -Recurse -Filter 'exiftool(-k).exe')
    $ffmpeg = @(Get-ChildItem -LiteralPath "$extract/ffmpeg" -Recurse -Filter ffmpeg.exe)
    if ($exif.Count -ne 1 -or $ffmpeg.Count -ne 1) { throw 'Unexpected tool archive layout.' }
    foreach ($dir in @('tools/exiftool', 'tools/ffmpeg', 'plugins/libheif', 'licenses/ffmpeg', 'licenses/vulkan', 'licenses/vcpkg', 'licenses/mpv', 'prerequisites')) {
        New-Item -ItemType Directory -Force (Join-Path $destination $dir) | Out-Null
    }
    Copy-RuntimeContents $exif[0].DirectoryName "$destination/tools/exiftool"
    Move-Item -LiteralPath "$destination/tools/exiftool/exiftool(-k).exe" -Destination "$destination/tools/exiftool/exiftool.exe" -Force
    Copy-Item -LiteralPath $ffmpeg[0].FullName -Destination "$destination/tools/ffmpeg/ffmpeg.exe" -Force
    $ffroot = Split-Path -Parent $ffmpeg[0].DirectoryName
    Copy-Item -LiteralPath "$ffroot/LICENSE" -Destination "$destination/licenses/ffmpeg/" -Force
    Copy-Item -LiteralPath "$ffroot/README.txt" -Destination "$destination/licenses/ffmpeg/" -Force
    Copy-Item -LiteralPath "$MpvDir/libmpv-2.dll" -Destination "$destination/" -Force
    $vulkan = Join-Path "$extract/vulkan" "VulkanRT-X64-$($downloads.vulkan.version)-Components"
    Copy-Item -LiteralPath "$vulkan/x64/vulkan-1.dll" -Destination "$destination/" -Force
    Copy-Item -LiteralPath "$vulkan/VulkanRT-License.txt" -Destination "$destination/licenses/vulkan/" -Force
    Copy-RuntimeContents "$installed/plugins/libheif" "$destination/plugins/libheif/" '*.dll'
    Copy-RuntimeContents "$installed/share" "$destination/licenses/vcpkg/"
    Copy-RuntimeContents "$MpvDir/licenses" "$destination/licenses/mpv/"
    Copy-Item -LiteralPath $redist -Destination "$destination/prerequisites/vc_redist.x64.exe" -Force
    Copy-Item -LiteralPath "$repo/ui/assets/appicon.ico" -Destination "$destination/" -Force
    Copy-Item -LiteralPath "$repo/scripts/installer/windows-readme.txt" -Destination "$destination/README.txt" -Force
    Copy-Item -LiteralPath "$PSScriptRoot/windows-runtime-lock.json" -Destination "$destination/licenses/runtime-downloads.json" -Force

    # Follow imports for every shipped binary, including plugins and ExifTool's Perl.
    $vswhere = "${env:ProgramFiles(x86)}/Microsoft Visual Studio/Installer/vswhere.exe"
    $vs = & $vswhere -latest -products '*' -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath
    $dumpbin = Get-ChildItem -Path ([WildcardPattern]::Escape($vs) + '/VC/Tools/MSVC/*/bin/Hostx64/x64/dumpbin.exe') | Sort-Object FullName -Descending | Select-Object -First 1
    if (-not $dumpbin) { throw 'MSVC dumpbin.exe is required to audit runtime dependencies.' }
    $queue = [Collections.Generic.Queue[string]]::new()
    foreach ($file in @(Get-Item -LiteralPath "$destination/ibis.exe") + @(Get-ChildItem -LiteralPath $destination -File -Filter '*.dll') + @(Get-ChildItem -LiteralPath "$destination/tools", "$destination/plugins" -Recurse -File | Where-Object Extension -In '.dll', '.exe')) {
        $queue.Enqueue($file.FullName)
    }
    $visited = @{}
    while ($queue.Count) {
        $binary = $queue.Dequeue()
        if ($visited.ContainsKey($binary)) { continue }
        $visited[$binary] = $true
        $imports = & $dumpbin.FullName /nologo /dependents $binary
        if ($LASTEXITCODE -ne 0) { throw "Cannot inspect $binary" }
        foreach ($line in $imports) {
            if ($line -notmatch '^\s+([\w.+-]+\.dll)\s*$') { continue }
            $name = $matches[1]
            if ($name -match '^(vcruntime|msvcp|concrt)\d+.*d\.dll$') { throw "Debug CRT dependency in $binary" }
            if ($name -match '^(api-ms-|ext-ms-)' -or $name -match '^(vcruntime140(_1|_threads)?|msvcp140(_1|_2|_atomic_wait|_codecvt_ids)?|concrt140)\.dll$') { continue }
            $local = Join-Path (Split-Path -Parent $binary) $name
            $processDir = $destination
            if ($binary.StartsWith("$destination\tools\exiftool\", [StringComparison]::OrdinalIgnoreCase)) {
                $processDir = "$destination/tools/exiftool/exiftool_files"
            } elseif ($binary.StartsWith("$destination\tools\ffmpeg\", [StringComparison]::OrdinalIgnoreCase)) {
                $processDir = "$destination/tools/ffmpeg"
            }
            $rootDll = Join-Path $processDir $name
            if (Test-Path -LiteralPath $local) { $queue.Enqueue($local); continue }
            $perlDll = Join-Path "$destination/tools/exiftool/exiftool_files" $name
            if ($binary.StartsWith("$destination\tools\exiftool\", [StringComparison]::OrdinalIgnoreCase) -and (Test-Path -LiteralPath $perlDll)) {
                $queue.Enqueue($perlDll); continue
            }
            if (Test-Path -LiteralPath $rootDll) { $queue.Enqueue($rootDll); continue }
            $source = Join-Path "$installed/bin" $name
            if (-not (Test-Path -LiteralPath $source)) { $source = Join-Path $MpvDir $name }
            if (Test-Path -LiteralPath $source) {
                Copy-Item -LiteralPath $source -Destination $rootDll -Force
                $queue.Enqueue($rootDll)
            } elseif ($name -notin $systemDlls) {
                throw "Unresolved dependency $name required by $binary"
            }
        }
    }

    $runtimeVersion = (Get-Item -LiteralPath $redist).VersionInfo
    $version = '{0}.{1}.{2}.{3}' -f $runtimeVersion.ProductMajorPart, $runtimeVersion.ProductMinorPart, $runtimeVersion.ProductBuildPart, $runtimeVersion.ProductPrivatePart
    $compilerRuntime = Get-ChildItem -Path ([WildcardPattern]::Escape($vs) + '/VC/Redist/MSVC/*/x64/Microsoft.VC*.CRT/vcruntime140.dll') | Sort-Object FullName -Descending | Select-Object -First 1
    if (-not $compilerRuntime) { throw 'Cannot determine the compiler VC++ runtime requirement.' }
    $crt = $compilerRuntime.VersionInfo
    $minimum = [version]('{0}.{1}.{2}.{3}' -f $crt.FileMajorPart, $crt.FileMinorPart, $crt.FileBuildPart, $crt.FilePrivatePart)
    if ([version]$version -lt $minimum) { throw "Update the pinned VC++ redistributable: compiler requires $minimum, bundle has $version." }

    [ordered]@{ vcRuntimeVersion = $version } | ConvertTo-Json | Set-Content -LiteralPath "$destination/runtime-manifest.json" -Encoding UTF8

    # Refresh only Ibis-owned subdirectories so Cargo outputs in BuildDir stay intact.
    foreach ($dir in @('tools', 'plugins', 'licenses', 'prerequisites')) {
        $existing = Join-Path $outputDir $dir
        if (Test-Path -LiteralPath $existing) { Remove-Item -LiteralPath $existing -Recurse -Force }
    }
    Copy-RuntimeContents $destination $outputDir
} finally {
    if (Test-Path -LiteralPath $extract) { Remove-Item -LiteralPath $extract -Recurse -Force }
}
Write-Host "Staged Windows runtime in $outputDir (VC++ $version)"
