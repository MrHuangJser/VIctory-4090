# Compares two VIctory runtime logs across structured perf, cache, hwrt and memory summaries.
#
#   .\scripts\compare-perf.ps1 -Baseline old.log -Candidate new.log
#   .\scripts\compare-perf.ps1 -Baseline old.log -Candidate new.log -SkipSeconds 45
param(
    [Parameter(Mandatory = $true)][string]$Baseline,
    [Parameter(Mandatory = $true)][string]$Candidate,
    [int]$SkipSeconds = 30
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

function Get-KvNumber([string]$Line, [string]$Key) {
    $m = [regex]::Match($Line, "(?:^|\s)$([regex]::Escape($Key))=([0-9]+(?:\.[0-9]+)?)")
    if ($m.Success) { return [double]$m.Groups[1].Value }
    return $null
}

function Get-KvString([string]$Line, [string]$Key) {
    $m = [regex]::Match($Line, "(?:^|\s)$([regex]::Escape($Key))=([^\s]+)")
    if ($m.Success) { return $m.Groups[1].Value }
    return $null
}

function Get-LineTime([string]$Line) {
    $m = [regex]::Match($Line, '^(\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(?:\.\d+)?Z?)')
    if ($m.Success) {
        try { return [datetimeoffset]::Parse($m.Groups[1].Value) } catch { return $null }
    }
    return $null
}

function Add-Sample([hashtable]$Bucket, [string]$Name, $Value) {
    if ($null -eq $Value) { return }
    if (-not $Bucket.ContainsKey($Name)) {
        $Bucket[$Name] = New-Object System.Collections.Generic.List[double]
    }
    $Bucket[$Name].Add([double]$Value)
}

function Parse-Log([string]$Path, [int]$SkipSec) {
    if (-not (Test-Path -LiteralPath $Path)) {
        throw "Log file not found: $Path"
    }
    $metrics = @{}
    $bottlenecks = @{}
    $startTime = $null
    $perfSeen = 0
    $skipWindows = [math]::Floor($SkipSec / 5)

    $reader = [System.IO.StreamReader]::new($Path)
    try {
        while ($null -ne ($line = $reader.ReadLine())) {
            if ($line.IndexOf([char]0x1b) -ge 0) {
                $line = [regex]::Replace($line, '\x1b\[[0-9;]*m', '')
            }
            $ts = Get-LineTime $line
            if ($null -eq $startTime -and $null -ne $ts) { $startTime = $ts }
            $inWarmup = $false
            if ($null -ne $startTime -and $null -ne $ts) {
                if (($ts - $startTime).TotalSeconds -lt $SkipSec) { $inWarmup = $true }
            }

            if ($line.Contains('perf summary')) {
                $perfSeen++
                if ($inWarmup -or ($null -eq $startTime -and $perfSeen -le $skipWindows)) { continue }
                foreach ($k in @('fps','ft_p50_ms','ft_p95_ms','ft_p99_ms','ft_max_ms','cpu_submit_ms','refreshes_ms','card_copies_ms','cpu_back_ms','gpu_busy_ms','gpu_wait_ms','gpu_util_pct')) {
                    Add-Sample $metrics $k (Get-KvNumber $line $k)
                }
                $bn = Get-KvString $line 'bottleneck'
                if ($null -ne $bn) {
                    if (-not $bottlenecks.ContainsKey($bn)) { $bottlenecks[$bn] = 0 }
                    $bottlenecks[$bn]++
                }
                continue
            }

            if ($inWarmup) { continue }

            # Legacy fallback if comparing against a log captured before `perf summary`.
            if ($line.Contains('frame times:') -and $line.Contains('median ')) {
                $m = [regex]::Match($line, 'median ([0-9.]+) ms, p95 ([0-9.]+), p99 ([0-9.]+), longest ([0-9.]+)')
                if ($m.Success) {
                    Add-Sample $metrics 'legacy_ft_p50_ms' ([double]$m.Groups[1].Value)
                    Add-Sample $metrics 'legacy_ft_p95_ms' ([double]$m.Groups[2].Value)
                    Add-Sample $metrics 'legacy_ft_p99_ms' ([double]$m.Groups[3].Value)
                    Add-Sample $metrics 'legacy_ft_max_ms' ([double]$m.Groups[4].Value)
                }
                continue
            }

            if ($line.Contains('file-backed CPU shadow views')) {
                Add-Sample $metrics 'shadow_hit_pct' (Get-KvNumber $line 'hit_pct')
                Add-Sample $metrics 'shadow_misses' (Get-KvNumber $line 'misses')
                Add-Sample $metrics 'shadow_oversize' (Get-KvNumber $line 'oversize_bypasses')
                Add-Sample $metrics 'shadow_evictions' (Get-KvNumber $line 'evictions')
                $sMap = Get-KvNumber $line 'map_ms'
                $sUnmap = Get-KvNumber $line 'unmap_ms'
                if ($null -ne $sMap -or $null -ne $sUnmap) {
                    $mVal = if ($null -ne $sMap) { $sMap } else { 0.0 }
                    $uVal = if ($null -ne $sUnmap) { $sUnmap } else { 0.0 }
                    Add-Sample $metrics 'shadow_map_unmap_ms' ($mVal + $uVal)
                }
                $cm = Get-KvNumber $line 'cached_mb'
                if ($null -eq $cm) {
                    $cb = Get-KvNumber $line 'cached_bytes'
                    if ($null -ne $cb) { $cm = $cb / 1048576.0 }
                }
                Add-Sample $metrics 'shadow_cached_mb' $cm
                continue
            }

            if ($line.Contains('xmem section cache')) {
                Add-Sample $metrics 'xmem_hit_pct' (Get-KvNumber $line 'hit_pct')
                Add-Sample $metrics 'xmem_misses' (Get-KvNumber $line 'misses')
                Add-Sample $metrics 'xmem_oversize' (Get-KvNumber $line 'oversize')
                Add-Sample $metrics 'xmem_evictions' (Get-KvNumber $line 'evictions')
                $xMap = Get-KvNumber $line 'map_ms'
                $xUnmap = Get-KvNumber $line 'unmap_ms'
                if ($null -ne $xMap -or $null -ne $xUnmap) {
                    $mVal = if ($null -ne $xMap) { $xMap } else { 0.0 }
                    $uVal = if ($null -ne $xUnmap) { $xUnmap } else { 0.0 }
                    Add-Sample $metrics 'xmem_map_unmap_ms' ($mVal + $uVal)
                }
                Add-Sample $metrics 'xmem_cached_mb' (Get-KvNumber $line 'cached_mb')
                continue
            }

            if ($line.Contains('hwrt perf')) {
                Add-Sample $metrics 'hwrt_blas_ms' (Get-KvNumber $line 'blas_prep_ms')
                Add-Sample $metrics 'hwrt_q24_ms' (Get-KvNumber $line 'q24_ms')
                Add-Sample $metrics 'hwrt_mib_ms' (Get-KvNumber $line 'mib_ms')
                Add-Sample $metrics 'hwrt_vq_ms' (Get-KvNumber $line 'vq_ms')
                Add-Sample $metrics 'hwrt_table_ms' (Get-KvNumber $line 'table_ms')
                Add-Sample $metrics 'hwrt_tlas_ms' (Get-KvNumber $line 'tlas_ms')
                Add-Sample $metrics 'hwrt_live_mb' (Get-KvNumber $line 'live_mb')
                Add-Sample $metrics 'hwrt_graveyard_mb' (Get-KvNumber $line 'graveyard_mb')
                Add-Sample $metrics 'hwrt_remap_missed' (Get-KvNumber $line 'remap_missed')
                continue
            }

            if ($line.Contains('renderer port 1 (VICTORY_PORT_CONSTANTS=1):')) {
                $m = [regex]::Match($line, "(\d+) regions of the title's graphics memory in place \((\d+) MB\), (\d+) title buffers and windows placed")
                if ($m.Success) {
                    Add-Sample $metrics 'port1_mb' ([double]$m.Groups[2].Value)
                    Add-Sample $metrics 'port1_placed' ([double]$m.Groups[3].Value)
                }
                continue
            }

            if ($line.Contains('memory now:')) {
                $m = [regex]::Match($line, "committed (\d+) MB, the card's own (\d+) MB in use of a budget of (\d+) MB, the PC's shared with the card (\d+) MB")
                if ($m.Success) {
                    Add-Sample $metrics 'mem_commit_mb' ([double]$m.Groups[1].Value)
                    Add-Sample $metrics 'mem_vram_mb' ([double]$m.Groups[2].Value)
                    Add-Sample $metrics 'mem_shared_mb' ([double]$m.Groups[4].Value)
                }
                continue
            }
        }
    } finally {
        $reader.Dispose()
    }

    # Promote legacy frame times if `perf summary` was absent.
    if (-not $metrics.ContainsKey('ft_p50_ms') -and $metrics.ContainsKey('legacy_ft_p50_ms')) {
        $metrics['ft_p50_ms'] = $metrics['legacy_ft_p50_ms']
        $metrics['ft_p95_ms'] = $metrics['legacy_ft_p95_ms']
        $metrics['ft_p99_ms'] = $metrics['legacy_ft_p99_ms']
        $metrics['ft_max_ms'] = $metrics['legacy_ft_max_ms']
    }

    return @{ Metrics = $metrics; Bottlenecks = $bottlenecks }
}

function Stat-Value([hashtable]$Metrics, [string]$Key, [string]$Mode) {
    if (-not $Metrics.ContainsKey($Key) -or $Metrics[$Key].Count -eq 0) { return $null }
    $vals = $Metrics[$Key]
    if ($Mode -eq 'max') {
        $max = $vals[0]
        foreach ($v in $vals) { if ($v -gt $max) { $max = $v } }
        return $max
    }
    if ($Mode -eq 'sum') {
        $sum = 0.0
        foreach ($v in $vals) { $sum += $v }
        return $sum
    }
    $sum = 0.0
    foreach ($v in $vals) { $sum += $v }
    return $sum / $vals.Count
}

function Format-Val($Value, [string]$Unit) {
    if ($null -eq $Value) { return 'n/a' }
    if ($Unit -eq 'int') { return ('{0:N0}' -f [math]::Round($Value)) }
    if ($Unit -eq '%') { return ('{0:N1}%' -f $Value) }
    if ($Unit -eq 'MB') { return ('{0:N0} MB' -f $Value) }
    if ($Unit -eq 'ms') { return ('{0:N1} ms' -f $Value) }
    return ('{0:N1}' -f $Value)
}

function Format-Delta($Base, $Cand, [string]$Unit) {
    if ($null -eq $Base -or $null -eq $Cand) { return 'n/a' }
    $diff = $Cand - $Base
    $sign = if ($diff -ge 0) { '+' } else { '' }
    $pct = ''
    if ([math]::Abs($Base) -gt 1e-6) {
        $p = ($diff / $Base) * 100.0
        $pct = (' ({0}{1:N1}%)' -f $(if ($p -ge 0) { '+' } else { '' }), $p)
    }
    if ($Unit -eq 'int') { return ('{0}{1:N0}{2}' -f $sign, [math]::Round($diff), $pct) }
    if ($Unit -eq '%') { return ('{0}{1:N1} pp' -f $sign, $diff) }
    if ($Unit -eq 'MB') { return ('{0}{1:N0} MB{2}' -f $sign, $diff, $pct) }
    if ($Unit -eq 'ms') { return ('{0}{1:N1} ms{2}' -f $sign, $diff, $pct) }
    return ('{0}{1:N1}{2}' -f $sign, $diff, $pct)
}

$b = Parse-Log -Path $Baseline -SkipSec $SkipSeconds
$c = Parse-Log -Path $Candidate -SkipSec $SkipSeconds

Write-Output "# Performance Comparison (skipping first ${SkipSeconds}s)"
Write-Output ""
Write-Output "- Baseline:  $Baseline"
Write-Output "- Candidate: $Candidate"
Write-Output ""
Write-Output "| Metric | Baseline | Candidate | Delta |"
Write-Output "|---|---:|---:|---:|"

$rows = @(
    @('FPS (avg)',                  'fps',              'avg', 'num'),
    @('Frame time P50 (avg)',       'ft_p50_ms',        'avg', 'ms'),
    @('Frame time P95 (avg)',       'ft_p95_ms',        'avg', 'ms'),
    @('Frame time P99 (avg)',       'ft_p99_ms',        'avg', 'ms'),
    @('Frame time Max (peak)',      'ft_max_ms',        'max', 'ms'),
    @('CPU submit / frame (avg)',   'cpu_submit_ms',    'avg', 'ms'),
    @('  Refreshes / frame (avg)',  'refreshes_ms',     'avg', 'ms'),
    @('  Card copies / frame (avg)','card_copies_ms',   'avg', 'ms'),
    @('CPU copy-back / frame (avg)','cpu_back_ms',      'avg', 'ms'),
    @('GPU busy / frame (avg)',     'gpu_busy_ms',      'avg', 'ms'),
    @('GPU fence wait / frame (avg)','gpu_wait_ms',     'avg', 'ms'),
    @('GPU utilisation (avg)',      'gpu_util_pct',     'avg', '%'),
    @('Shadow view hit rate (avg)', 'shadow_hit_pct',   'avg', '%'),
    @('Shadow view misses (sum)',   'shadow_misses',    'sum', 'int'),
    @('Shadow oversize bypass (sum)','shadow_oversize', 'sum', 'int'),
    @('Shadow map+unmap / 5s (avg)','shadow_map_unmap_ms','avg', 'ms'),
    @('Shadow cached (avg)',        'shadow_cached_mb', 'avg', 'MB'),
    @('XMem cache hit rate (avg)',  'xmem_hit_pct',     'avg', '%'),
    @('XMem cache misses (sum)',    'xmem_misses',      'sum', 'int'),
    @('XMem oversize (sum)',        'xmem_oversize',    'sum', 'int'),
    @('XMem map+unmap / 5s (avg)',  'xmem_map_unmap_ms','avg', 'ms'),
    @('XMem cached (avg)',          'xmem_cached_mb',   'avg', 'MB'),
    @('HWRT BLAS prep / 5s (avg)',  'hwrt_blas_ms',     'avg', 'ms'),
    @('HWRT quant24 / 5s (avg)',    'hwrt_q24_ms',      'avg', 'ms'),
    @('HWRT meshlet IB / 5s (avg)', 'hwrt_mib_ms',      'avg', 'ms'),
    @('HWRT VirtualQuery / 5s (avg)','hwrt_vq_ms',      'avg', 'ms'),
    @('HWRT TLAS prep / 5s (avg)',  'hwrt_tlas_ms',     'avg', 'ms'),
    @('HWRT live AS (peak)',        'hwrt_live_mb',     'max', 'MB'),
    @('HWRT graveyard (peak)',      'hwrt_graveyard_mb','max', 'MB'),
    @('Port #1 in-place heap (max)','port1_mb',         'max', 'MB'),
    @('Port #1 placed objects (max)','port1_placed',    'max', 'int'),
    @('Committed RAM (peak)',       'mem_commit_mb',    'max', 'MB'),
    @('Dedicated VRAM (peak)',      'mem_vram_mb',      'max', 'MB'),
    @('Shared GPU memory (peak)',   'mem_shared_mb',    'max', 'MB')
)

foreach ($r in $rows) {
    $bv = Stat-Value $b.Metrics $r[1] $r[2]
    $cv = Stat-Value $c.Metrics $r[1] $r[2]
    if ($null -eq $bv -and $null -eq $cv) { continue }
    Write-Output ('| {0} | {1} | {2} | {3} |' -f $r[0], (Format-Val $bv $r[3]), (Format-Val $cv $r[3]), (Format-Delta $bv $cv $r[3]))
}

if ($b.Bottlenecks.Count -gt 0 -or $c.Bottlenecks.Count -gt 0) {
    Write-Output ""
    Write-Output "## Bottleneck Windows"
    foreach ($label in @('Baseline', 'Candidate')) {
        $src = if ($label -eq 'Baseline') { $b.Bottlenecks } else { $c.Bottlenecks }
        if ($src.Count -gt 0) {
            $parts = @()
            foreach ($k in ($src.Keys | Sort-Object)) { $parts += "${k}=$($src[$k])" }
            Write-Output "- ${label}: $($parts -join ', ')"
        }
    }
}
