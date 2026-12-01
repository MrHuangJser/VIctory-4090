# Starts the title with hardware DXR ray tracing (VICTORY_HW_RT, from dakisback2/VIctory-Nvidia-Linux with
# Leslie-d-a's Windows fixes) and the bounded memory settings measured on a 32 GB machine (file-backed title pages
# and CPU shadow twins), through scripts\play-foxhound.ps1. Everything of ours (settings, logs, caches, saves) goes
# to VICTORY_HOME, F:\GTA_6\victory-data\memory-rt unless set.
#
#   .\scripts\play-memory-rt.ps1 -Exe <exe>              Series X, 4K output, DLSS Performance (1080p scene), frame gen 2x
#   .\scripts\play-memory-rt.ps1 -NoHwRt                 the same without hardware ray tracing (A/B)
#   .\scripts\play-memory-rt.ps1 -NoMemory               the same without the memory settings (A/B)
#   .\scripts\play-memory-rt.ps1 -Dred                   diagnostics build; a removed device names the command it stopped in
#   .\scripts\play-memory-rt.ps1 -NoRtEvict              hardware RT keeps every structure it built (A/B)
#   .\scripts\play-memory-rt.ps1 -PreloadOnly            shaders and recorded pipelines made ahead, no game
#   .\scripts\play-memory-rt.ps1 -PreloadOnly -PreloadAll  the same with every known pipeline (long)
#   .\scripts\play-memory-rt.ps1 -More @{VICTORY_X='1'}  add or override switches
#
# Build first: cargo build --release --locked -p victory
param(
    # The title's executable; default game_scarlett_master.exe in VICTORY_GAME_DIR.
    [string]$Exe = $(if ($env:VICTORY_GAME_DIR) { Join-Path $env:VICTORY_GAME_DIR 'game_scarlett_master.exe' } else { '' }),
    [ValidateSet('diag', 'release')][string]$Build = 'release',
    [ValidateSet('1440', '1080to1440', '4k')][string]$Res = '4k',
    [ValidateSet('off', 'dlaa', 'quality', 'balanced', 'performance', 'ultraperformance')][string]$Dlss = 'performance',
    [ValidateRange(1, 1000)][int]$Fps = 60,
    [switch]$NoFrameGen,
    [switch]$NoHwRt,
    [switch]$NoMemory,
    [switch]$Preload,
    # Make every shader and the pipelines earlier runs drew with, with this start's switches, then exit.
    [switch]$PreloadOnly,
    # With -Preload or -PreloadOnly: every known pipeline, not only those earlier runs drew with (long).
    [switch]$PreloadAll,
    # Diagnostics build with device-removed data (VICTORY_D3D12_DRED=1: breadcrumbs, markers and page faults): a removed
    # device names the command it stopped in, the faulting address and the allocations around it. Build it first: cargo build --locked --profile diag -p victory --features diagnostics
    [switch]$Dred,
    # Hardware RT keeps every structure it built (VICTORY_HW_RT_EVICT=0, VICTORY_HW_RT_IDLE_S=0): for an A/B of the eviction.
    [switch]$NoRtEvict,
    # Without the check of let-go BLAS named again (VICTORY_HW_RT_CHECK, on by default here).
    [switch]$NoRtCheck,
    [hashtable]$More = @{}
)
if (-not $env:VICTORY_HOME) { $env:VICTORY_HOME = 'F:\GTA_6\victory-data\memory-rt' }
if (-not $Exe) { Write-Error 'Give -Exe or set VICTORY_GAME_DIR.'; exit 2 }
New-Item -ItemType Directory -Force -Path $env:VICTORY_HOME | Out-Null
$switches = @{}
if (-not $NoHwRt) {
    # The title's own ray-traced light on the RT cores; no stand-in ambient light over it.
    $switches.VICTORY_HW_RT = '1'
    $switches.VICTORY_AMBIENT = '0'
    # Every TLAS build's BLAS addresses checked against the BLAS let go: a trace into a structure let go is
    # logged as "hwrt check:" (crates\victory-gpu\src\hwrt.rs, mod check). -NoRtCheck: off.
    if (-not $NoRtCheck) { $switches.VICTORY_HW_RT_CHECK = '1' }
}
if (-not $NoMemory) {
    # The settings two vehicle runs kept above 10% free physical memory, 20% free commit and 5% free card memory.
    $switches.VICTORY_FILE_BACKED_PAGES = 'native'
    $switches.VICTORY_SECTION_CACHE_MB = '32'
    $switches.VICTORY_SHADOW_FILE = '1'
    $switches.VICTORY_SHADOW_VIEW_CACHE_MB = '32'
    $switches.VICTORY_WINDOWS_BAR_MB = '6656'
}
if ($NoRtEvict) { $switches.VICTORY_HW_RT_EVICT = '0'; $switches.VICTORY_HW_RT_IDLE_S = '0' }
if ($Dred) {
    $Build = 'diag'; $switches.VICTORY_D3D12_DRED = '1'
    # Lines written where they are logged: the process ends right after the report of a removed device, and lines
    # still queued for the writing thread went with it.
    $switches.VICTORY_LOG_SYNC = '1'
}
foreach ($k in $More.Keys) { $switches[$k] = $More[$k] }
$foxhound = @{
    Exe = $Exe; Build = $Build; Res = $Res; Dlss = $Dlss; Fps = $Fps; More = $switches; Preload = $Preload; PreloadOnly = $PreloadOnly; PreloadAll = $PreloadAll; NoPreloadWindow = $PreloadOnly
}
if (-not $NoFrameGen -and $Dlss -ne 'off') { $foxhound.FrameGen = $true; $foxhound.FrameGenX = 2 }
& (Join-Path $PSScriptRoot 'play-foxhound.ps1') @foxhound
exit $LASTEXITCODE
