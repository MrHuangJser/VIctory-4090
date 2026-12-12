# Async faults: submission order and DRED

[简体中文](../../../journal/stability/async-dred.md) · [Docs](../../README.md) · [Journal](../README.md)

[Original order](../timeline.md) · [Previous: Streaming crashes: acceleration structures and descriptors](device-removed.md) · [Next: Native 1440p baselines and research methods](../performance/first-baselines.md)

These are historical findings from 2026. IDs preserve source order; wave names recur. Expand an entry to check the original evidence, including superseded interpretations.

<a id="j011"></a>

## J011 · M5.6 · Deferred slots and null views

Compare 213538 with 214900. Fix SLOT_STRIDES publication and typed null SRVs. Per-list synchronisation makes these diagnostic frame rates unrepresentative.

M5.6 · [中文记录](../../../journal/stability/async-dred.md#j011)

<a id="source-j011"></a>

<details>
<summary>J011 · Original field notes (historical, not current defaults)</summary>

## Milestone 5.6: Post-M5.5 Cross-Log Forensics (`213538` Clean vs `214900` Fault), Deferred `SLOT_STRIDES` / Typed Null SRV Fixes & Full Pre/Post-List WBI Isolation

### Problem & Evidence
- Two live runs tested Milestone 5.5 (`VICTORY_HW_RT=1`, `VICTORY_WBI_TRACE=1`, without `VICTORY_WBI_SYNC`):
  - **`victory-nvidia-20261202-213538.log` (`8m24s`)**: Exited cleanly on user window close (`0` crashes, `0` pipeline failures). Notably, only 1 of the 25 shaders common to `L701109` (`200730`) and `L870467` (`214900`) ever bound in this session, and the two late-binding hair compute shaders were never bound.
  - **`victory-nvidia-20261202-214900.log` (`2m24s`)**: Still hit `0x887A0005` (`DXGI_ERROR_DEVICE_REMOVED`) `315 ms` after first bind of the same two hair compute pipelines (with `#47:L870467` inside the failed 52-list submission).
- Intersecting `L701109` (`200730`, 32 CS) and `L870467` (`214900`, 27 CS) showed 25 common compute shaders: **23 of the 25 ran cleanly for `1.5-5` minutes (`1,000-1,400` frames) prior to crashing**, leaving only the two newly bound hair compute shaders as shared immediate precursors across all 6 crash logs (`131941`, `133334`, `180617`, `191824`, `200730`, `214900`), executing for `0.31-8.9 s` before removal.
- Auditing post-M5.5 translated DXIL for those hair shaders confirmed Milestone 5.5's `SLOT_STRIDES` CBV/raw guards emitted properly, **but revealed two remaining `raw_twins=false` descriptor bugs plus a critical WBI diagnostic blind spot**:
  1. **`mirror_inner` `SLOT_STRIDES` publication race & deferred-slot non-zero stride** (`crates/victory-gpu/src/descriptor/host.rs`): `note_buffer_inner` previously wrote `SLOT_STRIDES[index]` *before* `make_twinned` / `self.put(index)` (racing concurrent GPU shader reads) and left `SLOT_STRIDES[index]` **non-zero** even when `later == true` (`!for_draw && view.is_buffer()`) left a `null_for` stand-in in `self.at(index)`. Because one of the two hair compute shaders also reads a dynamically indexed `TypedBuffer<4xF32>` (`bufferLoad.f32`) gated on `SLOT_STRIDES[slot] & VIEW_STRIDE_BITS != 0`, a deferred or racing buffer slot could pass the shader guard while its hardware descriptor slot still held a null stand-in or old view.
  2. **Typed vs raw null buffer SRV mismatch** (`crates/victory-gpu/src/descriptor/host.rs`): `null_for` already distinguished typed vs raw null buffer UAVs, but unconditionally emitted a raw (`R32_TYPELESS | RAW`) null buffer SRV for all `View::Shader` / `View::Placed` buffer SRVs — including typed buffer SRVs.
  3. **`6/6` WBI `op_in == op_out` / `list_in == list_out` anomaly** (`crates/victory-gpu/src/host.rs`): In all 6 crash logs (`131941`, `133334`, `180617`, `191824`, `200730`, `214900`), `wbi::report()` recorded `op_in == op_out` and `list_in == list_out` (in `200730`, even with `VICTORY_WBI_SYNC=1`, `list_in` stayed on the prior `card_check` list and never updated to `L701109`). Without a pre-`ExecuteCommandLists` removal check, explicit per-list `list_tag` (`prelude` vs `title` vs `card_check`), per-list recorded `ops`, `hwrt::InitQueue` checks, and immediate D3D12 Debug Layer flush at removal time, a device removal triggered between lists (e.g. on another queue or host API call) could not be separated from an instant fault inside `lists[0]`.

### Fixes & Diagnostics Implemented
1. **Atomic Ordering & Deferred-Slot `SLOT_STRIDES` Fix** (`crates/victory-gpu/src/descriptor/host.rs`):
   - Added `publish_stride: bool` to `note_buffer_inner` returning `(stale, stride_word)` (keeping `note_buffer` publishing immediately for existing callers/tests).
   - Updated `mirror_inner` to zero `SLOT_STRIDES[index]` *before* overwriting the GPU descriptor slot and publish `stride_word` **strictly after** `self.put(index)` and **only when `kept.is_some()`** — so deferred (`later == true`) buffer slots remain tracked in `self.buffers` for materialization while keeping `SLOT_STRIDES[index] == 0` until `for_draw = true` places the real descriptor.
2. **Typed Buffer Null SRV Stand-In** (`crates/victory-gpu/src/descriptor/host.rs`):
   - Added `null_typed_buffer_view` (`DXGI_FORMAT_R32_UINT`, non-raw buffer SRV) and routed typed `View::Shader` / `View::Placed` buffer SRVs to it in `null_for`, matching the typed/raw split used for buffer UAVs.
3. **Zero-Ambiguity Pre/Post-List WBI Sync & Multi-Queue Removal Probes** (`crates/victory-gpu/src/host.rs`, `crates/victory-gpu/src/hwrt.rs`):
   - Added `wbi::before_list` (`GetDeviceRemovedReason()` check immediately *before* `ExecuteCommandLists(&lists[i..i+1])`), explicit `list_tags` (`prelude(L...)`, `title(L...)`, `card_check`, `stamp_*`, `span_*`), per-list `HostList::wbi_ops` capture (up to 512 ordered ops under `VICTORY_WBI_SYNC=1`), and automatic `host.log_messages()` Debug Layer flush inside `wbi::before_list`, `wbi::after_list`, and `wbi::check_sync_point`.
   - Added `wbi::check_removed` / `wbi_check_host_removed` checks around `card_sync`, `relay_copy`, and `hwrt::InitQueue::init_empty_tlas` (`hwrt_init_before` / `hwrt_init_after`).

### Verification
- `cargo test --locked -p victory-gpu --features diagnostics --lib descriptor::host::tests`: `74/74` passed, including new regression test `deferred_buffer_mirror_keeps_stride_zero_until_materialized_and_typed_null_srv`.
- `cargo test --locked -p victory-gpu --features diagnostics --lib wbi`: `1/1` passed.
- `cargo test --locked -p victory-gpu --features diagnostics --lib hwrt::tests`: `8/8` passed on RTX 4090 D with Windows SDK `dxcompiler.dll`.
- `cargo clippy --locked -p victory-gpu --all-targets --no-deps` and `--all-features --no-deps`: `0` new warnings; `cargo build --locked --profile diag -p victory --features diagnostics` succeeded.
- **Live verification (`victory-nvidia-20261202-223732.log`, `5m54s`, `VICTORY_HW_RT=1`, `VICTORY_WBI_TRACE=1`, `VICTORY_WBI_SYNC=1`, `VICTORY_D3D12_DEBUG=1`, `VICTORY_LOG_SYNC=1`)**:
  - **0 crashes, clean window-close exit (`14:43:28.631Z`)** — `3,920` unique pipelines bound (`373` after `frame=7570`), peak HWRT `live_as=3,334` (`417 MiB`), `graveyard=0 MiB`, `0` HWRT warnings/errors, `buffer views left null = 0`, `raw view clamp = [0, 0, 0, 0]`.
  - **Controlled A/B vs `200730.log` (both with `VICTORY_WBI_SYNC=1`)**: All 6 previously suspect hair compute shaders bound at `frame=7570-7571` (`14:41:37`) and `frame=7714` (`14:42:11`) and executed cleanly for **`1m51s` (`452+` frames)** through user exit (whereas `200730.log`, also under `VICTORY_WBI_SYNC=1`, crashed `3.1 s` after binding them, and all 6 prior crashes died `0.31-8.9 s` after binding them).
  - **D3D12 Debug Layer audit (`23,785` messages)**: Confirmed `0` texture `id=1047` hazards (100% fixed; the only `52x` `id=1047` messages were all on one unnamed buffer across the 3 queues — the disjoint-slot WBI marker buffer itself) and `0` `card_check` `id=538` hazards (100% fixed). The only remaining `severity <= 1` messages were pre-existing `id=538` state transitions (`DrawInstanced` depth-read `0xC0` vs `0x20` and `CopyBufferRegion` `COPY_DEST` vs `COPY_SOURCE` on card buffers); `0` RT, descriptor, UAV/SRV, or corruption errors occurred.
  - Frame rate was `~5.0-5.9 FPS` solely due to synchronous per-list GPU fence waits (`VICTORY_WBI_SYNC=1`), full D3D12 Debug Layer validation, and synchronous log flushes.
  - **Next verification**: Full-speed async run (`225415.log`) is documented in Milestone 5.7 below.

---

</details>

<a id="j012"></a>

## J012 · M5.7 · Delayed async fault reports

Across six faults the submission reporting a failed Signal was not necessarily the culprit. Record WBI earlier and retain adjacent submissions.

M5.7 · [中文记录](../../../journal/stability/async-dred.md#j012)

<a id="source-j012"></a>

<details>
<summary>J012 · Original field notes (historical, not current defaults)</summary>

## Milestone 5.7: Full-Speed Async Crash Forensics (`225415.log`), Eliminated Hypotheses & Submission-Order WBI Upgrade

### Problem & Evidence
- **`victory-nvidia-20261202-225415.log` (`1m29s`, `12.5-14.5 FPS`, `VICTORY_HW_RT=1`, `VICTORY_WBI_TRACE=1`, `WBI_SYNC=0`)**:
  - Still hit `0x887A0005` (`DXGI_ERROR_DEVICE_REMOVED`) at `frame=12837` (`14:55:43.960944Z`), proving the crash was **not** eliminated by Milestone 5.5/5.6 and that `223732.log` (`5m54s`, `5 FPS`, stopped at `frame=8022`) had not yet reached the dense streaming progression (`frame=12837-14557`) where the fault triggers.
- **Key Hypotheses Eliminated by `225415.log` & Cross-Log Audit (17 post-M5.3 runs)**:
  1. **Hair compute shaders (`b2b782b5d732607d` / `5da83868971acee9`) ruled out**: Both bound at `frame=12517-12519` (`14:55:20.910Z`) and executed cleanly at full speed for **`23.0 s` (`258+` frames)** before the crash; the failed 46-list submission (`#0:L412042..#45:L412278`) contained no hair compute shaders at all.
  2. **Individual large compute shader hashes ruled out**: `a2d880ad5dea1f45` and `b7a7fb5ba5934a89` (which bound 3-12 ms before the `200730`/`214900` crashes) bound at `14:55:20.229Z` in `225415.log` and ran cleanly for `23.7 s`; `380028daa2706e89`/`75cbdae3b2da61bf` (37 ms before `225415` crash) ran cleanly for 17 s in `223732.log`.
  3. **HWRT `live_as == 4096` cap & `HostAs` drop/retire timing ruled out**: Clean `010236.log` reached `peak_as=4,185` (`665 MiB`, `14,869` recipes, `5,237` instances); code audit of `crates/victory-gpu/src/hwrt.rs` confirmed `HostAs::drop` routes through `retire_resource`, and `host::STARTED` increments at `host.rs:9938` prior to `list.run_deferred` (`SlotCommit::commit`).
  4. **DLSS Frame Generation & `VICTORY_WBI_TRACE=1` ruled out**: Prior logs (`122418`, `122630`, `131941`, `133334`) crashed identically with `FG=0` (and `122418`/`122630` with `WBI_TRACE=0` on `release`).
- **Diagnostic Root Causes of Previous WBI Blind Spots**:
  1. `OP_RING` was only `16,384` entries (~1.5 frames) and `LIST_RING` only `1,024`, so under async flight (`13` submissions in flight), `op_in=6537024` / `op_out=6537038` in `225415.log` were overwritten before `wbi::report()` ran.
  2. `recent_lists` printed **record-order** `list_seq` neighbors (`L412034..L412046`), which are scrambled by concurrent `VICTORY_THIN=1` worker threads and do not show what actually executed right after `L412040` on the GPU.
  3. In all 6 async crashes (`131941`, `133334`, `180617`, `191824`, `214900`, `225415`), `wbi::log_failed_runs` logged the submission whose `queue.Signal()` failed `2-24 ms` *after* the GPU was already dead (`no shared/upload buffer 0x887A0005` fired earlier); meanwhile per-list `VICTORY_WBI_SYNC=1` forced ~210 GPU waits/frame (`2.8-5 FPS`), making long progression runs impractically slow.

### Diagnostics Implemented (`crates/victory-gpu/src/host.rs`)
- **Expanded Rings & Submission-Order `EXEC_RING`**:
  - Increased `OP_RING` to `262,144` (`1 << 18`) and `LIST_RING` to `16,384` (`1 << 14`) so `op_in`/`op_out` are never evicted under async flights.
  - Added `EXEC_RING` (`8,192` entries) tracking true GPU execution order `(exec_seq, sub_num, list_seq, tag)` across `submit`, `send_published`, `sync_submit`, `card_sync`, `card_check` (`CardPlan::check_wbi`), `prelude`, `Present` (`before_present`/`after_present`), and `hwrt_init`, plus `last_completed_exec` sampled from `flush_fence` and formatted via `wbi::format_exec_order`.
- **Fast Per-Submission `VICTORY_WBI_SYNC=submit` Mode & Always-On Zero-Cost Boundary Checks**:
  - Added `WbiSync::{Off, Submit, List}` (`VICTORY_WBI_SYNC=submit` / `2` waits **once per submission** — ~17/frame instead of ~210/frame — and keeps `ExecuteCommandLists` batched by `cuts` for playable speed).
  - Enabled zero-cost `GetDeviceRemovedReason()` checks whenever `VICTORY_WBI_TRACE=1` (even without `WBI_SYNC`) at `before_submit`, `after_submit`, `before_card_sync`, `card_sync`, `after_relay_copy`, `mapped_before`/`mapped_after`, `hwrt_init_before`/`hwrt_init_after`, and `before_present`/`after_present`.

### Verification
- `cargo test --locked -p victory-gpu --features diagnostics --lib wbi`: passed (including new `format_exec_order` assertions).
- `cargo clippy --locked -p victory-gpu --all-targets --no-deps` and `--all-features --no-deps`: `0` new warnings; `target\diag\victory.exe` rebuilt cleanly.

---

</details>

<a id="j013"></a>

## J013 · M5.8 · Inspect the gap between submissions

Run 233049 narrowed the failure to an idle direct queue. Use cross-thread STAGE_RING markers to separate CPU preparation, asynchronous work and execution.

M5.8 · [中文记录](../../../journal/stability/async-dred.md#j013)

<a id="source-j013"></a>

<details>
<summary>J013 · Original field notes (historical, not current defaults)</summary>

## Milestone 5.8: Breakthrough in `233049.log` (`WBI_SYNC=submit`) — Device Removed *Between* Submissions While Direct Queue Is Idle, Plus Cross-Thread `STAGE_RING` Probes

### Breakthrough Findings (`victory-nvidia-20261202-233049.log`, `2m15s`, `7.1 FPS`, `VICTORY_WBI_TRACE=1`, `VICTORY_WBI_SYNC=submit`)
- **The GPU died *between* submissions, NOT during a title shader list**:
  - `S33230` (`E324284..E324290`, ending in `L453237 [card_check]`) finished **100% cleanly on the GPU**: `exec_fence=324290`, `op_in == op_out == 8557100`, `list_in == list_out == 453237`, and `wbi::after_submit(S33230)` waited on `flush_fence` and observed `GetDeviceRemovedReason() == S_OK`.
  - Before `S33231` (`#0:L452691`, 14 compute pipelines) had even submitted `card_sync` (`L453279`) or `L452691` to `self.queue`, `wbi::check_removed(&self.device, "before_card_sync")` fired first (`15:33:03.794780Z`, `E324291`) with **`GetDeviceRemovedReason() == 0x887A0005` (`DXGI_ERROR_DEVICE_REMOVED`)** — ahead of `no shared buffer` (`03.794922Z`), `no upload buffer` (`03.794944Z`), and `dlfgPresent` (`03.796440Z`).
  - At that exact boundary (`15:33:03.794780Z`):
    - `self.queue` (`DIRECT`): 100% idle (`E324290` completed).
    - `relay_copy`: 100% idle (`7304/7304`, `#7304` finished before `E324284`; `#7305` started only after `E324291`).
    - `hwrt::InitQueue`: did not run (`hwrt_init_before`/`after` absent from `EXEC_RING`).
    - `present_planes`: did not run (`before_present`/`after_present` absent after `E324284`; last Present was 76 ms earlier).
    - `tiles` (`UpdateTileMappings`), `alias_rt`, `upq`, `awake`, `upcheck`, `gpudetile`: inactive / never ran in `233049.log`.
    - `pipeline library`: idle for 872 ms; `sweep()`: idle for 228 ms.
    - Windows Event Viewer (`System`, `Application`, `WerKernel`, `WER-Diag`): **0 `nvlddmkm` / `Display 4101` TDR events** around `23:33:03`.
- **Cross-Log Verification (21 crash logs from `2026-11-30` to `2026-12-02`)**:
  - `18/20` crash logs that emitted `when the host device went:` reported **`the submitting thread was preparing a submission (nothing of ours was running on the card)`** (and `20261201-202650.log` reported `between submissions (nothing of ours was running on the card)`).
  - `10` of the crashes ran with `VICTORY_FRAMEGEN` unset (`framegen=false`), confirming DLSS Frame Generation is not the root cause.
  - This explains the previously puzzling invariants across all WBI crash logs (`op_in == op_out`, `list_in == list_out`, DRED `PageFaultVA == 0`, empty DRED breadcrumbs, no TDR 4101): **every prior "failed submission" was merely the next submission discovering a device already removed between `after_submit(S_prev)` and `before_card_sync(S_next)`**.
- **Remaining Candidate Buckets Narrowed to Exact Inter-Submission Window**:
  1. **`texture/ahead.rs` (`tex_ahead_0` / `tex_ahead_1`, `VICTORY_UPLOAD_AHEAD=1`)**: active in `21/21` crash logs (~170 submissions/s on a shared `COPY` queue across two background threads), previously lacked `GetDeviceRemovedReason()` checks, and `wbi_copy_begin`/`end` had no DMA ordering barrier against `CopyTextureRegion` (so 4-byte `copy_end` can complete and show `in == out` even if `CopyTextureRegion` faults).
  2. **CPU-side D3D12 API calls inside `Host::submit(S_next)` before `before_card_sync` or on concurrent worker threads** (`card_steps`, `run_deferred`, `hwrt::publish_tlas`/`publish_blas_batch`, `card_take`, `card_record`, `CreateCommittedResource`, `MakeResident`, `host::mapped`, `with_copy_queue_sync`).

### Diagnostics Implemented
- **`crates/victory-gpu/src/host.rs`**:
  - Added cross-thread `STAGE_RING` (`128` entries storing `(seq, us, tid, stage, detail, ok)`) inside `WbiTracker` plus `wbi::probe`, `wbi::probe_detail`, `wbi::format_stages`, and `wbi_probe_host_detail`; `wbi::report()` now appends chronological `stage_trace` with microsecond deltas (`-NNNus [tid=...] stage (detail) OK|REMOVED`) alongside `exec_order`.
  - Instrumented every inter-submission sub-step and async queue with zero-GPU-sync `GetDeviceRemovedReason()` probes: `submit_enter`, `submit_after_card_steps`, `submit_after_settle`, `submit_after_sweep`, `submit_after_watch`, `submit_after_refresh_front`, `submit_after_run_deferred`, `submit_after_flush`, `submit_after_snapshots`, `card_before_enter`, `card_take_after`, `card_record_after_reset`, `card_record_after_own`, `card_record_after_close`, `before_card_sync`, `card_sync`, `submit_after_card_before`, `submit_after_heaps`, `before_submit`, `after_submit`, `submit_after_signal`, `relay_copy_before`/`after_relay_copy`, `relay_direct_before`/`after_relay_direct`, `card_back_before`/`card_back_after`, `mapped_before`/`mapped_after`, `copy_sync_before`/`copy_sync_after`, `make_resident_before`/`make_resident_after`, plus `create_readback_err` / `create_upload_err` / `create_shared_err`.
- **`crates/victory-gpu/src/texture/ahead.rs`**:
  - Added `tex_ahead_before` (worker id, job count, total bytes, first texture pointer), `tex_ahead_after`, and `tex_ahead_err` probes around `Worker::copy` (`ExecuteCommandLists` + `SetEventOnCompletion`).
- **`crates/victory-gpu/src/hwrt.rs`**:
  - Added `hwrt_create_buf_err`, `hwrt_publish_tlas`, and `hwrt_publish_blas` probes (in addition to existing `hwrt_init_before`/`after`).

### Verification
- `cargo test --locked -p victory-gpu --features diagnostics --lib wbi`: passed (including new `format_stages` chronological wrap-around & delta assertions).
- `cargo clippy --locked -p victory-gpu --all-targets --no-deps` and `--all-features --no-deps`: `0` new warnings.
- `cargo build --locked --profile diag -p victory --features diagnostics`: succeeded (`target\diag\victory.exe` updated).

---

</details>

<a id="j014"></a>

## J014 · M5.9 · Cross-thread timeline

Markers in 000826 put a roughly 4.42 ms wait in card_sync. Name default buffers so DRED addresses can be traced to resource lifetimes.

M5.9 · [中文记录](../../../journal/stability/async-dred.md#j014)

<a id="source-j014"></a>

<details>
<summary>J014 · Original field notes (historical, not current defaults)</summary>

## Milestone 5.9: `000826.log` Cross-Thread `STAGE_RING` Capture — All Async Queues 100% Eliminated, `card_sync` 4.42 ms Stall Without Writing `list_in`, Plus DRED Page-Fault / HWRT VA Book Coverage

### Key Findings (`victory-nvidia-20261203-000826.log`, `98 s`, `11.1 FPS`, `VICTORY_WBI_TRACE=1`, `VICTORY_WBI_SYNC=submit`, `STAGE_RING` Active)
- **Every auxiliary async queue in the process is now 100% eliminated** (confirmed by chronological `stage_trace` and full `CreateCommandQueue`/`ExecuteCommandLists` codebase audit):
  - `tex_ahead_0` / `tex_ahead_1` (`VICTORY_UPLOAD_AHEAD=1`): `0` invocations in the last 10+ ms (`13562/13562`, `12872/12872`, absent from `stage_trace`).
  - `relay_copy`: `0` invocations in the last 10+ ms (`5145/5145`, absent from `stage_trace`).
  - `hwrt::InitQueue`: did not run (`0` entries).
  - `Present` / `Streamline` (`DLFG`): last `presentCommon` was 50 ms earlier (and 3 earlier crashes had `framegen=false`).
  - `tiles`, `alias_rt`, `upq`, `awake`, `upcheck`, `gpudetile`, `stamps`, `inplace::Rig`: inactive / test-only; `pipeline library` idle 185 ms; `sweep` idle 713 ms.
  - Windows Event Log (`System` & `Application`): `0` `nvlddmkm` / `Display 4101` TDR events around the crash.
- **Exact Microsecond Timeline of the Crash (`000826.log`, `STAGE_RING`)**:
  - `-9999 us .. -9626 us`: `S47307` (`L462839`, 18 compute pipelines) executed on `self.queue` and completed cleanly in `373 us` (`exec_fence=363658`, `list_in == list_out == 462839`, `GetDeviceRemovedReason() == S_OK`).
  - `-9060 us .. -4629 us`: `S47308` (`46` lists) prepared through `card_before_enter`, `card_take_after (dirty=11 decl=31 own=true)`, `card_record_after_reset`, `card_record_after_own`, `card_record_after_close`, and `before_card_sync` — **all `S_OK`**.
  - `-4629 us`: `tid=33872` executed `card_sync` (`L463534`, `E363660`) on `self.queue` and blocked in `wait_flush_fence(363660)`.
  - `-4569 us .. -2072 us` (`2.56 ms` *after* `card_sync` was submitted): `card_sync` (normally `~0.12 ms`) still had not finished, while `VICTORY_THIN` worker threads (`tid=25420`, `tid=30352`, `tid=1156`) completed `11` total `MakeResident` + `mapped` (`ASIDE` `COPY` queue) cycles over the preceding 8 ms and still observed `GetDeviceRemovedReason() == S_OK` at `-2072 us`.
  - `-209 us` (`4.42 ms` after submitting `card_sync`): `wait_flush_fence(363660)` woke up and `card_sync` (`E363660`) returned **`0x887A0005` (`DXGI_ERROR_DEVICE_REMOVED`)**, yet **`list_in` stayed on `L462839` (`S47307`) and never wrote `L463534`**, and `exec_fence` stayed at `363658/363660`.
- **Cross-Check Across All 3 Synchronous `WBI_SYNC` Crashes (`200730`, `233049`, `000826`) & `223732.log` (`D3D12_DEBUG=1`)**:
  - In all 3 synchronous `WBI_SYNC` crashes (`200730` at `L701109` after `card_check`, `233049` at `before_card_sync` before any list submitted, `000826` at `card_sync` after 4.42 ms stall), **no new command list on `self.queue` ever retired its command-#0 `list_in` marker**; `000826.log` lacked `VICTORY_D3D12_DRED=light` (`no breadcrumbs (0x887A0004)`), and `hwrt.rs` had never named or registered its GPU buffers in `book::made`.
  - Audit of `223732.log` (`VICTORY_D3D12_DEBUG=1`, 6 min clean, `6,000` TLAS builds, `13,579` BLAS builds, `55,069` BLAS refits, `267` `>= 55 KB` compute first binds) confirmed **0 HWRT/DXR validation errors** and **0 descriptor/corruption errors**, and ruled out VRAM/RAM exhaustion (`223732.log` used more VRAM `16,716 MB` and private RAM `33,985 MB` without crashing).

### Diagnostics Implemented (DRED + HWRT VA Book + Caller-Tagged `MakeResident`)
- **`crates/victory-gpu/src/hwrt.rs`**:
  - Added `label` parameter to `create_default_buffer` and wired `crate::host::name(...)` (which automatically registers GPU VAs in `crate::book::made` when `VICTORY_D3D12_DRED` is set) across every HWRT resource: BLAS, TLAS, empty TLAS, scratch, instances, `seen`, `postbuild`, `stats`, `stats_rb`, `sample_readback`, `cached_meshlet_ib`, and `InitQueue` scratch/list.
- **`crates/victory-gpu/src/host.rs` & `crates/victory-gpu/src/host/send.rs`**:
  - Updated `Host::removal_data` to explicitly log `page fault VA=0` or `GetPageFaultAllocationOutput1` errors (instead of silently omitting them) and attach command-list debug names to every DRED breadcrumb progress node.
  - Wired immediate `h.removal_data(&[])` (DRED `PageFaultVA` + `book::at_loss(va)` + `shadow::near` + `near_heaps` + `GetAutoBreadcrumbsOutput`) directly into all `wbi` first-removal logs (`probe_detail`, `before_submit`, `after_submit`, `before_list`, `after_list`, `check_removed`, `check_sync_point`).
  - Split `Signal()` error vs `GetDeviceRemovedReason()` + `wait_us` + `fence_val` in `wbi::after_submit` and `wbi::check_sync_point`.
  - Added D3D12 debug names for `victory aside mapped copy`, `victory prelude list N`, `victory card_sync list`, `victory card_check list`, `victory card_back list`; registered `mapped_card_buffer` in `book::made`; enriched `make_resident_before`/`after` with resource dimension/size/flags (`buf=...` / `tex=...` / `heap=...`) and `card_record_after_close` with `own_bytes`.

### Verification
- Verified via `cargo clippy --locked -p victory-gpu --all-targets --no-deps`, `--all-features --no-deps`, `cargo test --locked -p victory-gpu --features diagnostics --lib wbi`, `cargo build --locked --profile diag -p victory --features diagnostics`, and `cargo xtask policy`.
- Next capture command (`VICTORY_D3D12_DRED=light` + `VICTORY_WBI_TRACE=1` + `VICTORY_WBI_SYNC=submit`, near full speed): immediately yields exact `PageFaultVA`, live/freed allocation name (including every HWRT BLAS/TLAS/scratch/IB), DRED breadcrumb op, and exact resource types behind the `make_resident` bursts.

---

</details>

<a id="j015"></a>

## J015 · M5.10 · Isolate probe overhead

The diag profile inherits release optimisation. Separate forced WBI waits, debug layers and log flushing before evaluating copy-queue preemption.

12-03 · [中文记录](../../../journal/stability/async-dred.md#j015)

<a id="source-j015"></a>

<details>
<summary>J015 · Original field notes (historical, not current defaults)</summary>

## Milestone 5.10: Instrumentation Audit, Release-Mode Probe Gating, and Upstream HWRT / Xid-109 Review (2026-12-03)

### Instrumentation & Release-Mode Audit
- **Prior `-Dred` evidence check**: Across all 5 earlier `-Dred` crash runs on this RTX 4090 D (`20261201-101237`, `105842`, `170806`, `182025`, `183425`), DRED already reported `PageFaultVA == 0` and empty `breadcrumbs (done/count, list) []`. Running another slow `VICTORY_WBI_SYNC=submit` + `VICTORY_D3D12_DRED=light` capture without addressing the NVIDIA Copy-queue preemption suspect below has low marginal yield (and `VICTORY_LOG_SYNC=1` is not automatically set when using `-More @{ VICTORY_D3D12_DRED='light' }` instead of `-Dred`).
- **Release vs `diag` build visibility**:
  - Plain `release` builds (`target\release\victory.exe`, last built `2026-12-02 02:48` before M5.4–M5.9) compile out `mod wbi` (`VICTORY_WBI_TRACE`/`VICTORY_WBI_SYNC`), `dred_on`/`dred_light`/`dred_faults`, `book`, and `debug!`/`trace!` (`crates/victory-core/src/logging.rs` caps `CAP = LevelFilter::INFO`), keeping only `INFO/WARN/ERROR` telemetry (`perf summary`, `hwrt perf`, `trail_on()` `when the host device went:`, `VICTORY_HW_RT_CHECK=1`).
  - `[profile.diag]` inherits `"release"` (`Cargo.toml:78-79`), so `diag` codegen is full release speed; the `7–11 FPS` drop in `233049`/`000826` came from `VICTORY_WBI_SYNC=submit` (~17 GPU fence waits/frame), not the `diag` profile itself.

### Upstream Review (`dakisback2/VIctory-Nvidia-Linux` & `Leslie-d-a/VIctory-NVIDIA-HWRT`)
- **`dakisback2/VIctory-Nvidia-Linux` (HEAD `f2617c2`, 2026-12-02)**:
  - **Top stability match (`f2617c2`: `fix(gpu): prevent Xid 109 via NORMAL Copy queues and safe HWRT BLAS lifetime`)**:
    - Downgraded all `D3D12_COMMAND_LIST_TYPE_COPY` queues (`relay_copying`, `aside` `mapped()`, `DemandPuller`) from `D3D12_COMMAND_QUEUE_PRIORITY_HIGH` to `D3D12_COMMAND_QUEUE_PRIORITY_NORMAL` because high-priority Copy queues trigger NVIDIA GR/DXR hardware context-switch preemption timeouts (`Xid 109` on Linux — matching our silent `0x887A0005` + `PageFaultVA=0` + empty breadcrumbs + `0` TDR `4101`).
    - Confirmed our local `crates/victory-gpu/src/host.rs:8961-8965` (`Host::relay_copying`) still creates `D3D12_COMMAND_LIST_TYPE_COPY` with `D3D12_COMMAND_QUEUE_PRIORITY_HIGH.0`, and `VICTORY_RELAY_COPY=1` was active in `15/15` recent crash logs.
    - Added `BLAS_POOL_REUSE_LAG = 128` (~3 frames minimum lag before reusing/freeing pooled BLAS buffers) and conservative LRU eviction (`>= 85%` VRAM, `1–1.5 GiB` target, `5 min` idle, gated on every live TLAS being rebuilt within that window).
  - **Coalesced `mapped()` & reduced `MakeResident` churn (`1583113`, `6b440b8`)**:
    - Upstream `hwrt` uses `D3D12_HEAP_FLAG_NONE` + power-of-2 `BlasPool` (`64 KiB–16 MiB`, `128 MiB` idle cap) instead of per-BLAS `CREATE_NOT_RESIDENT + MakeResident + mapped()`, and `host::mapped()` coalesces concurrent callers via batch tickets (directly addressing the 11 back-to-back `MakeResident + mapped()` convoys observed in `000826.log`).
  - **HWRT CPU/GPU optimizations (`b475d6c`, `3ef380d`, `1583113`, `9e23162`, `905f89a`, `6b440b8`)**:
    - Persistent versioned `TableRing` + incremental `O(k)` `TableDelta` BLAS remap table (85–95% TLAS reuse with zero `plane_upload` / WC `memcpy`).
    - Stage-scoped Enhanced Barriers (`ID3D12GraphicsCommandList7::Barrier`) for BLAS/TLAS builds instead of pipeline-wide legacy `UAV` barriers.
    - Batched `emit_postbuild_batch` (2 barriers/wave instead of `2N`), parallel BLAS `Quant24`/`MeshletIb`/`StdIbMax` pre-decode (`land::each_under`), cached `tlas_prebuild_info` buckets, and zero-alloc `geom_keys_match`.
    - Shader/RayQuery compiler speedups (`op_funcs` cache, `attrs` deduplication, VGPR recovery, `WrittenUavs`).
  - **Local fixes that must be preserved when porting**: Both upstreams still carry swapped DXIL `RayQuery` opcodes (`187`/`188` in `victory-shader/src/emit/shader.rs`), and lack our M5.3 `Committed*` getter guards, M5.4 `RayDesc` sanitization, inactive-descriptor `GeometryIndex()` preservation, submission-ordered BLAS/TLAS publishing, and M5.5/M5.6 NVIDIA `raw_twins=false` `VIEW_CONSTANT` / deferred `SLOT_STRIDES` fixes.
- **`Leslie-d-a/VIctory-NVIDIA-HWRT` (HEAD `c52656d9`, 2026-12-01)**:
  - No newer HWRT core changes beyond `93d25392` and `a204fb3b` (`5485daf7`, already integrated here). Minor non-RT CPU wins available for P3: lock-free `descriptor::host::keep_ref` hint (`810679f6`), per-thread descriptor shape cache + single-lock `copy_simple` (`05054212`), and `VICTORY_TEXTURE_HASH_EVERY=64` (`d7a926de`).

---

</details>

<a id="j016"></a>

## J016 · M5.11 · Stage stability and DXR changes

Address copy queues and lifetimes before changing HWRT builds. Verify enhanced barriers and the legacy fallback independently.

12-03 · [中文记录](../../../journal/stability/async-dred.md#j016)

<a id="source-j016"></a>

<details>
<summary>J016 · Original field notes (historical, not current defaults)</summary>

## Milestone 5.11: Porting Both Stability (Batch 1) and HWRT Performance (Batch 2) Upgrades While Preserving M5.1–M5.9 Fixes (2026-12-03)

### Batch 1: Stability Fixes (Xid-109-Class Copy Preemption, Coalesced `mapped()`, Pooled BLAS & Safe Idle Eviction)
- **`crates/victory-gpu/src/host.rs`**:
  - Downgraded `Host::relay_copying()` COPY queue priority from `D3D12_COMMAND_QUEUE_PRIORITY_HIGH` to `D3D12_COMMAND_QUEUE_PRIORITY_NORMAL` (eliminating the sole `PRIORITY_HIGH` queue in `victory-gpu`, matching `dakisback2/VIctory-Nvidia-Linux` `f2617c2` to prevent NVIDIA GR/DXR context-switch preemption timeouts).
  - Refactored `ensure_aside` (`D3D12_COMMAND_QUEUE_PRIORITY_NORMAL`) and implemented batch-ticket coalesced `mapped(device)` (`BATCH: (Mutex<BatchState>, Condvar)` + `FlushGuard`) so concurrent `VICTORY_THIN` worker threads share a single COPY queue fence round-trip instead of issuing serial `mapped()` bursts (`000826.log` showed 11 back-to-back calls in 8 ms). Preserved `wbi::check_removed_quiet` and `with_copy_queue_sync` probes.
  - Added batched `pub(crate) fn retire_resources(Vec<ID3D12Resource>)` and exposed `pub(crate) fn bury_lag() -> u64`.
- **`crates/victory-gpu/src/hwrt.rs`**:
  - Switched `create_default_buffer` and `cached_meshlet_ib` from `D3D12_HEAP_FLAG_CREATE_NOT_RESIDENT + MakeResident + mapped()` to plain `D3D12_HEAP_FLAG_NONE` (preserving `host::name` / `book::made` registration and WBI error probes).
  - Added power-of-2 `BlasPool` (`64 KiB ..= 16 MiB`, `BLAS_POOL_MAX_BYTES = 128 MiB`, `BLAS_POOL_REUSE_LAG = 128` submissions monotonic FIFO lag, VRAM pressure trimming to `32 MiB` at `>= 85%` usage) + `BVH_BYTES` / `BVH_POOL_BYTES` / `DECODED_IB_BYTES` atomic trackers.
  - Raised default `VICTORY_HW_RT_IDLE_S` from `30` s to `300` s (5 min), gated idle BLAS eviction on VRAM pressure (`>= 85%` / `1024–1536 MiB` BVH headroom) and live-TLAS age (`oldest_tlas_age < idle`, unless `VICTORY_HW_RT_IDLE_S` is explicitly set), and bounded `decoded_ibs` (`4096` / `32 MiB`) and `validated_ibs` (`8192`).

### Batch 2: HWRT CPU & GPU Performance Upgrades
- **`crates/victory-gpu/src/hwrt.rs`**:
  - **Persistent Versioned `TableRing` + Incremental `O(k)` `TableDelta`**: Replaced per-TLAS `plane_upload` allocation and full `submitted_blas_map` walk/WC `memcpy` with a 64-slot persistent `TableRing` (`TABLE_RING_MIN_CAP = 16,384` entries/slot) and a leaf-locked `TableDelta` updated under `submitted_blas_map.write()`. Unchanged `as_map_version` TLAS builds reuse the resident GPU slot with zero upload (`STATS[20]` `tbl_hits` vs `STATS[21]` `tbl_ups`); `REMAP_HLSL` (`cs_5_1` via built-in `D3DCompile`, zero `dxcompiler.dll` runtime dependency) reads `(table_base, table_mask)` from an 8-byte `list.scratch(16)` `g_meta` SRV written atomically at submission time, and gates `gs_matched`/`g_stats` atomics on log frames (`flags & 1`) while preserving `g_seen` (`flags & 2`) graveyard pruning.
  - **Stage-Scoped Enhanced Barriers (`VICTORY_HW_RT_ENHANCED_BARRIERS`, default on unless `0`)**: Probed `D3D12_FEATURE_DATA_D3D12_OPTIONS12::EnhancedBarriersSupported` + `ID3D12GraphicsCommandList7::Barrier`; uses `COMMON` initial state for `scratch`/`instances`/`seen`/`stats` and targeted `BUILD_RAYTRACING_ACCELERATION_STRUCTURE` / `COMPUTE_SHADING` / `COPY` / `SYNC_AS_READ` buffer & global barriers instead of pipeline-wide legacy `UAV` barriers (with full legacy fallback retained).
  - **Batched Postbuild Readbacks (`emit_postbuild_batch`)**: Enlarged `postbuild` buffer `4 KiB -> 64 KiB` (`4096` slots) and batched postbuild copies per BLAS wave (2 barriers per chunk instead of `2N`).
  - **Parallel BLAS Pre-Decode & Fast Quant24**: Swizzle-hoisted `decode_rockstar_quant24_vb` + `scan_std_ib_max` executed in parallel across `crate::land::each_under` when a batch has `>= 4` decode/scan jobs, strictly preserving `was_update_req` IB cache safety and `GeometryIndex()` inactive-descriptor parity.
  - **Refit & TLAS Prebuild Caching**: Added zero-alloc `geom_keys_match` on BLAS reuse/refit, power-of-2 stage upload rounding (`>= 64 KiB`), and monotonic `tlas_prebuild_bucket` caching (`64`-step `<= 256`, `256`-step above) for `GetRaytracingAccelerationStructurePrebuildInfo`.
  - **Preserved all local M5.1–M5.9 fixes**: DXIL `RayQuery` opcodes (`187`/`188`), M5.3 `Committed*` guards, M5.4 `RayDesc` sanitization, inactive-descriptor `GeometryIndex()` preservation, submission-ordered `submitted_blas_map`/`publish_tlas`, `pending_replaced_tlases` graveyard, `InitQueue` COMPUTE queue, and M5.5/M5.6 NVIDIA `raw_twins=false` `VIEW_CONSTANT` / deferred `SLOT_STRIDES`.

### Verification
- **Clippy**: `cargo clippy --locked -p victory-gpu --all-targets --no-deps` and `--all-features --no-deps`: `0` warnings/errors in `hwrt.rs` or modified `host.rs` code.
- **Unit & Live RTX 4090 D DXR 1.1 Tests** (4 new tests covering `tlas_table_cap_for` hysteresis, `tlas_prebuild_bucket`, `CachedBlasTable::apply_incremental` + `TableDelta` + `geom_keys_match`, `BlasPool` reuse lag/FIFO/cap/trim, and live `TableRing` hits + incremental update + batched postbuild + `RayQuery` tracing):
  - Default features: `cargo test --locked -p victory-gpu --lib hwrt`: `14 passed; 0 failed` (`0.62 s`).
  - D3D12 Debug Layer (`VICTORY_D3D12_DEBUG=1`, `--features diagnostics`, asserting `host.log_messages().is_none()`):
    - Enhanced Barriers ON (`enhanced_barriers=true`, `info_queue=true`): `14 passed; 0 failed` (`0` D3D12 Debug Layer errors).
    - Legacy fallback (`VICTORY_HW_RT_ENHANCED_BARRIERS=0`, `enhanced_barriers=false`, `info_queue=true`): `14 passed; 0 failed` (`0` D3D12 Debug Layer errors).
  - Host / WBI / Descriptor regression suite (`cargo test --locked -p victory-gpu --features diagnostics --lib -- wbi descriptor::host::tests host::tests`): `95 passed; 0 failed` (`1.03 s`).
- **Binaries Rebuilt**:
  - `cargo build --release --locked -p victory` -> `target\release\victory.exe` (`16,766,976` bytes).
  - `cargo build --locked --profile diag -p victory --features diagnostics` -> `target\diag\victory.exe` (`22,578,688` bytes).

---

</details>
