# Build the standalone Windows launcher from an already reviewed, private
# release input. No downloads, signing keys or player configuration here.
[CmdletBinding()]
param(
    [string] $ReleaseHome = $env:VICTORY_PACKAGE_HOME,
    [switch] $PublicRelease
)

$ErrorActionPreference = 'Stop'
$repo = (Get-Item -LiteralPath (Join-Path $PSScriptRoot '..')).FullName
if (-not $ReleaseHome) {
    $ReleaseHome = Join-Path (Split-Path $repo -Parent) 'victory-data\portable'
}
$ReleaseHome = [IO.Path]::GetFullPath($ReleaseHome)
$inputPack = Join-Path $ReleaseHome 'trainer-v13'
if (-not (Test-Path -LiteralPath $inputPack -PathType Container)) {
    throw 'Missing the private trainer-v13 release input. Refusing to ship a host-only build.'
}
$target = 'x86_64-pc-windows-msvc'
$suffix = if ($PublicRelease) { '-public' } else { '' }
$build = Join-Path $ReleaseHome ("build" + $suffix)
$dist = Join-Path $ReleaseHome ("dist" + $suffix)
$check = Join-Path $ReleaseHome ('check-' + [guid]::NewGuid().ToString('N'))
# Resolve each ancestor before writing. Reject junctions rather than building
# a private release through an alias that may point back to a checkout.
foreach ($path in @($ReleaseHome, $inputPack, $build, $dist)) {
    for ($dir = [IO.DirectoryInfo]::new($path); $null -ne $dir; $dir = $dir.Parent) {
        if ($dir.Exists -and (($dir.Attributes -band [IO.FileAttributes]::ReparsePoint) -or
            (Test-Path -LiteralPath (Join-Path $dir.FullName '.victory-root')))) {
            throw "Use a real off-repository release directory: $path"
        }
    }
}
$previous = @{}
foreach ($key in @('CARGO_TARGET_DIR', 'CARGO_ENCODED_RUSTFLAGS', 'CARGO_PROFILE_RELEASE_DEBUG',
        'VICTORY_TRAINER_PACK', 'VICTORY_TRAINER_PUBLIC', 'VICTORY_HOME')) {
    $previous[$key] = [Environment]::GetEnvironmentVariable($key, 'Process')
}
Push-Location -LiteralPath $repo
try {
    $env:VICTORY_TRAINER_PACK = $inputPack
    $env:VICTORY_TRAINER_PUBLIC = if ($PublicRelease) { '1' } else { '0' }
    $env:CARGO_TARGET_DIR = $build
    $env:CARGO_PROFILE_RELEASE_DEBUG = '0'
    # Static target CRT: a fresh player machine must not need VCRUNTIME140.dll.
    # Keep the host toolchain/proc macros on Cargo's normal host settings.
    $flags = @('-C', 'target-feature=+crt-static', '-C', 'link-arg=/Brepro',
        "--remap-path-prefix=$repo=/victory", "--remap-path-prefix=$ReleaseHome=/release")
    if ($env:USERPROFILE) { $flags += "--remap-path-prefix=$env:USERPROFILE=/builder" }
    if ($env:CARGO_HOME) { $flags += "--remap-path-prefix=$env:CARGO_HOME=/cargo" }
    $env:CARGO_ENCODED_RUSTFLAGS = $flags -join [char]31
    cargo build --locked --release --target $target -p victory
    if ($LASTEXITCODE -ne 0) { throw "Portable build failed ($LASTEXITCODE)" }
    $exe = Join-Path $build "$target\release\victory.exe"
    $env:VICTORY_HOME = $check
    $result = & $exe trainer-check
    if ($LASTEXITCODE -ne 0) { throw "Trainer verification failed ($LASTEXITCODE)" }
    Write-Output $result
    if ($PublicRelease -and -not ($result -match '21 embedded files; 2 version profiles on demand')) {
        throw 'Refusing to publish a build containing version profiles'
    }
    # Catch accidental absolute env!() literals as well as compiler paths.
    # A one-to-one byte mapping lets us spot unaligned UTF-16LE too.
    $byteText = [Text.Encoding]::GetEncoding(28591)
    $image = $byteText.GetString([IO.File]::ReadAllBytes($exe))
    foreach ($path in @($repo, $inputPack, $ReleaseHome, $env:USERPROFILE)) {
        if (-not $path -or $path.Length -lt 5) { continue }
        foreach ($form in @($path.Replace('/', '\'), $path.Replace('\', '/'))) {
            foreach ($encoding in @([Text.Encoding]::UTF8, [Text.Encoding]::Unicode)) {
                $needle = $byteText.GetString($encoding.GetBytes($form))
                if ($image.IndexOf($needle, [StringComparison]::OrdinalIgnoreCase) -ge 0) {
                    throw 'Refusing to publish: local build path in the executable'
                }
            }
        }
    }
    $imports = & $exe inspect $exe --imports
    if ($LASTEXITCODE -ne 0 -or ($imports -match '\b(?:vcruntime|msvcp)[0-9_]+\.dll\b')) {
        throw 'Could not verify static CRT linkage'
    }
    # Publish only the self-contained executable, never the check's local files.
    [void][IO.Directory]::CreateDirectory($dist)
    $published = Join-Path $dist 'victory.exe'
    $stage = Join-Path $dist ('victory-' + [guid]::NewGuid().ToString('N') + '.tmp')
    [IO.File]::Copy($exe, $stage)
    $hash = (Get-FileHash -LiteralPath $exe -Algorithm SHA256).Hash
    if ((Get-FileHash -LiteralPath $stage -Algorithm SHA256).Hash -ne $hash) { throw 'Copy failed verification' }
    if (Test-Path -LiteralPath $published) {
        if ((Get-Item -LiteralPath $published -Force).Attributes -band [IO.FileAttributes]::ReparsePoint) {
            throw 'Refusing to replace a linked executable'
        }
        [IO.File]::Replace($stage, $published, (Join-Path $check 'previous.exe'))
    } else {
        [IO.File]::Move($stage, $published)
    }
    if ((Get-FileHash -LiteralPath $published -Algorithm SHA256).Hash -ne $hash) { throw 'Release hash mismatch' }
    Write-Output "Release: $published"
    Write-Output "SHA256:  $hash"
} finally {
    Pop-Location
    foreach ($key in $previous.Keys) {
        [Environment]::SetEnvironmentVariable($key, $previous[$key], 'Process')
    }
}
