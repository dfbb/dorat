param(
    [ValidateSet("x64", "arm64")]
    [string]$Arch = "x64",
    [string]$ConptySourceDir = ""
)

$ErrorActionPreference = "Stop"
$RootDir = Split-Path -Parent $PSScriptRoot
$RustTriple = if ($Arch -eq "arm64") { "aarch64-pc-windows-msvc" } else { "x86_64-pc-windows-msvc" }
$ZigTarget = if ($Arch -eq "arm64") { "aarch64-windows-msvc" } else { "x86_64-windows-msvc" }

$AppIco = Join-Path $RootDir "assets\icons\app\dorat.ico"
if (-not (Test-Path $AppIco)) {
    throw "Missing Windows app icon $AppIco; run ./scripts/build-icons.sh first"
}

$ConptyVersion = "1.25.260930003"
$ConptySha256 = @{
    "x64" = @{
        "OpenConsole.exe" = "3d66b23d0a71bb8eed2b77edc8b9df9bf54ce6c8fb74c863a30e760997f80586"
        "conpty.dll"      = "feeef341d891643c62d30b6b07800bc70f0bc148f44cb8c3bee84aa557ae805a"
    }
    "arm64" = @{
        "OpenConsole.exe" = "4313825a3ba634d113cc6ed3bc8ce735e3c19d360cecd985794787479469f91f"
        "conpty.dll"      = "151a02355227710c20c9f8f1eaf68ac4668aa09cdc921adc7ec661804d8eb1bf"
    }
}

if (-not $ConptySourceDir) {
    $VendorConptyDir = Join-Path $RootDir "3rd\tildaz\vendor\conpty\$Arch"
    $CachedConptyDir = Join-Path $RootDir "target\conpty\$ConptyVersion\$Arch"
    if ((Test-Path (Join-Path $VendorConptyDir "conpty.dll")) -and (Test-Path (Join-Path $VendorConptyDir "OpenConsole.exe"))) {
        $ConptySourceDir = $VendorConptyDir
    } else {
        $ConptySourceDir = $CachedConptyDir
        $CachedDll = Join-Path $CachedConptyDir "conpty.dll"
        $CachedExe = Join-Path $CachedConptyDir "OpenConsole.exe"
        if (-not (Test-Path $CachedDll) -or -not (Test-Path $CachedExe)) {
            Write-Host "Fetching Microsoft.Windows.Console.ConPTY $ConptyVersion ($Arch) from NuGet..."
            $TmpConpty = Join-Path $env:TEMP ("dorat-conpty-" + [guid]::NewGuid().ToString("N"))
            New-Item -ItemType Directory -Force -Path $TmpConpty, $CachedConptyDir | Out-Null
            try {
                $NupkgUrl = "https://api.nuget.org/v3-flatcontainer/microsoft.windows.console.conpty/$ConptyVersion/microsoft.windows.console.conpty.$ConptyVersion.nupkg"
                $NupkgZip = Join-Path $TmpConpty "conpty.zip"
                $ExtractDir = Join-Path $TmpConpty "x"
                Invoke-WebRequest -Uri $NupkgUrl -OutFile $NupkgZip -UseBasicParsing
                Expand-Archive -Path $NupkgZip -DestinationPath $ExtractDir -Force

                $FilesToStage = @(
                    @{ Src = "runtimes\win-$Arch\native\conpty.dll"; Name = "conpty.dll" },
                    @{ Src = "build\native\runtimes\$Arch\OpenConsole.exe"; Name = "OpenConsole.exe" }
                )
                foreach ($Item in $FilesToStage) {
                    $SrcFile = Join-Path $ExtractDir $Item.Src
                    if (-not (Test-Path $SrcFile)) {
                        throw "Expected file missing in ConPTY nupkg: $($Item.Src)"
                    }
                    $ActualHash = (Get-FileHash -Algorithm SHA256 -Path $SrcFile).Hash.ToLowerInvariant()
                    $ExpectedHash = $ConptySha256[$Arch][$Item.Name]
                    if ($ActualHash -ne $ExpectedHash) {
                        throw "SHA-256 mismatch for $($Item.Name) ($Arch): got $ActualHash, expected $ExpectedHash"
                    }
                    $Sig = Get-AuthenticodeSignature -FilePath $SrcFile
                    if ($Sig.Status -ne "Valid" -or $Sig.SignerCertificate.Subject -notmatch "O=Microsoft Corporation") {
                        throw "Authenticode verification failed for $($Item.Name): $($Sig.Status) ($($Sig.SignerCertificate.Subject))"
                    }
                    Copy-Item -Path $SrcFile -Destination (Join-Path $CachedConptyDir $Item.Name) -Force
                }
            } finally {
                Remove-Item -Recurse -Force $TmpConpty -ErrorAction SilentlyContinue
            }
        }
    }
}

