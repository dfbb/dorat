param(
    [ValidateSet("x64", "arm64")]
    [string]$Arch = "x64",
    [string]$ConptySourceDir = ""
)

$ErrorActionPreference = "Stop"
$RootDir = Split-Path -Parent $PSScriptRoot
$RustTriple = if ($Arch -eq "arm64") { "aarch64-pc-windows-msvc" } else { "x86_64-pc-windows-msvc" }
$ZigTarget = if ($Arch -eq "arm64") { "aarch64-windows-msvc" } else { "x86_64-windows-msvc" }

if (-not $ConptySourceDir) {
    $ConptySourceDir = Join-Path $RootDir "3rd\tildaz\vendor\conpty\$Arch"
}

$ConptyDll = Join-Path $ConptySourceDir "conpty.dll"
$OpenConsoleExe = Join-Path $ConptySourceDir "OpenConsole.exe"
if (-not (Test-Path $ConptyDll) -or -not (Test-Path $OpenConsoleExe)) {
    throw "Missing bundled ConPTY runtime files in $ConptySourceDir (expected conpty.dll and OpenConsole.exe)"
}

$GhosttyDir = Join-Path $RootDir "3rd\ghostty"
$GhosttyTag = "vt-1.1.0"
$ExpectedGhosttyCommit = "58deb5fb92503433c9da25047f9e7932b0ef1a2c"
$ActualGhosttyCommit = (& git -C $GhosttyDir rev-parse "${GhosttyTag}^{commit}" | Out-String).Trim()
if ($LASTEXITCODE -ne 0 -or $ActualGhosttyCommit -ne $ExpectedGhosttyCommit) {
    throw "ERROR: ${GhosttyTag}^{commit} is '$ActualGhosttyCommit', expected '$ExpectedGhosttyCommit'"
}

$VtOutDir = Join-Path $RootDir "target\ghostty-vt\$RustTriple"
if (-not (Test-Path (Join-Path $VtOutDir "lib\ghostty-vt-static.lib"))) {
    Write-Host "Building libghostty-vt $GhosttyTag ($ActualGhosttyCommit) for $ZigTarget..."
    $TmpWork = Join-Path $env:TEMP ("dorat-ghostty-vt-" + [guid]::NewGuid().ToString("N"))
    $EmptyCache = Join-Path $env:TEMP ("dorat-zig-empty-" + [guid]::NewGuid().ToString("N"))
    $DepsCache = Join-Path $RootDir "target\ghostty-vt\zig-deps-cache"
    New-Item -ItemType Directory -Force -Path $TmpWork, $EmptyCache, $VtOutDir, $DepsCache | Out-Null
    try {
        git -C $GhosttyDir archive $GhosttyTag | tar -x -C $TmpWork
        Push-Location $TmpWork
        try {
            $env:ZIG_GLOBAL_CACHE_DIR = $EmptyCache
            zig build `
                --prefix $VtOutDir `
                -Demit-lib-vt `
                -Doptimize=ReleaseFast `
                -Dsimd=true `
                -Dstrip=true `
                -Dcpu=baseline `
                -Demit-xcframework=false `
                -Dvt-features=-kitty-graphics `
                -Dlib-version-string=1.1.0 `
                -Dtarget=$ZigTarget
        } finally {
            Pop-Location
        }
    } finally {
        Remove-Item -Recurse -Force $TmpWork, $EmptyCache -ErrorAction SilentlyContinue
    }
}

$env:DORAT_GHOSTTY_VT_LIB_DIR = $VtOutDir
Push-Location $RootDir
try {
    cargo build --release --target $RustTriple -p dorat
} finally {
    Pop-Location
}

$BinPath = Join-Path $RootDir "target\$RustTriple\release\dorat.exe"
$StageDir = Join-Path $RootDir "dist\windows\dorat-$Arch"
$InternalDir = Join-Path $StageDir "_internal"
if (Test-Path $StageDir) { Remove-Item -Recurse -Force $StageDir }
New-Item -ItemType Directory -Force -Path $InternalDir | Out-Null

Copy-Item $BinPath (Join-Path $StageDir "dorat.exe")
Copy-Item $ConptyDll (Join-Path $InternalDir "conpty.dll")
Copy-Item $OpenConsoleExe (Join-Path $InternalDir "OpenConsole.exe")

$ZipPath = Join-Path $RootDir "dist\windows\dorat-windows-$Arch.zip"
if (Test-Path $ZipPath) { Remove-Item -Force $ZipPath }
Compress-Archive -Path (Join-Path $StageDir "*") -DestinationPath $ZipPath

# Verify required bundled ConPTY files exist in staging directory
if (-not (Test-Path (Join-Path $InternalDir "conpty.dll")) -or -not (Test-Path (Join-Path $InternalDir "OpenConsole.exe"))) {
    throw "Verification failed: _internal\conpty.dll or _internal\OpenConsole.exe missing from staging dir"
}

$SizeMB = [math]::Round((Get-Item $BinPath).Length / 1MB, 2)
Write-Host "Packaged $ZipPath (dorat.exe: $SizeMB MB + _internal\conpty.dll + _internal\OpenConsole.exe)"
