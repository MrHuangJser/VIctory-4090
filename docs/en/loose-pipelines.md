# Loose pipeline parts and fallbacks

[简体中文](../loose-pipelines.md) · [Docs](README.md)

When a pipeline arrives in separate parts, first distinguish graphics from compute. A refused call does not establish that the final pipeline is missing.

## Compute path

`device.rs` routes `0x218` to `pipeline::deserialize_compute`. The current switch is `VICTORY_DESERIALIZE_COMPUTE=1`, not the old `VICTORY_LOOSE_COMPUTE` name. By default it rejects the attempt and leaves the normal container fallback available.

When enabled, validate packet, metadata and compute program parts before rebuilding a translatable container. Missing inputs leave a null output and return an argument error. Earlier trials left a grey scene behind the UI; accepting more pipelines is not proof of correctness.

## Graphics path

`0x1c8` still uses `unknown_pipeline`. Graphics requires interpolation, layout and stage signatures; missing metadata cannot be inferred from compute. Check replacement creation, dropped draws and the resulting image.

Implementation: [`crates/victory-gpu/src/device.rs`](../../crates/victory-gpu/src/device.rs) · [`crates/victory-gpu/src/pipeline.rs`](../../crates/victory-gpu/src/pipeline.rs)
