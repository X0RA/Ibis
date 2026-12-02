<# .SYNOPSIS
Exercise a staged bundle without developer tools on PATH, from an unrelated cwd.
This complements (and does not replace) testing the installer on clean Windows.
#>
[CmdletBinding()]
param([Parameter(Mandatory = $true)][string]$BuildDir)
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest
$root = [IO.Path]::GetFullPath($BuildDir)
$repo = Split-Path -Parent (Split-Path -Parent $PSScriptRoot)
$work = Join-Path $repo ('target/runtime-smoke-' + [guid]::NewGuid().ToString('N') + '/media with spaces ' + [char]0x00e9)
New-Item -ItemType Directory -Force $work | Out-Null
Copy-Item "$repo/test_images/common/sample.jpg" "$work/photo.jpg"
Copy-Item "$repo/test_images/video/sample.mp4" "$work/video.mp4"
$oldPath = $env:PATH
$oldPlugins = $env:LIBHEIF_PLUGIN_PATH
function Invoke-Binary([string]$File, [string]$Arguments, [string]$InputText = '') {
    $start = New-Object Diagnostics.ProcessStartInfo
    $start.FileName = $File
    $start.Arguments = $Arguments
    $start.WorkingDirectory = $work
    $start.UseShellExecute = $false
    $start.CreateNoWindow = $true
    $start.RedirectStandardOutput = $true
    $start.RedirectStandardError = $true
    $start.RedirectStandardInput = $true
    $process = [Diagnostics.Process]::Start($start)
    $stdout = $process.StandardOutput.ReadToEndAsync()
    $stderr = $process.StandardError.ReadToEndAsync()
    $bytes = [Text.Encoding]::UTF8.GetBytes($InputText)
    $process.StandardInput.BaseStream.Write($bytes, 0, $bytes.Length)
    $process.StandardInput.Close()
    $process.WaitForExit()
    if ($process.ExitCode -ne 0) { throw "$File failed ($($process.ExitCode)): $($stderr.Result)" }
    return $stdout.Result.Trim()
}
try {
    $env:PATH = "$env:SystemRoot/System32;$env:SystemRoot"
    $env:LIBHEIF_PLUGIN_PATH = "$work/nonexistent-plugins"
    Push-Location $work
    try {
        $version = Invoke-Binary "$root/ibis.exe" '--version'
        if ($version -notmatch '^ibis ') { throw 'Ibis cannot start.' }
        $scan = Invoke-Binary "$root/ibis.exe" "--list `"$work`""
        if (@($scan -split "`n").Count -ne 2) { throw 'Bundled ExifTool scan failed.' }
        Invoke-Binary "$root/tools/exiftool/exiftool.exe" '-charset filename=UTF8 -@ -' "-overwrite_original`n-XMP-xmp:Rating=4`n$work/photo.jpg`n" | Out-Null
        $rating = Invoke-Binary "$root/tools/exiftool/exiftool.exe" '-charset filename=UTF8 -@ -' "-s3`n-XMP-xmp:Rating`n$work/photo.jpg`n"
        if ($rating -ne '4') { throw 'Bundled ExifTool readback failed.' }
        Invoke-Binary "$root/tools/ffmpeg/ffmpeg.exe" "-v error -i `"$work/video.mp4`" -frames:v 1 `"$work/frame.png`"" | Out-Null
        if (-not (Test-Path "$work/frame.png")) { throw 'Bundled FFmpeg decode failed.' }
    } finally { Pop-Location }
} finally {
    $env:PATH = $oldPath
    $env:LIBHEIF_PLUGIN_PATH = $oldPlugins
}
Write-Host "Windows runtime smoke checks passed. Results: $work"
