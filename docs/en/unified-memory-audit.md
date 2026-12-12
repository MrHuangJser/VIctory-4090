# Unified memory audit: why copies persist

[简体中文](../unified-memory-audit.md) · [Docs](README.md)

This audit asks how shared-memory semantics map to a discrete GPU. Establish visibility before reducing traffic. Eliminating a copy is not itself proof of correctness.

## Lifetime of a write

CPU writes first appear in process-visible pages. Upload changed ranges before submission. After a GPU write, a host copy can be newer than CPU pages. Readback and merging must preserve concurrent CPU writes. One pointer cannot represent all aliases.

## Check five assumptions

- **Lazy landing**: who reads next? Can CPU faults, aliases and remaps force completion?
- **Async submit**: did waits move to a later present, lock or page query?
- **Tiled memory**: compare live bytes with whole allocations and account for internal fragmentation.
- **Fewer write marks**: retain coverage for dynamic indexing and unknown ranges.
- **GPU detiling**: include simultaneous staging and destination memory, not just compute time.

## Where to measure

If submission is busy while the GPU idles, inspect page queries, descriptors and queue hand-off. Near budget limits inspect texture staging, views and idle pools. Distinguish translation cache from driver pipeline library on first compilation. Keep an independent control for each item.

## Reuse the audit, not the conclusions

The old 30 FPS target, source lines and memory thresholds belong to that revision. Continue with [CPU gaps](cpu-serial-gap-plan.md), [GPU stalls](gpu-low-frame-replay-plan.md), [memory trials](memory-optimization-test-plan.md) and [device data](findings.md).

<a id="evidence"></a>

<details>
<summary>Historical evidence · old instructions and estimates are not current guidance</summary>

| Plan | In this tree | Verdict |
|---|---|---|
| 1. Lazy copy-back on a read fault | Not built. Three partial stand-ins exist: write-combined copies never come back, in-place buffers, structure-builder arenas | The one missing piece, but the two projects that built it did not get a faster frame from it alone (3.3) |
| 2. No wait per submission | Built and on by default: flights, a relay thread that lands them, the present sent ahead | Done. Eight narrower waits remain (section 4) |
| 3. Buffers in video memory, tiled resources | Buffers' copies in video memory: on by default. Reserved textures level by level: written, off, and probably unreachable through a defect (5.1) | Half done |
| 4. Shaders without write marks | This tree never had them. It finds shader writes with a hash pass on the card | Does not apply |
| 5. Detiling on the card | Written and tested, off, and it uses more memory than the CPU path, not less (5.2) | Needs work before it helps |

| Cost | Figure | Source |
|---|---|---|
| Landing, per frame | "some 1,500 pieces of 64 KiB, 98 MB" fetched; "16 MB a frame put as dwords" | `land.rs:5-7`, `findings.md:24` |
| Landing on the RTX 5080 | copying back 5.2 ms, merging 1.6 ms, waiting 1.1 ms | `findings.md:215-217` |
| Landing on the laptop 5070 Ti | copying back 57-85 ms | `findings.md:123` |
| A settle for one small fill | 226-326 ms of a 400 ms frame | `findings.md:125` |
| Asking the write watch | 5 ms of a 55 ms frame | `findings.md:17` |
| Title bytes under shader writes | 4-7 ms | `findings.md:43` |

| Title memory | Host copy | Shaders read and write | CPU side | Shader writes come back |
|---|---|---|---|---|
| A buffer, room on the card | Two sides | Card memory | System memory, same size | Hash pass, fetch, merge |
| A buffer, no room | One side | System memory, across the bus | The same buffer | Snapshot, compare, merge |
| Write-combined, 1 MiB or more (launchers) | Two sides | Card memory | System memory | Never (`VICTORY_WC_NO_BACK`) |
| Outside any buffer | A 4 MiB window, L0; a card side within 9 % of the budget | System memory mostly | The same buffer | Shaders write none |
| Structure-builder arenas | 64 MiB title + 64 MiB L0 + 64 MiB card | Card memory | System memory | "stay on the card" (`memory.rs:45-48`) |
| In place (`VICTORY_INPLACE`, off) | None: title memory opened as a heap | System memory, across the bus | Title memory itself | Nothing to move |

