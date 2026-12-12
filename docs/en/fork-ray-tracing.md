# Ray-tracing paths and structure lifetime

[简体中文](../fork-ray-tracing.md) · [Docs](README.md)

Identify hardware DXR, software BVH or the ambient approximation before comparing. Their light output and costs are not measurements of one algorithm.

## Hardware path

`VICTORY_HW_RT=1` requests hardware RT. On DXR 1.1 devices `hwrt.rs` builds host BLAS/TLAS resources and remaps instance references. The translator lifts recognised traversal into RayQuery. The choice affects cache keys and must precede startup.

A TLAS can still refer to a BLAS queued for replacement. Publish in submission order and retain allocations and references through fence completion. Check dependencies separately for compaction, update and reclamation. Allocation is not residency.

## Software and approximate paths

`VICTORY_BVH_BUILDER=1` selects a separate builder. Do not enable it alongside the hardware builder. Ambient estimation can approximate indirect light but cannot supply visibility, reflection or hit information.

## Diagnosis

Align initialisation, structure counts, remap misses and VRAM pressure. Compare adjacent windows rather than isolated totals. A stable `remap_missed` counter does not prove lighting correctness, nor does a shadow fault identify a DXR light. Locate the failing draw or dispatch first.

See [area transitions](journal/stability/device-removed.md), [memory pressure](journal/memory/2026-12-11-pressure.md) and [headlights](journal/graphics/2026-12-12-headlights.md).

Implementation: [`crates/victory-gpu/src/hwrt.rs`](../../crates/victory-gpu/src/hwrt.rs) · [`crates/victory-shader/src/emit/rayquery.rs`](../../crates/victory-shader/src/emit/rayquery.rs)
