# 2026-12-19 · Guarded refresh, GPU waits and texture publication

[简体中文](../../../journal/performance/2026-12-19-guarded-refresh.md) · [Engineering journal](../README.md)

## Investigating a frame drop during a turn

A driving replay on an RTX 5080 at PCIe 5.0 ×8 used 1440p output, DLSS Performance and a 30 base FPS cap. Refresh time peaked at 29.1 ms during a turn. This was a per-frame average in a one-second summary. A separate 45-second trace recorded parallel refresh tasks of at least 128 KiB taking at least 750 µs. One 384 KiB task in the page comparison branch took 43.387 ms. The slowest landing and other tasks took 4.796 and 4.149 ms respectively. No plain copy crossed the reporting threshold. Tasks can overlap and elapsed times include preemption, so the trace alone cannot predict frame time savings.

## Changes and regression evidence

- `Shadow::nothing_new_raw` checks overlapping GPU writes even on stripe and sub-span cache hits. The test models a write published before cache invalidation. Previously a query with a one-byte overlap could reuse the stamp. It now requires a recheck while a disjoint neighbor still hits.
- `diff_copy_into` bridges a one-page gap only if this scan checked it. A test with two scans previously expanded 12 KiB into 16 KiB by including an unchecked page. It now emits two ranges. Reverse scans preserve earlier ranges and contiguous pages still merge. A partial update before a fault retains its dirty indication on fallback.
- `read_refresh_page` skips redundant subdivisions of a fragment inside a single page. If the first read fails during a mapping change, it retries once immediately and zeroes only the fragment on failure. It never waits for the global mapping epoch to become even. The general remap helper can wait up to a second per poll cycle and is unsuitable here. Soft views and diagnostic builds retain the original read path.
- `wait_host_fence` uses the existing checked wait to skip event registration when the target has already been reached. Pending targets retain the watchdog, device removal and completion checks. A manual-reset event test exercises both equal and past targets. See [D3D12 completion values](https://learn.microsoft.com/en-us/windows/win32/api/d3d12/nf-d3d12-id3d12fence-getcompletedvalue) and [event registration](https://learn.microsoft.com/en-us/windows/win32/api/d3d12/nf-d3d12-id3d12fence-seteventoncompletion).
- Background upload callbacks enqueue descriptor updates before publishing `DONE`. Previously the callback could already observe `DONE`, allowing resource-specific waits to return early. Queued uploads needed by waiting lists form separate batches, preserving FIFO within each class. Waking workers and entering a coalescing wait use the same queue mutex. Already submitted GPU work completes normally.

## Verification

Run on Windows. The second command runs the manual microbenchmark.

```text
cargo test -p victory-gpu --locked --lib -- --test-threads=1
cargo test -p victory-gpu --locked --lib guarded_sparse_micro -- --ignored --nocapture --test-threads=1
```

The test build ran seven alternating trials per variant. Each trial warmed up ten times and measured 101 scans of 96 contiguous 4 KiB pages. The table reports medians of per-trial P50 and P95. This microbenchmark isolates the refresh path and cannot predict gameplay FPS.

| 384 KiB scan | Previous P50 / P95 (µs) | Updated P50 / P95 (µs) |
| --- | ---: | ---: |
| Reserved, uncommitted | 674.2 / 707.5 | 338.8 / 353.8 |
| Mapped, identical contents | 5.4 / 5.6 | 5.4 / 5.9 |

The mapped control shows no consistent gain. A causal link between these conditions and road shadow artifacts remains unconfirmed. Follow-up measurements should compare texture arrival, the slowest 1% of base frames and frame-by-frame footage on repeated drives over the same route. The upload scheduling and memory refresh commits can be reverted independently without migrating saves or settings.

## Stalls between unrelated pipeline loads

During one 45-second road replay, 12 pipeline loads logged durations of at least two seconds. Recomputing the original lock assignments identified six waits of 1,792–4,025 ms before driver entry. All six overlapped a different pipeline assigned to the same lock. The longest pre-call wait was 4,025 ms with an 11 ms driver call. This timer also covers the optional concurrency limit, which was unset in the replay profile. These tasks overlap. Their durations cannot be summed or treated as stalls on the main game thread.

In `pipeline/library.rs`, `same_name` used to hold one of 64 stripe locks across a driver call. The lock now protects only registration and release of active names. Loads of the same name wait for the previous one to finish. Different names can enter the driver concurrently. First loads and reloads after eviction share this registry. The existing global load limit is unchanged. See [Microsoft's pipeline library threading contract](https://learn.microsoft.com/en-us/windows/win32/api/d3d12/nf-d3d12-id3d12device1-createpipelinelibrary#thread-safety).

Run `cargo test -p victory-gpu --locked --lib pipeline::library::tests -- --test-threads=1` for both regressions. With two synthetic names on the same stripe, the original implementation timed out after two seconds. Now the second load enters while the first is still active. The other test checks exclusion, wakeup and reuse of the same name. These tests do not measure driver performance. The collision has no confirmed causal link to delayed textures or flickering shadows. The load synchronization change can be reverted independently without changing the cache format.