| Where the buffer lies | Shaders read | Shaders store | CPU copies in | CPU copies out |
|---|---|---|---|---|
| The PC's memory (a host copy, pool L0) | 32 GB/s | 2.0 GB/s | 31 GB/s | 10 GB/s |
| The card's memory | 932 GB/s | 300 GB/s | | |
| Card memory the CPU maps (`GPU_UPLOAD`) | 937 GB/s | 301 GB/s | 32 GB/s | 0.09 GB/s |

| Route | Removes | Costs | Evidence | Fits |
|---|---|---|---|---|
| A. Title memory opened in place | Copies, snapshots, compares, landing for that memory | Every shader access crosses the bus; pages locked; the title cannot free or protect them (error 87); section pool is `SEC_RESERVE` and refused | 43.7 ms against 29 to 39 (3102) | Hosts with one pool; memory that would stay in system memory anyway |
| B. An image in video memory, kept coherent | The bus on the card's side | Two or three copies; the bridge itself stays | The base of this tree; 3102; `shadow.rs:180-187` | Discrete NVIDIA cards with room |
| C. One side, in card memory the CPU maps (`GPU_UPLOAD`) | The system-memory side and the send | CPU reads of it cross the bus a few bytes at a time; needs a resizable BAR and driver support | Written here (`VICTORY_WC_BAR`, `VICTORY_WINDOWS_BAR_MB`), both off, no result recorded | What the CPU writes and does not read |
| D. One 4 GiB tiled buffer per window, tiles given as the title commits | Per-buffer copies and their bookkeeping | Tiled buffers cannot be mapped; uploads through a staging ring; aliasing needs tile sharing | Another layer's design, menus only on this title (407, itsRevela) | A rewrite, not a step |
| E. Never bring back, or bring back on touch | Fetch, merge, their threads | Stale reads where the guess is wrong; faults where it is right | 3118 (null), 2583 (counts), `shadow.rs:2507` (near-black cutscenes) | By class first, by fault where measured |

| Wait | For | Trigger |
|---|---|---|
| A step reads title memory flights may write | The flights that declared it | Card steps refused the step (`host.rs:6179-6188`) |
| A title copy done by code of ours | Everything in the air | `Step::Run` (`host.rs:3550`, `6190`) |
| A refresh under flights' writes | Declaring flights, three tries, then everything | Memory not watched, or more than 4,096 runs (`host.rs:6098-6113`, `3614`) |
| 256 host lists in the air | Until fewer | `VICTORY_LATE_WAIT_LISTS` (`host.rs:5867`) |
| The sweep of idle objects | Everything, every 1.5 s | `host.rs:6243` |
| A wait for a memory value | Everything | `settle_now(WHY_VALUE)` (`host.rs:3731-3736`) |
| The heaps' records | One thread's round, 2.7 to 5.8 ms a frame | `host.rs:6395`, `heap_marks.rs:8` |
| Dynamic descriptor slots run out | Everything | `draw.rs:2243`, `2317`, `4652` |

| Pool | Size | Given back |
|---|---|---|
| Command allocators | No formula; "never gives back the memory" (`host.rs:1449`); 512 idle lists and 256 preludes pooled; 9 GB on the 64 GB PC | Only with `VICTORY_ALLOCATOR_TRIM=1`, off in code, set by the launchers |
| Windows over title memory | 4 MiB each; 3.3 GB held where 1.6 GB was asked for | After 2 to 300 s idle |
| CPU sides of carded copies | The copy's size again | With the copy |
| Snapshots of uncarded copies | The whole copy; pool to 512 MiB | Pool |
| Texture staging | The texture's size, in 64 MiB blocks | After 2 to 300 s idle |
| List scratch and upload pools | Spares to 1 GiB (128 MiB on 32 GB); 1,024 MiB per kind, two kinds | Under pressure only |
| Buffers made ahead | 4,096 x 64 KiB in system memory, the same on the card | Never |
| Upload arenas | 4 MiB each, "lives as long as the process" | Never |

