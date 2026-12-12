# DLSS, FSR and frame generation

[简体中文](../dlss.md) · [Docs](README.md)

Check three independent stages: runtime loading, actual upscaling and additional displayed frames. Success at one stage does not establish the others.

## Setup order

1. Use the launcher or `victory.exe get-dlss` for NVIDIA components. Point `VICTORY_STREAMLINE_DIR` at a complete alternative runtime if needed. Use `victory.exe get-fsr` for AMD frame generation.
2. With generation off, record native output and base FPS. Enable SR and inspect the effective mode and extents.
3. Enable generation next. Keep the window focused and check support, hardware scheduling and actual displayed multiplier. Do not judge the first frame after refocusing.

## Common parameters

- `VICTORY_DLSS=1` requests SR. Modes for `VICTORY_DLSS_MODE` are `dlaa`, `quality`, `balanced`, `performance` and `ultraperformance`. Query actual SDK dimensions rather than inferring them from percentages.
- `VICTORY_DLSS_PRESET` selects a model. Start at `default`. `VICTORY_FRAMEGEN` and `VICTORY_FRAMEGEN_X` request activation and multiplier respectively; neither is a measurement.
- `VICTORY_DLSS_JITTER` and `VICTORY_DLSS_MV` multiply two axes. Begin with `1,1`. Isolate the reactive mask with `VICTORY_DLSS_REACTIVE=0`.
- `VICTORY_FRAMEGEN_HUDLESS=0` isolates HUD-less colour tagging. Direct `VICTORY_STREAMLINE_LOG` to an off-tree location.

## From render to display

`victory-hle` receives the upscaling request; `victory-gpu` records evaluation work. Match colour, depth, motion, jitter, exposure and reset state to one frame. Frame generation also needs correctly tokenised present inputs. Check Series S two-plane composition separately from Series X UI copies.

## Black screen after preload

Check whether pipeline creation is still progressing after a first preload or update. If the scene is absent after three minutes, remove per-application DLSS overrides for the comparison. Duplicate the launch profile and disable DLSS in the copy, keeping console profile, output and cache conditions fixed. If the image returns inspect inputs and composition; otherwise check resources and pipelines.

## Common misdiagnoses

Read successful, failed and fallback evaluations in `DLSS per frame`. Compare `present budget`, generation status and base FPS. Twenty-eight enabled presents showing twenty-eight frames is not 2×. Isolate generation, SR and focus for black screens. For ghosting check motion, jitter and history reset.

A third-party compatibility layer is not native support. Keep it separate from the official SDK control and do not extrapolate between devices. See [validation](upscaler-validation.md) for commands and oracles.

Implementation: [`crates/victory-gpu/src/streamline.rs`](../../crates/victory-gpu/src/streamline.rs) · [`crates/victory-gpu/src/streamline/fsr.rs`](../../crates/victory-gpu/src/streamline/fsr.rs)