$ConptyDll = Join-Path $ConptySourceDir "conpty.dll"
$OpenConsoleExe = Join-Path $ConptySourceDir "OpenConsole.exe"
if (-not (Test-Path $ConptyDll) -or -not (Test-Path $OpenConsoleExe)) {
    throw "Missing bundled ConPTY runtime files in $ConptySourceDir (expected conpty.dll and OpenConsole.exe)"
}

$GhosttyDir = if ($env:DORAT_GHOSTTY_DIR) { $env:DORAT_GHOSTTY_DIR } else { Join-Path $RootDir "3rd\ghostty" }
$GhosttyRepo = if ($env:DORAT_GHOSTTY_REPO) { $env:DORAT_GHOSTTY_REPO } else { "https://github.com/ghostty-org/ghostty.git" }
$GhosttyTag = "vt-1.1.0"
$ExpectedGhosttyCommit = "58deb5fb92503433c9da25047f9e7932b0ef1a2c"

if (-not (Test-Path (Join-Path $GhosttyDir ".git"))) {
    Write-Host "Cloning upstream ghostty $GhosttyTag into $GhosttyDir..."
    $GhosttyParent = Split-Path -Parent $GhosttyDir
    New-Item -ItemType Directory -Force -Path $GhosttyParent | Out-Null
    & git clone --depth 1 --branch $GhosttyTag $GhosttyRepo $GhosttyDir
    if ($LASTEXITCODE -ne 0) {
        throw "git clone ghostty failed with exit code $LASTEXITCODE"
    }
} else {
    & git -C $GhosttyDir rev-parse --verify "${GhosttyTag}^{commit}" *> $null
    if ($LASTEXITCODE -ne 0) {
        Write-Host "Fetching ghostty tag $GhosttyTag in $GhosttyDir..."
        & git -C $GhosttyDir fetch --depth 1 origin "refs/tags/${GhosttyTag}:refs/tags/${GhosttyTag}"
        if ($LASTEXITCODE -ne 0) {
            throw "git fetch ghostty tag $GhosttyTag failed with exit code $LASTEXITCODE"
        }
    }
}

$ActualGhosttyCommit = (& git -C $GhosttyDir rev-parse "${GhosttyTag}^{commit}" | Out-String).Trim()
if ($LASTEXITCODE -ne 0 -or $ActualGhosttyCommit -ne $ExpectedGhosttyCommit) {
    throw "ERROR: ${GhosttyTag}^{commit} is '$ActualGhosttyCommit', expected '$ExpectedGhosttyCommit'"
}

