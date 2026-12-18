#requires -Version 7.2
[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$Program,
    [Parameter(Mandatory)][string]$Tools,
    [Parameter(Mandatory)][string]$FFmpegLicense,
    [Parameter(Mandatory)][string]$Output,
    [ValidatePattern('^\d+\.\d+\.\d+$')][string]$Version = '0.3.2'
)
$ErrorActionPreference = 'Stop'

function Test-PortableWindowsBinary([string]$File) {
    $pe = [System.Reflection.PortableExecutable.PEReader]::new([IO.File]::OpenRead($File))
    try {
        if ($pe.PEHeaders.CoffHeader.Machine -ne 'Amd64') { throw "$File is not x64." }
        $imports = $pe.PEHeaders.PEHeader.ImportTableDirectory
        if (!$imports.Size) { return }
        $table = $pe.GetSectionData($imports.RelativeVirtualAddress).GetReader()
        for ($offset = 12; $offset + 4 -le $imports.Size; $offset += 20) {
            $table.Offset = $offset
            $nameRva = $table.ReadInt32()
            if (!$nameRva) { break }
            $name = $pe.GetSectionData($nameRva).GetReader()
            $dll = $name.ReadUTF8([Math]::Min(64, $name.Length)).Split([char]0)[0]
            if ($dll -match '^(vcruntime|msvcp|msvcr|concrt|vcomp)\d.*\.dll$' -and
                !(Test-Path -LiteralPath (Join-Path (Split-Path $File) $dll) -PathType Leaf)) {
                throw "$File requires $dll. Use a static runtime or bundle the matching runtime."
            }
        }
    } finally { $pe.Dispose() }
}

$arch = [System.Runtime.InteropServices.RuntimeInformation]::ProcessArchitecture.ToString().ToLowerInvariant()
if ($IsMacOS -and $arch -eq 'arm64') {
    $key = 'macos-arm64'
    $suffix = ''
} elseif ($IsWindows -and $arch -eq 'x64') {
    $key = 'x64'
    $suffix = '.exe'
} else {
    throw 'This local package targets Windows x64 or macOS arm64.'
}
$exe = (Get-Item -LiteralPath $Program).FullName
$help = & $exe serve --help
if ($LASTEXITCODE -or !($help -match '--transport')) { throw 'Build gridthumb with the HTTP service first.' }
$folder = (New-Item -ItemType Directory -Path $Output -Force).FullName
$zip = Join-Path $folder "gridthumb-$Version-$key.zip"
$manifest = Join-Path $folder 'addons.json'
if ((Test-Path -LiteralPath $zip) -or (Test-Path -LiteralPath $manifest)) { throw 'Choose an unused output folder.' }
$stage = New-Item -ItemType Directory -Path (Join-Path $folder 'stage')
$bin = New-Item -ItemType Directory -Path (Join-Path $stage 'fallback')
Copy-Item -LiteralPath $exe -Destination (Join-Path $stage "gridthumb$suffix")
if ($IsWindows) { Test-PortableWindowsBinary (Join-Path $stage 'gridthumb.exe') }
Copy-Item -LiteralPath "$PSScriptRoot/../LICENSE" -Destination $stage
Copy-Item -LiteralPath $FFmpegLicense -Destination (Join-Path $bin 'LICENSE')
foreach ($name in 'ffmpeg','ffprobe') {
    $path = Join-Path $bin "$name$suffix"
    Copy-Item -LiteralPath (Join-Path $Tools "$name$suffix") -Destination $path
}
if ($IsWindows) {
    Get-ChildItem -LiteralPath $Tools -Filter '*.dll' -File | Copy-Item -Destination $bin
    Get-ChildItem -LiteralPath $bin -File | Where-Object Extension -In '.exe','.dll' |
        ForEach-Object { Test-PortableWindowsBinary $_.FullName }
}
$oldPath = $env:PATH
try {
    $env:PATH = if ($IsWindows) { "$env:SystemRoot\System32" } else { '/usr/bin:/bin' }
    foreach ($file in (Join-Path $stage "gridthumb$suffix"), (Join-Path $bin "ffmpeg$suffix"), (Join-Path $bin "ffprobe$suffix")) {
        if ($IsMacOS) {
            & /usr/bin/lipo $file -verify_arch arm64
            if ($LASTEXITCODE) { throw 'An executable lacks the arm64 slice.' }
            $deps = & /usr/bin/otool -L $file | Select-Object -Skip 1
            if ($LASTEXITCODE -or ($deps -match '^\s+(?!\s|/usr/lib/|/System/Library/)')) { throw 'Use standalone FFmpeg tools for this package.' }
        }
        $flag = if ($file -like "*gridthumb$suffix") { '--version' } else { '-version' }
        $versionInfo = & $file $flag
        if ($LASTEXITCODE) { throw "Cannot run $file in the staged package." }
        $versionInfo | Select-Object -First 1 | Out-Host
    }
} finally { $env:PATH = $oldPath }
if ($IsMacOS) {
    & /usr/bin/ditto -c -k --norsrc $stage.FullName $zip
    if ($LASTEXITCODE) { throw 'ditto failed.' }
} else {
    [IO.Compression.ZipFile]::CreateFromDirectory($stage.FullName, $zip, [IO.Compression.CompressionLevel]::Fastest, $false)
}
$ref = @{
    url = if ($IsMacOS) {
        'file://' + (($zip.Split('/') | ForEach-Object { [uri]::EscapeDataString($_) }) -join '/')
    } else { $zip }
    size = (Get-Item -LiteralPath $zip).Length
    sha256 = (Get-FileHash -LiteralPath $zip -Algorithm SHA256).Hash.ToLowerInvariant()
}
$addon = @{
    id = 'gridthumb'
    name = 'Gridthumb'
    by = 'community'
    source = 'https://github.com/punxch/vimg'
    version = $Version
    license = 'MIT (Gridthumb), see fallback/LICENSE for FFmpeg'
    experimental = $true
    summary = 'Show a video contact sheet in the preview pane. Enable Gridthumb in preview settings.'
    files = @{ $key = $ref }
}
@{addons = @($addon)} | ConvertTo-Json -Depth 6 | Set-Content -LiteralPath $manifest -Encoding utf8
Get-Content -LiteralPath $manifest
