# Historical timeline

[简体中文](../../journal/timeline.md) · [Docs](../README.md) · [Journal](README.md)

IDs follow source order, not performance ranking. Early entries use milestones; dates refer to 2026. Original notes are folded under the English entries. Later corrections supersede earlier hypotheses.

## Entries J001–J021

| ID | Series / date | Entry |
| --- | --- | --- |
| J001 | M1 | [M1 · Fence acceleration structure reuse](stability/early-hwrt.md#j001) |
| J002 | M2 | [M2 · Shard the view caches](stability/early-hwrt.md#j002) |
| J003 | M3 | [M3 · P1 averages versus tails](stability/early-hwrt.md#j003) |
| J004 | M4 | [M4 · Constant port trial](stability/early-hwrt.md#j004) |
| J005 | M5 | [M5 · Submission in the VRAM profile](stability/early-hwrt.md#j005) |
| J006 | M5.1 | [M5.1 · Device removal on area changes](stability/device-removed.md#j006) |
| J007 | M5.2 | [M5.2 · DRED and reference lifetimes](stability/device-removed.md#j007) |
| J008 | M5.3 | [M5.3 · Correct RayQuery lowering](stability/device-removed.md#j008) |
| J009 | M5.4 | [M5.4 · Residency and queue order](stability/device-removed.md#j009) |
| J010 | M5.5 | [M5.5 · Descriptor type isolation](stability/device-removed.md#j010) |
| J011 | M5.6 | [M5.6 · Deferred slots and null views](stability/async-dred.md#j011) |
| J012 | M5.7 | [M5.7 · Delayed async fault reports](stability/async-dred.md#j012) |
| J013 | M5.8 | [M5.8 · Inspect the gap between submissions](stability/async-dred.md#j013) |
| J014 | M5.9 | [M5.9 · Cross-thread timeline](stability/async-dred.md#j014) |
| J015 | 12-03 | [M5.10 · Isolate probe overhead](stability/async-dred.md#j015) |
| J016 | 12-03 | [M5.11 · Stage stability and DXR changes](stability/async-dred.md#j016) |
| J017 | 12-03 | [P3 · Profile the submitter first](performance/first-baselines.md#j017) |
| J018 | 12-03 | [Research · Record the source of evidence](performance/first-baselines.md#j018) |
| J019 | 12-03 | [M6 · Pin the 1440p comparison](performance/first-baselines.md#j019) |
| J020 | 12-03 | [Video QA · Catch transient errors](performance/first-baselines.md#j020) |
| J021 | 12-03 | [Early waves 1–5A · Memory and visuals](performance/first-baselines.md#j021) |

## Entries J022–J053

| ID | Series / date | Entry |
| --- | --- | --- |
| J022 | 12-04 | [M7 · Cross-copy races and one-sided flicker](graphics/early-visuals.md#j022) |
| J023 | 12-04 | [M8 · Retire obsolete experiments](graphics/early-visuals.md#j023) |
| J024 | 12-04 | [M9 · Downtown baseline and rejected trials](graphics/early-visuals.md#j024) |
| J025 | 12-04 | [Launcher · Move from scripts to native UI](graphics/early-visuals.md#j025) |
| J026 | 12-05 | [Recording · Capture the back buffer](graphics/early-visuals.md#j026) |
| J027 | 12-05 | [Characters · Hair and limb smearing](graphics/early-visuals.md#j027) |
| J028 | 12-06 | [Marina · Skin artefacts and late textures](graphics/early-visuals.md#j028) |
| J029 | 12-06 | [CPU-10B/11 · Share texture uploads](performance/cpu-10-12.md#j029) |
| J030 | 12-06 | [GPU-6A · Float mode and barriers](performance/cpu-10-12.md#j030) |
| J031 | 12-06 | [CPU-12A · Reduce repeated reads](performance/cpu-10-12.md#j031) |
| J032 | 12-06 | [CPU-12B · Split long recordings](performance/cpu-10-12.md#j032) |
| J033 | 12-06 | [CPU-12C · Background reads and page diffs](performance/cpu-10-12.md#j033) |
| J034 | 12-06 | [CPU-12D · Reduce hot-path system queries](performance/cpu-10-12.md#j034) |
| J035 | 12-06 | [CPU-12E · BAR heap pool](performance/cpu-12-13.md#j035) |
| J036 | 12-06 | [CPU-12F · Physical cores and list joins](performance/cpu-12-13.md#j036) |
| J037 | 12-06 | [TEX-1 · Marina texture loading](performance/cpu-12-13.md#j037) |
| J038 | 12-06 | [CPU-12G1 · Restore query priority](performance/cpu-12-13.md#j038) |
| J039 | 12-06 | [CPU-12G2 · Direct soft-view reads](performance/cpu-12-13.md#j039) |
| J040 | 12-06 | [CPU-12H · Binding lookup](performance/cpu-12-13.md#j040) |
| J041 | 12-06 | [GPU-6B · Loop bounds and synchronisation](engineering/2026-12-06-workspace.md#j041) |
| J042 | 12-06 | [CPU-13A · Share root views across lists](engineering/2026-12-06-workspace.md#j042) |
| J043 | 12-06 | [CPU-13B · Scheduling and alias merging](engineering/2026-12-06-workspace.md#j043) |
| J044 | 12-06 | [GPU-6C · Revert trial and fix frame generation](engineering/2026-12-06-workspace.md#j044) |
| J045 | 12-06 | [Move tests out of production](engineering/2026-12-06-workspace.md#j045) |
| J046 | 12-06 | [Switches and cache identity](engineering/2026-12-06-workspace.md#j046) |
| J047 | 12-06 | [Preload sample-mask variants](engineering/2026-12-06-workspace.md#j047) |
| J048 | 12-06 | [Three test tiers](engineering/2026-12-06-workspace.md#j048) |
| J049 | 12-06 | [Indoor flashes · Build a reproducer](graphics/2026-12-06-interiors.md#j049) |
| J050 | 12-06 | [Indoor lighting · Propagate actual RT state](graphics/2026-12-06-interiors.md#j050) |
| J051 | 12-06 | [BLAS · Suballocation arenas](graphics/2026-12-06-interiors.md#j051) |
| J052 | 12-06 | [F3 performance panel](graphics/2026-12-06-interiors.md#j052) |
| J053 | 12-06 | [Initial refresh striping](graphics/2026-12-06-interiors.md#j053) |

## Entries J054–J073

| ID | Series / date | Entry |
| --- | --- | --- |
| J054 | 12-07 | [Floor flashes · Bisection](graphics/2026-12-06-interiors.md#j054) |
| J055 | 12-07 | [Floor flashes · Resource inheritance](graphics/2026-12-06-interiors.md#j055) |
| J056 | 12-07 | [Defaults and preload](performance/2026-12-07-road.md#j056) |
| J057 | 12-07 | [Launcher simplification and mid-session stalls](performance/2026-12-07-road.md#j057) |
| J058 | 12-07 | [Texture sweeps and BLAS reclamation](performance/2026-12-07-road.md#j058) |
| J059 | 12-07 | [Road runs and batched comparison](performance/2026-12-07-road.md#j059) |
| J060 | 12-07 | [Wave 1 · Dual-CCD scheduling](performance/2026-12-07-road.md#j060) |
| J061 | 12-07 | [Wave 2 · DXIL and root signatures](performance/2026-12-07-road.md#j061) |
| J062 | 12-07 | [Wave 3A/3B · Submission and thin lists](performance/2026-12-07-road.md#j062) |
| J063 | 12-07 | [Long sessions · Commit growth](memory/2026-12-07-commit.md#j063) |
| J064 | 12-07 | [Tiered memory controls](memory/2026-12-07-commit.md#j064) |
| J065 | 12-07 | [Mini HUD memory counters](memory/2026-12-07-commit.md#j065) |
| J066 | 12-08 | [Revert harmful memory changes](memory/2026-12-07-commit.md#j066) |
| J067 | 12-08 | [Commit · Allocator comparison](memory/2026-12-07-commit.md#j067) |
| J068 | 12-08 | [List-close errors and descriptor deadlock](stability/2026-12-08-runtime.md#j068) |
| J069 | 12-08 | [Bilingual native launcher](stability/2026-12-08-runtime.md#j069) |
| J070 | 12-08 | [Wave 3B · Descriptor lookup cost](stability/2026-12-08-runtime.md#j070) |
| J071 | 12-08 | [Wave 3C · Smaller refresh stripes](stability/2026-12-08-runtime.md#j071) |
| J072 | 12-08 | [Black phone photos](stability/2026-12-08-runtime.md#j072) |
| J073 | 12-08 | [Wave 4A · Oversized writes](stability/2026-12-08-runtime.md#j073) |

## Entries J074–J095

| ID | Series / date | Entry |
| --- | --- | --- |
| J074 | 12-09 | [Wave 4C-1 · Boolean expressions](memory/2026-12-09-watermarks.md#j074) |
| J075 | 12-09 | [CPU Cut 1 · Batch page protection](memory/2026-12-09-watermarks.md#j075) |
| J076 | 12-09 | [CPU Cut 2 · Merge and steal small jobs](memory/2026-12-09-watermarks.md#j076) |
| J077 | 12-09 | [M1–M5 · The 32 GiB limit](memory/2026-12-09-watermarks.md#j077) |
| J078 | 12-09 | [Wave 4C-2 · Calibrate watermarks](memory/2026-12-09-watermarks.md#j078) |
| J079 | 12-09 | [B1/C1b · Barriers and disjoint buffers](performance/2026-12-09-transfer.md#j079) |
| J080 | 12-09 | [G4/G2.1 · BAR and barriers](performance/2026-12-09-transfer.md#j080) |
| J081 | 12-09 | [GPU idle · Reject a false lead](performance/2026-12-09-transfer.md#j081) |
| J082 | 12-09 | [Mapping read-lock contention](performance/2026-12-09-transfer.md#j082) |
| J083 | 12-09 | [HUD, markers and host decomposition](performance/2026-12-09-transfer.md#j083) |
| J084 | 12-09 | [Asynchronous NV12 recording](performance/2026-12-09-transfer.md#j084) |
| J085 | 12-09 | [Host split and synchronous submission](engineering/2026-12-09-modules.md#j085) |
| J086 | 12-09 | [ReBAR cross-copy transfers](engineering/2026-12-09-modules.md#j086) |
| J087 | 12-09 | [Comparison shader regression](engineering/2026-12-09-modules.md#j087) |
| J088 | 12-09 | [Descriptor translation and offline analysis](engineering/2026-12-09-modules.md#j088) |
| J089 | 12-09 | [64 MiB transfer ring and view reuse](engineering/2026-12-09-modules.md#j089) |
| J090 | 12-09 | [Prefetch, copy batches and pipeline library](engineering/2026-12-09-modules.md#j090) |
| J091 | 12-09 | [Split the memory-shadow module](engineering/2026-12-09-launcher.md#j091) |
| J092 | 12-09 | [Split the draw module](engineering/2026-12-09-launcher.md#j092) |
| J093 | 12-09 | [Same-binary recording comparison](engineering/2026-12-09-launcher.md#j093) |
| J094 | 12-09 | [Integrate hidden graphics controls](engineering/2026-12-09-launcher.md#j094) |
| J095 | 12-09 | [Launcher preload scope](engineering/2026-12-09-launcher.md#j095) |

## Entries J096–J113

| ID | Series / date | Entry |
| --- | --- | --- |
| J096 | 12-10 | [High-speed driving · Round one](memory/2026-12-10-streaming.md#j096) |
| J097 | 12-10 | [High-speed driving · VRAM pressure](memory/2026-12-10-streaming.md#j097) |
| J098 | 12-10 | [Bisect from a clean visual baseline](memory/2026-12-10-streaming.md#j098) |
| J099 | 12-10/11 | [Second M9 · Waves 1–9 frame pacing](performance/2026-12-11-pacing.md#j099) |
| J100 | 12-11 | [M10 · Waves 10–16](performance/2026-12-11-pacing.md#j100) |
| J101 | 12-11 | [Single-frame foliage loss](performance/2026-12-11-pacing.md#j101) |
| J102 | 12-11 | [Wave 17C · Seawall shadow strobe](performance/2026-12-11-pacing.md#j102) |
| J103 | 12-11 | [Wave 18 · Cold-page protection](performance/2026-12-11-pacing.md#j103) |
| J104 | 12-11 | [Wave 18 · Cross-copy splicing](performance/2026-12-11-pacing.md#j104) |
| J105 | 12-11 | [Wave 19 · Low VRAM](memory/2026-12-11-pressure.md#j105) |
| J106 | 12-11 | [Wave 20A · Async compute and launch options](memory/2026-12-11-pressure.md#j106) |
| J107 | 12-11 | [Wave 20B · Slot layout and cold pages](memory/2026-12-11-pressure.md#j107) |
| J108 | 12-11 | [Wave 21 · Reduce residency cost](memory/2026-12-11-pressure.md#j108) |
| J109 | 12-12 | [Wave 22 · Movies and long runs](memory/2026-12-11-pressure.md#j109) |
| J110 | 12-12 | [Wave 22.1 · List close and a false visual pass](stability/2026-12-12-freeze.md#j110) |
| J111 | 12-12 | [Wave 23 · VRAM fragmentation](stability/2026-12-12-freeze.md#j111) |
| J112 | 12-12 | [Wave 23.1 · Long freeze and shadow review](stability/2026-12-12-freeze.md#j112) |
| J113 | 12-12 | [Wave 23.2 · Headlights and pixel quads](graphics/2026-12-12-headlights.md#j113) |
