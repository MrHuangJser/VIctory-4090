# Wave64 on a 32-lane host

[简体中文](../wave64-folded.md) · [Docs](README.md)

Two independent 32-lane votes do not generally equal one 64-lane vote. Establish whether the program depends on a lane, a 2×2 pixel quad, a wave or the full group.

## Folding compute shaders

`fold.rs` represents two console lanes in one host lane with separate values and activity. Reads, counts and selections crossing the half-wave boundary must combine both representations.

Local operations can use a direct path. Shared LDS, loop exits, masks as data and cross-lane indexing require checking eligibility. Historical local-wave approximations and refusals are not exact implementations.

## Inspect participation before values

Early stepped shadows and missing facial hair showed why lane zero doing no work does not imply an empty tile. Cover an empty half, high lanes only, a guarded barrier and the first live lane. Compare pixels, register pressure and timing.

## A quad is not a wave

The headlight work is a pixel path, not compute folding. `VICTORY_QUAD_HELPER` defaults on; `0` disables it. In `e8bd57f5` selected arithmetic branches use X/Y quad reads for reduction. Candidates inside an unwidened parent are excluded. Emitted operations do not prove a particular headlight draw took that path. See [J113](journal/graphics/2026-12-12-headlights.md#j113).

## Diagnostics

Use `VICTORY_WAVE_WHY=1` to inspect translation choices. Cache hits can bypass those diagnostics. Use `VICTORY_WAVE_FOLDED=0` as an isolation control only. Keep intermediates off-tree.

Implementation: [`crates/victory-shader/src/fold.rs`](../../crates/victory-shader/src/fold.rs) · [`crates/victory-shader/src/emit/lower/analysis.rs`](../../crates/victory-shader/src/emit/lower/analysis.rs)
