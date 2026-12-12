# Single-frame capture and replay

[简体中文](../replay.md) · [Docs](README.md)

Replay captures host D3D12 work and its inputs, not a playable video. For transient image defects see [video QA](ai-research-guide.md). Keep captures and derived output outside the checkout.

## Capture boundary

```text
cargo build --locked --profile diag -p victory --features diagnostics
victory.exe replay --help
```

Set `VICTORY_RECORD=<folder>`. `VICTORY_RECORD_AT` accepts seconds since device creation or `f<frame>`. A `go` file in that directory can trigger capture. `VICTORY_RECORD_FRAMES` defaults to 1. Use `VICTORY_RECORD_ALWAYS=1` only for missing reused lists.

Capture may wait for complete list coverage. Check the success marker, `frame.bin` and `notes.txt`. Investigate `failed.txt` first on failure. Capture drains queues; its pause is not representative frame time.

## Replay and compare

```text
victory.exe replay <capture> --timing lists --loops 10
victory.exe replay <capture> --listing 3..7
```

Repeat the baseline on the same adapter, driver and build, then change one variable. Use `--compare` for output and `--retranslate` to rebuild programs with the current translator. Separate barriers, buffers and hashing. Skipping work only estimates a ceiling; it does not prove correctness.

| Question | Controls | Interpretation |
|---|---|---|
| Slow list | `--timing lists` and `--timing detailed` | Timestamps cost time; overlapping commands do not have additive isolated costs |
| Argument clamps | `--batch-clamps`, `--skip-clamps` | Compare batching with a theoretical ceiling |
| Barriers | `--merge-barriers`, `--no-barriers` | The latter alters synchronisation; never a production setting |
| Placement | `--buffers vram`, `--buffers sysmem` | Restrict a resource family with `--only-buffers` |
| Dependencies | `--no-restore`, `--only 3..7` | Expose dependencies; not a standard benchmark |

## Pixel and divergence analysis

Inspect lists and targets before looking at the operations and inputs affecting a pixel. Separate scene, UI and final present. Find the first differing write rather than the last read. Use the current build’s `--help` for option combinations.

Other queues, cross-frame dependencies and external SDK state limit replay. Do not retry captures known to hang a device. See the [slow-frame plan](gpu-low-frame-replay-plan.md).

Implementation: [`apps/victory/src/replay.rs`](../../apps/victory/src/replay.rs) · [`crates/victory-gpu/src/replay/record.rs`](../../crates/victory-gpu/src/replay/record.rs)
