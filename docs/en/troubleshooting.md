# Troubleshooting by symptom

[简体中文](../troubleshooting.md) · [Docs](README.md)

Preserve the failure before changing one condition. Record build, Windows and driver versions, adapter, console profile, resolution, steps and time. Do not commit raw logs, screenshots or local paths.

## Match the right run

Open `logs/` under the launcher’s configuration folder. Match `victory-nvidia-<date>-<time>-<PID>.log` by time and process. A trailing Z denotes UTC. Compare the launch header, first error, last successful present and crash report. The final line alone need not identify the cause.

## Startup failures

- `0x887E0003`: check the adjacent D3D12 runtime. Use `victory.exe get-d3d12` from the matching release rather than mixing files.
- Insufficient shader model: confirm the actual adapter and D3D12 capabilities, including unintended integrated GPU selection.
- Upload allocation failure: inspect system commit and then VRAM budget. Follow [Windows memory diagnosis](windows-memory.md).
- If security software alerts, check provenance and release hashes or build from source. An unsigned binary is not proof of a false positive.

## Controller, mouse and account selection

Use `victory.exe pads` to inspect buttons and avoid exposing the same controller twice through remapping. Check focus and mouse capture. Use Enter or controller A for the offline account picker.

## Frame generation or DLSS is inactive

Check components, driver support, hardware scheduling, window focus and the effective multiplier. For repeated `0xbad00005`, compare with DLSS disabled in the same scene before inspecting extents, motion vectors and runtime. See [integration and controls](dlss.md).

## Missing surfaces, delayed textures or stalls

Separate warm-up from steady play. Start with Series S, native output and frame generation off, then restore features individually. For long-run slowdowns align commit, VRAM budget, reclamation and GPU gaps. See [J113](journal/graphics/2026-12-12-headlights.md#j113) for headlight bands.

A blocked offline connection, a handled first-chance exception or a single unimplemented warning does not establish a crash. Consult [historical crash cases](crash-addresses.md) by revision. Linux is [experimental](linux-proton.md).

Implementation: [`apps/victory/src/play.rs`](../../apps/victory/src/play.rs) · [`crates/victory-core/src/logging.rs`](../../crates/victory-core/src/logging.rs)
