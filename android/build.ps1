# Builds an Android APK without Gradle: cargo builds libmusic_rust_android.so,
# aapt2 packages manifest + resources + .so, zipalign and apksigner sign the APK.
#   .\build.ps1                       x86_64 (emulator)
#   .\build.ps1 -Abi arm64-v8a        real phone
#   .\build.ps1 -Abi arm64-v8a -Install
param(
    [ValidateSet('x86_64', 'arm64-v8a')] [string] $Abi = 'x86_64',
    [switch] $Install,
    [switch] $DebugBuild,
    [switch] $Fast
)
# Do not use Stop: PowerShell 5.1 treats any cargo stderr output as an error.
# External programs are checked via $LASTEXITCODE, cmdlets use -ErrorAction Stop.
$ErrorActionPreference = 'Continue'
$PSDefaultParameterValues['*:ErrorAction'] = 'Stop'

if (-not $env:ANDROID_HOME) {
    $env:ANDROID_HOME = @('D:\Program_\Android\sdk', [Environment]::GetEnvironmentVariable('ANDROID_HOME', 'User')) | Where-Object { $_ -and (Test-Path $_) } | Select-Object -First 1
}
$sdk = $env:ANDROID_HOME
if (-not $sdk) { throw 'ANDROID_HOME not set' }
if (-not $env:JAVA_HOME) {
    $env:JAVA_HOME = @('C:\Users\zxcPap14\jdk21\jdk-21.0.13+9', [Environment]::GetEnvironmentVariable('JAVA_HOME', 'User')) | Where-Object { $_ -and (Test-Path $_) } | Select-Object -First 1
}
if (-not $env:RUSTUP_HOME) { $env:RUSTUP_HOME = 'D:\ai test\rustup' }
if (-not $env:CARGO_HOME) { $env:CARGO_HOME = 'D:\ai test\cargo' }
$cargo = Join-Path $env:CARGO_HOME 'bin\cargo.exe'
if (-not (Test-Path $cargo)) { $cargo = 'cargo' }

$ndk = Get-ChildItem "$sdk\ndk" -Directory | Sort-Object { [version]$_.Name } | Select-Object -Last 1 -ExpandProperty FullName
if (-not $ndk) { throw 'Android NDK not found in ANDROID_HOME\ndk' }
$bt = Get-ChildItem "$sdk\build-tools" -Directory | Sort-Object { [version]$_.Name } | Select-Object -Last 1 -ExpandProperty FullName
$platform = Get-ChildItem "$sdk\platforms" -Directory | Sort-Object { [int]($_.Name -replace 'android-', '') } | Select-Object -Last 1 -ExpandProperty FullName

$triple = @{ 'x86_64' = 'x86_64-linux-android'; 'arm64-v8a' = 'aarch64-linux-android' }[$Abi]
$api = 26
$llvm = "$ndk\toolchains\llvm\prebuilt\windows-x86_64"
$clang = "$llvm\bin\$triple$api-clang.cmd"
$key = $triple.Replace('-', '_')
Set-Item "env:CC_$key" $clang
Set-Item "env:CXX_$key" "$llvm\bin\$triple$api-clang++.cmd"
Set-Item "env:AR_$key" "$llvm\bin\llvm-ar.exe"
Set-Item "env:CARGO_TARGET_$($key.ToUpper())_LINKER" $clang
$env:ANDROID_NDK_ROOT = $ndk
$env:ANDROID_NDK = $ndk
$env:ANDROID_NDK_HOME = $ndk
# skia-bindings cannot download prebuilt binaries if the target dir has non-ASCII chars (curl 23).
if (-not $env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR = 'C:\Users\zxcPap14\AppData\Local\Temp\opencode\cargo-target\music-rust-android' }
$targetDir = $env:CARGO_TARGET_DIR

$here = $PSScriptRoot
$profile = if ($DebugBuild) { 'debug' } elseif ($Fast) { 'fast' } else { 'release' }
$cargoArgs = @('build', '--target', $triple, '--manifest-path', "$here\Cargo.toml")
if ($profile -ne 'debug') { $cargoArgs += @('--profile', $profile) }
& $cargo @cargoArgs
if ($LASTEXITCODE -ne 0) { throw 'cargo build failed' }

$out = "$targetDir\apk"
$stage = "$out\stage"
Remove-Item $stage -Recurse -Force -ErrorAction SilentlyContinue
New-Item -ItemType Directory -Force "$stage\lib\$Abi" | Out-Null
Copy-Item "$targetDir\$triple\$profile\libmusic_rust_android.so" "$stage\lib\$Abi\"
# oboe is linked against c++_shared: ship the library next to ours.
Copy-Item "$llvm\sysroot\usr\lib\$triple\libc++_shared.so" "$stage\lib\$Abi\"