$VtOutDir = Join-Path $RootDir "target\ghostty-vt\$RustTriple"
$ExpectedStaticLib = Join-Path $VtOutDir "lib\ghostty-vt-static.lib"
if (-not (Test-Path $ExpectedStaticLib)) {
    Write-Host "Building libghostty-vt $GhosttyTag ($ActualGhosttyCommit) for $ZigTarget..."
    $TmpWork = Join-Path $env:TEMP ("dorat-ghostty-vt-" + [guid]::NewGuid().ToString("N"))
    $ArchiveTar = Join-Path $env:TEMP ("dorat-ghostty-vt-" + [guid]::NewGuid().ToString("N") + ".tar")
    $DepsCache = Join-Path $RootDir "target\ghostty-vt\zig-deps-cache"
    New-Item -ItemType Directory -Force -Path $TmpWork, $VtOutDir, $DepsCache | Out-Null
    try {
        & git -C $GhosttyDir archive --format=tar -o $ArchiveTar $GhosttyTag
        if ($LASTEXITCODE -ne 0) {
            throw "git archive ghostty failed with exit code $LASTEXITCODE"
        }
        & tar -xf $ArchiveTar -C $TmpWork
        if ($LASTEXITCODE -ne 0) {
            throw "tar extract ghostty failed with exit code $LASTEXITCODE"
        }
        Push-Location $TmpWork
        $PrevZigCache = $env:ZIG_GLOBAL_CACHE_DIR
        try {
            $env:ZIG_GLOBAL_CACHE_DIR = $DepsCache
            & zig build `
                --prefix $VtOutDir `
                "-Demit-lib-vt" `
                "-Doptimize=ReleaseFast" `
                "-Dsimd=true" `
                "-Dstrip=true" `
                "-Dcpu=baseline" `
                "-Demit-xcframework=false" `
                "-Dvt-features=-kitty-graphics" `
                "-Dlib-version-string=1.1.0" `
                "-Dtarget=$ZigTarget"
            if ($LASTEXITCODE -ne 0) {
                throw "zig build libghostty-vt failed with exit code $LASTEXITCODE"
            }
        } finally {
            $env:ZIG_GLOBAL_CACHE_DIR = $PrevZigCache
            Pop-Location
        }
    } finally {
        Remove-Item -Recurse -Force $TmpWork -ErrorAction SilentlyContinue
        Remove-Item -Force $ArchiveTar -ErrorAction SilentlyContinue
    }
}

if (-not (Test-Path $ExpectedStaticLib)) {
    throw "ERROR: expected static library missing: $ExpectedStaticLib"
}

$WinRustflags = if ($env:RUSTFLAGS) { $env:RUSTFLAGS } else { "" }
if ($WinRustflags -notlike "*crt-static*") {
    $WinRustflags = ($WinRustflags + " -C target-feature=+crt-static").Trim()
}
if ($WinRustflags -notlike "*/IGNORE:4099*") {
    $WinRustflags = ($WinRustflags + " -C link-arg=/IGNORE:4099").Trim()
}

$PrevVtLibDir = $env:DORAT_GHOSTTY_VT_LIB_DIR
$PrevRustflags = $env:RUSTFLAGS
$env:DORAT_GHOSTTY_VT_LIB_DIR = $VtOutDir
$env:RUSTFLAGS = $WinRustflags
Push-Location $RootDir
try {
    Write-Host "Building dorat.exe ($RustTriple, release, static CRT)..."
    & cargo build --release --target $RustTriple -p dorat
    if ($LASTEXITCODE -ne 0) {
        throw "cargo build failed with exit code $LASTEXITCODE"
    }
} finally {
    $env:DORAT_GHOSTTY_VT_LIB_DIR = $PrevVtLibDir
    $env:RUSTFLAGS = $PrevRustflags
    Pop-Location
}

$BinPath = Join-Path $RootDir "target\$RustTriple\release\dorat.exe"
if (-not (Test-Path $BinPath)) {
    throw "ERROR: Expected release binary not found: $BinPath"
}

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
$ZipSizeMB = [math]::Round((Get-Item $ZipPath).Length / 1MB, 2)
Write-Host "Packaged $ZipPath ($ZipSizeMB MB; dorat.exe: $SizeMB MB + _internal\conpty.dll + _internal\OpenConsole.exe)"
