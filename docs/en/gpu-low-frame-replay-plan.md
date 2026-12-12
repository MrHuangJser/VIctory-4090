# GPU slow frames: isolate, replay and verify

[简体中文](../gpu-low-frame-replay-plan.md) · [Docs](README.md)

First decide whether the frame is GPU work or the GPU is waiting. Use replay to assess GPU changes only for repeatable, busy frames.

## Match the event

Locate turning or streaming in the log. Align GPU time, submission and idle periods. Loading shifts frame numbers across launches; match relative time and input and trigger with an off-tree `go` marker. See [capture semantics](replay.md).

## Five experiments

- **G1**: compare register pressure and indexing loops while preserving bitwise output.
- **G2**: check sync scope, access and layout before and after merging barriers. Counts alone are insufficient.
- **G3**: isolate sync, comparison and indirect clamps. Removing work estimates a ceiling only.
- **G4**: select VRAM promotion by repeated bytes read per frame and track fallback under budget pressure.
- **G5**: batch BLAS/TLAS barriers without changing references or submission order.

## Controls and exit criteria

Alternate two translations of the same capture. Preserve the first difference from `--compare`. Reducing turning peaks from about 23 to 18 ms was a target, not a measured guarantee. Finish with [full-speed QA](ai-research-guide.md).

[Original evidence](../gpu-low-frame-replay-plan.md#evidence) (historical material, not current guidance).