$unsigned = "$out\unsigned.apk"
$gen = "$out\gen"
$classes = "$out\classes"
Remove-Item $gen, $classes, "$out\res", "$out\java", $unsigned, "$out\aligned.apk" -Recurse -Force -ErrorAction SilentlyContinue
# aapt2 and javac cannot open files with non-ASCII path (project path has a space, keep latin stage).
Copy-Item "$here\res" "$out\res" -Recurse
$javaSrc = "$here\java"
if (Test-Path $javaSrc) { Copy-Item $javaSrc "$out\java" -Recurse }
& "$bt\aapt2.exe" compile --dir "$out\res" -o "$out\res.zip"
if ($LASTEXITCODE -ne 0) { throw 'aapt2 compile failed' }
$aaptArgs = @('link', '-o', $unsigned, '--manifest', "$here\AndroidManifest.xml", '-I', "$platform\android.jar", '--java', $gen, "$out\res.zip")
if ($DebugBuild) { $aaptArgs = @('link', '-o', $unsigned, '--debug-mode', '--manifest', "$here\AndroidManifest.xml", '-I', "$platform\android.jar", '--java', $gen, "$out\res.zip") }
& "$bt\aapt2.exe" @aaptArgs
if ($LASTEXITCODE -ne 0) { throw 'aapt2 link failed' }

$javaSources = @()
if (Test-Path "$out\java") { $javaSources += Get-ChildItem "$out\java" -Recurse -Filter *.java | ForEach-Object FullName }
if (Test-Path $gen) { $javaSources += Get-ChildItem $gen -Recurse -Filter *.java | ForEach-Object FullName }
if ($javaSources.Count -gt 0) {
    & "$env:JAVA_HOME\bin\javac.exe" --release 11 -nowarn -encoding UTF-8 -classpath "$platform\android.jar" -d $classes @javaSources
    if ($LASTEXITCODE -ne 0) { throw 'javac failed' }
    $classFiles = Get-ChildItem $classes -Recurse -Filter *.class | ForEach-Object FullName
    & "$bt\d8.bat" --release --min-api 26 --lib "$platform\android.jar" --output $stage @classFiles
    if ($LASTEXITCODE -ne 0) { throw 'd8 failed' }
}

Add-Type -AssemblyName System.IO.Compression, System.IO.Compression.FileSystem
# ZipFile.Open(Update) needs an existing zip to patch: copy aapt2 output into a fresh file.
Copy-Item $unsigned "$out\aligned-input.apk" -Force
$zip = [System.IO.Compression.ZipFile]::Open("$out\aligned-input.apk", 'Update')
try {
    Get-ChildItem $stage -Recurse -File | ForEach-Object {
        $name = $_.FullName.Substring($stage.Length + 1).Replace('\', '/')
        [System.IO.Compression.ZipFileExtensions]::CreateEntryFromFile($zip, $_.FullName, $name) | Out-Null
    }
} finally { $zip.Dispose() }

$aligned = "$out\aligned.apk"
& "$bt\zipalign.exe" -p -f 4 "$out\aligned-input.apk" $aligned
if ($LASTEXITCODE -ne 0) { throw 'zipalign failed' }

$userHome = @($env:ANDROID_USER_HOME, [Environment]::GetEnvironmentVariable('ANDROID_USER_HOME', 'User'), "$HOME\.android") | Where-Object { $_ } | Select-Object -First 1
$keystore = Join-Path $userHome 'debug.keystore'
if (-not (Test-Path $keystore)) {
    New-Item -ItemType Directory -Force $userHome | Out-Null
    & "$env:JAVA_HOME\bin\keytool.exe" -genkeypair -keystore $keystore -storepass android -alias androiddebugkey -keypass android -dname 'CN=Android Debug,O=Android,C=US' -keyalg RSA -keysize 2048 -validity 10000 | Out-Null
}
$apk = "$out\music-rust-android-$Abi.apk"
& "$bt\apksigner.bat" sign --v1-signing-enabled true --ks $keystore --ks-pass pass:android --out $apk $aligned
if ($LASTEXITCODE -ne 0) { throw 'apksigner failed' }
"APK: $apk ({0:N1} MB)" -f ((Get-Item $apk).Length / 1MB)

if ($Install) {
    & "$sdk\platform-tools\adb.exe" install -r $apk
}
