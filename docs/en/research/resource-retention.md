# Resource lifetime and Linux reclaim

[简体中文](../../research/resource-retention.md) · [Docs](../README.md)

The synthetic example needs neither a title nor a render window. Each process verifies four 32 MiB copy waves, 128 MiB across eight fences. Each wait has a three-second timeout.

## Establish lifetime controls

```sh
cargo build --locked --release -p victory-gpu --example resource_retention
```

Use a fresh process per mode. `release` drops each wave, `reuse` recycles after the fence and `hold` retains all sets. Peak requested default buffers are 32, 32 and 128 MiB, plus 32 MiB each for upload and readback. `--small` uses 64 KiB instead of 4 MiB chunks.

## Align process and host samples

Use an isolated prefix and cgroup v2 service. Match the adapter UUID. Use fresh off-tree output per run and the `--sync` handshake. A failed DXGI query reported as `NA` is not zero.

```sh
python3 scripts/sample_resource_retention.py <wine> <resource_retention.exe> release <GPU-UUID> <output.jsonl>
```

Hold `memory.max`, swap and file-read scheduling fixed. Vary `memory.high` and reverse order on repeat. Use PSI totals for stalls and `memory.events` for counts. Mark absent reclaim or non-overlap as inconclusive. See [cgroup v2](https://docs.kernel.org/admin-guide/cgroup-v2.html#memory-interface-files) and [DXGI](https://learn.microsoft.com/windows/win32/api/dxgi1_4/nf-dxgi1_4-idxgiadapter3-queryvideomemoryinfo).

Implementation: [`scripts/sample_resource_retention.py`](../../../scripts/sample_resource_retention.py) · [`crates/victory-gpu/examples/resource_retention.rs`](../../../crates/victory-gpu/examples/resource_retention.rs)
