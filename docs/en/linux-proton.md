# Linux and Proton: experimental notes

[简体中文](../linux-proton.md) · [Docs](README.md)

**Windows is the primary target.** This describes cross-builds and specific compatibility experiments, not native Linux support. The early 2026-11-27 CachyOS and RTX 5080 run used `29d8dbf` and did not establish long-term stability.

## Build and isolate

```sh
cargo xwin build --release --locked -p victory --target x86_64-pc-windows-msvc
```

The output is still a Windows binary. Use a dedicated Wine/Proton prefix and record kernel, driver, Wine, vkd3d-proton, display mode and build. Check adapter and shader model first. Save a profile with `gui` and reuse it via `launch --config`.

## Diagnose by layer

- Compiler failure: distinguish translator output, host shader compilation and driver pipeline creation. Keep a minimal synthetic input.
- Soft output or window-dependent updates: compare windowed, borderless and compositor modes at fixed internal size.
- Missing textures or light: inspect budget, transfers and resource lifetime. Startup alone is not correctness.
- Hang: record system events and the last completed submission. Do not loop on an input known to hang.

## Long runs and caches

Re-establish controls after changing driver, translator or compatibility layer. Do not mix pipeline caches. Report native Windows and Proton scheduling separately. For host reclaim follow the [retention experiment](research/resource-retention.md).