| What | Where | Shown by |
|---|---|---|
| A texture asked for without memory is reserved, not cut from the pool | `resource.rs` `host_texture_as` | A test that failed on the RTX 5080 before and passes after |
| Ray tracing on and off have keys of their own in the shader cache | `shader_cache.rs` `build`; `victory_shader::emit::bvh_miss` | A test over five settings, each in a process of its own |
| Six switches of the translator are in the key while set; a new one cannot be forgotten | `shader_cache.rs` | Two tests. The second found three of the six by itself, on `923e38c`: `VICTORY_HDR_CLAMP`, `VICTORY_DEFRAG`, `VICTORY_SAMPLED_MARKS` |
| The fallbacks of a present let go of the lock they hold | `host.rs` `present_planes` | By reading (below) |
| A free lets go of what is in place there | `watch.rs` `title_memory_freed`; `inplace.rs`, `port.rs` | The crate's tests still pass; no test of its own (below) |
| The bus bench | `host/bus.rs` | Its figures, 3.3 |
| Stale comments | `host.rs`, `shadow.rs`, `watch.rs`, `tiles.rs` | |

| Crate | Passed | Failed | Ignored |
|---|---|---|---|
| victory (unit) | 28 | 0 | 0 |
| victory (`tests/census.rs`) | 0 | 2 | 0 |
| victory-core | 16 | 0 | 0 |
| victory-formats | 47 | 0 | 5 |
| victory-game | 4 | 0 | 0 |
| victory-gpu | 477 | 0 | 37 |
| victory-hle | 192 | 0 | 3 |
| victory-loader (unit) | not run | | |
| victory-loader (integration) | 3 | 0 | 0 |
| victory-pe | 36 | 0 | 0 |
| victory-pipeline | 7 | 0 | 0 |
| victory-shader | 336 | 0 | 6 |
| xtask | not run | | |

| Texture | Detile on the PC | Plain copy | blake3 |
|---|---|---|---|
| 2048x2048 format 98, 5.6 MB | 0.42 ms (13.4 GB/s) | 0.24 ms (23.7 GB/s) | 0.51 ms (11.1 GB/s) |
| 2048x2048 format 71, 2.8 MB | 0.22 ms (12.7 GB/s) | 0.12 ms (24.0 GB/s) | 0.26 ms (11.1 GB/s) |
| 1024x1024 format 28, 5.6 MB | 0.55 ms (10.3 GB/s) | 0.23 ms (24.1 GB/s) | 0.51 ms (11.0 GB/s) |

| Way | Card | Recording |
|---|---|---|
| Clamped one at a time | 13.41 ms (4.19 us a draw) | 2.83 ms |
| Windows of 32 | 0.66 ms (0.21 us a draw) | 0.28 ms |
| One at a time, arguments in card memory | 10.86 ms | 2.80 ms |
| Windows of 32, arguments in card memory | 0.55 ms | 0.28 ms |

| Where the buffer lies | Shaders read | Shaders store | CPU copies in | CPU copies out |
|---|---|---|---|---|
| The PC's memory (`shared_buffer`, pool L0) | 32.2 GB/s | 2.0 GB/s | 30.8 GB/s | 10.1 GB/s |
| The card's memory (`uav_buffer`) | 931.7 GB/s | 300.1 GB/s | | |
| Card memory the CPU maps (`mapped_card_buffer`) | 940.0 GB/s | 300.1 GB/s | 31.8 GB/s | 0.09 GB/s |

| Step | Result |
|---|---|
| `cargo clippy --workspace --all-targets --locked -- -D warnings` | passes |
| the same with `--all-features` | passes |
| `cargo test --workspace --locked` | every test passes but one: `xtask` `repository_passes_policy` |

| Crate | Passed | Failed | Ignored |
|---|---|---|---|
| victory | 29 and 2 | 0 | 0 |
| victory-core | 16 | 0 | 0 |
| victory-formats | 57 | 0 | 5 |
| victory-game | 4 | 0 | 0 |
| victory-gpu | 554 | 0 | 44 |
| victory-hle | 200 | 0 | 3 |
| victory-loader | 46 and 3 | 0 | 0 |
| victory-pe | 36 | 0 | 0 |
| victory-pipeline | 7 | 0 | 0 |
| victory-shader | 348 | 0 | 8 |
| xtask | 6 | 1 | 0 |

</details>
