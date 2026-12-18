# Builds music-rust-windows-x64-setup.exe with Inno Setup (ISCC.exe).
# Requires a built music-rust.exe and Inno Setup 6.3+ / 7 installed (or -Iscc).
# ASCII only: keep this file readable by Windows PowerShell 5.1.

param(
    [string]$Exe = "target\release\music-rust.exe",
    [string]$Version = "",
    [string]$OutDir = "target\installer",
    [string]$Iscc = "",
    [string]$VcDllDir = ""
)

$ErrorActionPreference = "Stop"
$root = (Resolve-Path (Join-Path $PSScriptRoot "..\..")).Path

if (-not [IO.Path]::IsPathRooted($Exe)) { $Exe = Join-Path $root $Exe }
if (-not (Test-Path -LiteralPath $Exe)) { throw "Built exe not found: $Exe" }

if (-not $Version) {
    $m = Select-String -Path (Join-Path $root "Cargo.toml") -Pattern '^version\s*=\s*"([^"]+)"' | Select-Object -First 1
    if (-not $m) { throw "Cannot read version from Cargo.toml" }
    $Version = $m.Matches[0].Groups[1].Value
}
$parts = @($Version -split '[.-]' | Select-Object -First 3)
while ($parts.Count -lt 4) { $parts += "0" }
$quad = $parts -join "."

if ([IO.Path]::IsPathRooted($OutDir)) { $out = $OutDir } else { $out = Join-Path $root $OutDir }
$stage = Join-Path $out "stage"
if (Test-Path -LiteralPath $stage) { Remove-Item -LiteralPath $stage -Recurse -Force }
New-Item -ItemType Directory -Path $stage -Force | Out-Null

function Expand-ZlibToFile([string]$Src, [string]$Dst) {
    $data = [IO.File]::ReadAllBytes($Src)
    if ($data.Length -lt 6 -or $data[0] -ne 0x78) { throw "Not a zlib file: $Src" }
    $ms = New-Object IO.MemoryStream(,$data)
    $ms.Position = 2
    $ds = New-Object IO.Compression.DeflateStream($ms, [IO.Compression.CompressionMode]::Decompress)
    try {
        $out = [IO.File]::Create($Dst)
        try { $ds.CopyTo($out) } finally { $out.Dispose() }
    } finally {
        $ds.Dispose()
        $ms.Dispose()
    }
    $len = (Get-Item -LiteralPath $Dst).Length
    if ($len -lt 1000000) { throw "Unpacked tool is too small: $Dst ($len)" }
}

Copy-Item -LiteralPath $Exe -Destination (Join-Path $stage "music-rust.exe")
Copy-Item -LiteralPath (Join-Path $root "LICENSE") -Destination (Join-Path $stage "LICENSE")
Copy-Item -LiteralPath (Join-Path $root "NOTICE") -Destination (Join-Path $stage "NOTICE")
Copy-Item -LiteralPath (Join-Path $root "assets\tools\README.md") -Destination (Join-Path $stage "TOOLS.txt")

# YouTube Music tools are installed only with the YouTube component.
$toolsStage = Join-Path $stage "tools"
New-Item -ItemType Directory -Path $toolsStage -Force | Out-Null
Expand-ZlibToFile (Join-Path $root "assets\tools\yt-dlp.exe.zlib") (Join-Path $toolsStage "yt-dlp.exe")
Expand-ZlibToFile (Join-Path $root "assets\tools\ffmpeg.exe.zlib") (Join-Path $toolsStage "ffmpeg.exe")

# VC++ runtime next to the exe (same app-local approach as the portable zip).
if (-not $VcDllDir) {
    $vswhere = "${env:ProgramFiles(x86)}\Microsoft Visual Studio\Installer\vswhere.exe"
    if (Test-Path -LiteralPath $vswhere) {
        $vs = & $vswhere -latest -products * -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath 2>$null
        if ($vs) {
            $redist = Get-ChildItem (Join-Path $vs "VC\Redist\MSVC\*\x64\Microsoft.VC*.CRT") -Directory -ErrorAction SilentlyContinue |
                Sort-Object FullName -Descending | Select-Object -First 1
            if ($redist) { $VcDllDir = $redist.FullName }
        }
    }
    if (-not $VcDllDir) { $VcDllDir = Join-Path $env:SystemRoot "System32" }
}
$dlls = @(
    "vcruntime140.dll", "vcruntime140_1.dll", "vcruntime140_threads.dll",
    "msvcp140.dll", "msvcp140_1.dll", "msvcp140_2.dll",
    "msvcp140_atomic_wait.dll", "msvcp140_codecvt_ids.dll", "concrt140.dll"
)
$copied = 0
foreach ($dll in $dlls) {
    $src = Join-Path $VcDllDir $dll
    if (Test-Path -LiteralPath $src) {
        Copy-Item -LiteralPath $src -Destination (Join-Path $stage $dll)
        $copied++
    }
}
if ($copied -eq 0) { throw "VC runtime DLLs not found in $VcDllDir" }
if (-not (Test-Path -LiteralPath (Join-Path $stage "vcruntime140.dll"))) {
    throw "vcruntime140.dll not found in $VcDllDir"
}

if (-not $Iscc) {
    $candidates = @(
        (Join-Path $env:TEMP "opencode\inno-setup\tool\ISCC.exe"),
        "${env:ProgramFiles(x86)}\Inno Setup 7\ISCC.exe",
        "${env:ProgramFiles(x86)}\Inno Setup 6\ISCC.exe",
        "${env:ProgramFiles}\Inno Setup 7\ISCC.exe",
        "${env:ProgramFiles}\Inno Setup 6\ISCC.exe"
    )
    $Iscc = $candidates | Where-Object { $_ -and (Test-Path -LiteralPath $_) } | Select-Object -First 1
}
if (-not $Iscc) { throw "ISCC.exe not found. Install Inno Setup or pass -Iscc." }

$env:MUSIC_RUST_STAGE = $stage
$env:MUSIC_RUST_OUT = $out
$env:MUSIC_RUST_VERSION = $Version
$env:MUSIC_RUST_VERSION_QUAD = $quad
& $Iscc (Join-Path $PSScriptRoot "music-rust.iss")
if ($LASTEXITCODE -ne 0) { throw "ISCC failed with exit code $LASTEXITCODE" }

$setup = Join-Path $out "music-rust-windows-x64-setup.exe"
if (-not (Test-Path -LiteralPath $setup)) { throw "Installer was not created: $setup" }
Write-Host ("Installer: {0} ({1:N1} MB)" -f $setup, ((Get-Item -LiteralPath $setup).Length / 1MB))
