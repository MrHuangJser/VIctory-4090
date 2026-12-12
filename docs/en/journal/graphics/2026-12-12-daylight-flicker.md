# 2026-12-12 · Daylight cast-shadow loss and character blackouts

[简体中文](../../../journal/graphics/2026-12-12-daylight-flicker.md) · [Journal](../README.md) · [Historical comparison J102](../performance/2026-12-11-pacing.md#j102)

**Status: two observed symptoms, no common cause established.** Checkout baseline: `b8d2ef03`. Both loads used copies of the 18:36 executable, not a verification of the 19:20 package. The initial investigation did not edit production code. The offline correction and performance comparison follow below.

## Original scene: PID 3232

- Match the two short recordings at 19:43:16 and 19:45:06 to UTC logs and the second clip’s HUD. The session requested 4K, DLSS Balanced, HWRT and 2× generation. Surrounding windows accepted 235 and 398 presents with no failures. Display counts equalled presents in the first and were mostly double in the second. Actual interpolation is not necessary for the first symptom.
- Inspect all 271 and 1,122 frames with `ffprobe` and `ffmpeg`. Deduplicate, compensate horizontal motion and inspect overlapping A-B-A / A-B-B-A tiles, skyline and native eight-frame strips. Around 2.60 s the rock face reads light, dark, dark, light, dark, dark, light, dark. Three sampled patches agreed on state in all 271 frames, transitioning 91 times. Nearby gravel and the character shadow were stable. Similar loss occurred around 1.83 s in clip two. Fast pans are not dropout evidence.
- Sampled `remap_missed` stayed at 8. Texture admission pressure was present. Neither that counter nor memory usage identifies a lost cast shadow. The log has no per-draw ownership or shadow mask values.

## Isolated save and F9 check

- Read-only Save Garage checks on the two clones passed. Both saves postdate the clips; their original view and weather were not decoded. Clone PID 17504 did not match place, time or light. It remained after automatic window close and was cleaned up after identity verification. Exclude that attempt.
- Clone all 16 files afresh and isolate data, configuration, cache, recording and runner. Use the temporary VISE script only in the clone. The user pressed F9 in PID 24572 and F10 to release. Sixteen checks found no measurable player, camera, rotation or FOV drift. The clock held 17:28:57 and weather was frozen with unchanged endpoints. No blend factor or original 19:43 game clock and view were recovered. All original file SHA-256 values remained unchanged.
- No matching rock dropout while locked. A different defect appeared in the 18.12 s direct recording: 1,087 container frames versus 470 written and 16 dropped by the recorder. On adjacent distinct views the arm blacked out at 2.23, 5.88, 6.28, 8.72 and 14.77 s, the cap at 10.70 s and a background pedestrian developed a long dark spike at 11.03 s. Both reviewers saw the defects and recovery.
- `host/present.rs` captures the back buffer before `Present`, so these defects predate display interpolation. SR remains upstream. No coincident device errors were seen; invalid-window warnings after closure are separate. Confirmed no remaining test or helper processes after the user closed the window.

## Code counterexamples and next checks

Extract the resident interval logic from `crates/victory-gpu/src/shadow.rs` and batch collection from `host/refresh.rs` off-tree, with mock resources and lazy backing enabled. Run `cargo test --locked --offline --test resident -- --test-threads=1 --nocapture`. This isolates bookkeeping, not a live draw.

1. `gpu_resident_record`: A owns two adjacent spans, B overwrites the first, then A rewrites the first. Early insertion followed by expanding only a local upper bound loses A’s still-valid tail.
2. `Batch::note_gpu_write_resident`: batch-wide deduplication maps A, B, A over the same range to A, B, making B the apparent last writer. Also check the earlier deduplication in `HostList::defer_gpu_write_resident`.
3. Original: 1 pass, 2 failures. Each isolated change: 2 passes, 1 failure. Together: 3 passes. Only the external fixture changed. The production path includes `Host::submit` and `cross::plan`; Shadow here is a memory mirror, not a shadow map.

Next correlate affected skinning, vertex and caster-culling readers with ordered writes. Compare depth, visibility and pre-SR colour separately for the two symptoms. See [D3D12 UAV synchronisation](https://learn.microsoft.com/en-us/windows/win32/api/d3d12/ns-d3d12-d3d12_resource_uav_barrier) and [DXR](https://microsoft.github.io/DirectX-Specs/d3d/Raytracing.html).

## Production correction: buffer ownership

Builds and comparisons used isolated copies outside the repository. No title, save or video was loaded. Both defects reproduce in production modules. Neither is an inference about D16 precision, and neither has been tied to a specific visual dropout.

1. **A live tail was lost.** In `crates/victory-gpu/src/shadow.rs`, `gpu_resident_record` received a 128 KiB write by A, a 64 KiB prefix overwrite by B and a prefix rewrite by A. The old algorithm inserted the replacement at B, then extended only a local upper bound when it encountered A's tail. The query returned only 64 KiB. Now clip other writers and merge same-writer ranges in place before inserting the full interval. Preserve both surviving fragments, expired-weak cleanup and bounds/count maintenance. A contained hit no longer creates a weak reference first.
2. **Deduplication lost a real overwrite.** Different copies can write the same bytes through `Shadow::{gpu_writes,shader_writes}`. Both `defer_gpu_write*` paths in `host/list_ops.rs` and batch recording in `host/refresh.rs` kept the first occurrence. A → B → A lost the last A. A batch-only change cannot recover a missing list event.
   - Recording: `host.rs::Deferred::declare_write` caches the checked write revision. On revision changes check only the recently changed writes. Separate readback from resident declarations and retain deduplication across disjoint writes. Only compact short uninterrupted runs of resident declarations, keeping all writers in last-occurrence order. Never move past refresh, readback or other steps. `VICTORY_DECLARE_ONCE=0` still disables list deduplication. Batch write logging, refresh invalidation and committed in-list tracking remain in place.
   - Submission: `Batch::note_gpu_write_resident` merges adjacent or overlapping same-owner tail entries without bridging holes. Before publication, `take_resident_writes` keeps the last occurrence of each exact interval by walking backwards, then restores chronological order. Replay partial overlaps in order. Normal `note_gpu_write` snapshot deduplication remains separate; resident writes do not become readbacks.
   - Readers: `Deferred::build_summary` → `cut_for_intra_raw` / `plan_mid_cross` see the final writer. `Host::submit` publishes after `cross::plan` processes earlier submissions. Subsequent submissions query `gpu_resident_for_each_overlapping`. No shader, shadow-map, barrier or wait code changed. Correct ownership can change forwarding sources, coverage and copy counts; this is not a claim of zero GPU cost.

### Offline verification

- Seven new cases in `tests/unit/shadow/merge_tests.rs`, `tests/unit/host/refresh_tests.rs` and `tests/unit/host/cross.rs`. Cover tail rejoin, 1,024 writes and invalidations against a byte oracle, aliased readers, 64 rounds of 128 writes across two lists, refresh boundaries, readback isolation and batch reuse. List cases use empty D3D12 lists without submitting title work.
- Identical inputs to `cargo test --locked --offline -p victory-gpu --lib gpu_resident_ -- --test-threads=1`: original 4 passed, 7 failed, 1 ignored; corrected 11 passed, 1 ignored, also with list deduplication off. Full library `cargo test --locked --offline -p victory-gpu --lib -- --test-threads=1`: 1,122 passed, 120 ignored, 0 failed.
- Rejected designs: adjacent-only deduplication raised publication count from 16 to 1,024 for 16 disjoint rotating buffers. Evicting on any overlap raised normal readback declarations on one copy from 96 to 1,024. Final counts are 16 publications and 96 declarations respectively. A variable scope error in the external timing harness was fixed and both sides rebuilt before using results.
- References: [HashSet::insert](https://doc.rust-lang.org/std/collections/struct.HashSet.html#method.insert), [Vec::retain_mut](https://doc.rust-lang.org/std/vec/struct.Vec.html#method.retain_mut), [Arc::ptr_eq](https://doc.rust-lang.org/std/sync/struct.Arc.html#method.ptr_eq), [D3D12 submission semantics](https://learn.microsoft.com/en-us/windows/win32/api/d3d12/nf-d3d12-id3d12commandqueue-executecommandlists). CPU ownership and GPU synchronisation require separate evidence.
- Restored an isolated copy with the rollback script and checked SHA-256. The same seven new tests failed again; reapplication produced 11 passes and one ignored again. Both `cargo clippy --locked --offline -p victory-gpu --all-targets -- -D warnings` and its `--all-features` variant passed.

### Performance comparison by workload

Ryzen 9 7900X3D, Release. The external `offline_resident_profile` test was built with `cargo test --locked --offline --release -p victory-gpu --lib offline_resident_profile -- --ignored --nocapture --test-threads=1`; reuse each test executable. Initial measurements showed compiler load and scheduling interference. Stop builds for the primary comparison and pin the timing thread to logical CPU 8. Eight ABBA rounds (16 pairs); 8 warm-ups and 71 measurements per workload per process. Report the median of process medians. Check direction with [QueryThreadCycleTime](https://learn.microsoft.com/en-us/windows/win32/api/realtimeapiset/nf-realtimeapiset-querythreadcycletime) without converting cycles to time.

Usual workload: 8 lists of 128 declarations each. Timed recording, summary, span collection, cut checks, inter-list planning, deferred work, publication and query. Readback cases include declarations, pending writes and cleanup, not transfers. Rejoin measures 128 triples of interval writes and a final query. Query-only builds the map first. No live GPU execution is timed. Check plans and final ownership against an independent page oracle. Five original workloads were incorrect; all 15 corrected workloads were correct.

| Workload | Original correct | Before → after (µs) | Delta (µs) | Resident publications |
|---|---|---:|---:|---:|
| Same range repeated | Yes | 12.95 → 11.00 | -1.95 | 1 → 1 |
| 16 disjoint buffers | Yes | 25.50 → 28.15 | +2.65 | 16 → 16 |
| Partial override among 16 | No | 26.60 → 30.30 | +3.70 | 17 → 17 |
| Between-list override | No | 11.90 → 9.90 | -2.00 | 2 → 2 |
| Two partial aliases | No | 12.30 → 11.10 | -1.20 | 2 → 2 |
| 1,024 sparse writes | Yes | 1799.50 → 1260.00 | -539.50 | 1024 → 1024 |
| Contiguous stream | Yes | 115.20 → 81.25 | -33.95 | 1024 → 1 |
| Two exact aliases | Yes | 12.50 → 14.05 | +1.55 | 2 → 1 |
| Tail rejoin, 128 rounds | No | 12.50 → 3.80 | -8.70 | 384 → 384 |
| Three exact aliases | No | 13.00 → 17.05 | +4.05 | 3 → 1 |
| Overlaps on one copy | Yes | 18.50 → 21.40 | +2.90 | 12 → 12 |
| Mixed aliases and disjoint writes | Yes | 23.50 → 30.35 | +6.85 | 14 → 13 |
| 16 ordinary readbacks | Yes | 26.70 → 28.90 | +2.20 | 0 → 0 |
| Overlapping ordinary readbacks | Yes | 19.40 → 20.85 | +1.45 | 0 → 0 |
| 1,024 queries only | Yes | 28.95 → 28.45 | -0.50 | 0 → 0 |

The first correction avoids rebuilding and allocating a new interval vector. The second checks overwrite order and maintains separate readback/resident keys. Mixed and alternating writes have a real cost; streams save publications. Zero resident publications in the readback rows do not mean no readback declarations. Query code is unchanged; do not count the roughly 1.7% difference as a gain. These workloads cannot be averaged with equal weights or converted to FPS. The effect on shadows and character blackouts remains unverified.

### Isolating the two changes

An additional four-way control rotated the order for 8 rounds with 8 warm-ups and 51 measurements per case. Units are µs per batch; × marks an incorrect result. This is an independent series, not for subtraction against the primary table. Correct workloads out of 15: 10, 11, 14 and 15 respectively. The interval fix recovers the tail but not prematurely discarded writes; the order fix alone still loses the tail on rejoin.

| Workload | Original | Intervals only | Order only | Both |
|---|---:|---:|---:|---:|
| Tail rejoin, 128 rounds | 12.55 × | 3.80 | 12.45 × | 3.80 |
| 1,024 sparse writes | 1790.80 | 1257.05 | 1806.65 | 1258.30 |
| Contiguous stream | 115.65 | 94.15 | 79.45 | 80.40 |
| Partial override among 16 | 26.75 × | 26.30 × | 31.55 | 30.25 |
| Three exact aliases | 12.80 × | 12.75 × | 16.65 | 16.90 |
| Mixed aliases and disjoint writes | 23.20 | 22.60 | 30.70 | 30.25 |
| Overlapping ordinary readbacks | 19.30 | 19.50 | 21.15 | 20.85 |

Full-tree `cargo xtask policy` already failed before edits on 2,022 consecutive hex digits in `victory-loader`'s `heap_sites/frame_users.rs`. Neither that file nor the policy was changed. Check the 11 affected files in an isolated Git index rather than staging in the user's index.
