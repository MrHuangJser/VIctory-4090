# Memory experiments on a 32 GiB host

[简体中文](../memory-optimization-test-plan.md) · [Docs](README.md)

A recorded run stuttered near 29.7 GB commit. This depended on the host, background load and paging settings. It is not a universal threshold. Establish headroom using [Windows memory diagnosis](windows-memory.md).

## Attribute memory first

Track process commit, private working set, file-backed pages and local and shared GPU usage over time. Old and new resources can overlap. Separate initial load, sustained driving, transitions and the return plateau.

## M1–M5

1. **M1 Backing**: reclaim sparse ranges only without active references. Check aliases and rereads.
2. **M2 Views**: compare immediate and deferred unmapping. Measure remap churn.
3. **M3 Snapshots**: record dirty blocks. Check cross-block writes, zero fill and restoring overlaps.
4. **M4 Allocators**: trim only idle, fence-complete allocators and measure recreation.
5. **M5 Watermarks**: use system headroom and process pressure together. Separate entry and exit levels to avoid oscillation.

## Decision

Revert a policy if lower commit brings worse P95, missing textures or transition failures. Read [J066](journal/memory/2026-12-07-commit.md#j066) before [J077](journal/memory/2026-12-09-watermarks.md#j077). Follow [test tiers](testing-layout.md).

[Original evidence](../memory-optimization-test-plan.md#evidence) (historical material, not current guidance).
