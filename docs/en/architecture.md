# Architecture and data flow

[简体中文](../architecture.md) · [Docs](README.md)

The x86-64 code runs natively in a Windows process without CPU emulation. Import binding, host APIs and shader translation handle distinct compatibility boundaries. Diagnose the first failing layer.

## From entry point to display

```text
apps/victory -> victory-loader -> victory-hle -> victory-gpu -> D3D12
                      |              |               |
                  victory-pe       Win32        victory-shader -> DXIL
                                                     |
                                             victory-pipeline
```

- `victory-core` owns configuration, logging and path guards. `victory-game` isolates build identities and title-specific formats.
- `victory-pe` parses without writing. `victory-loader` prepares, maps, binds imports and redirects static TLS before installing crash reporting and starting execution.
- `victory-hle` provides console services. `victory-formats` handles texture layout, BCPack and audio.
- `victory-gpu` manages objects, descriptors, command lists, synchronisation and presentation. `victory-shader` translates programs. `victory-pipeline` provides content-addressed caching.

## Import resolution

Resolve through the HLE registry, host DLLs allowed by HostPolicy, bundled DLLs and finally stubs. `--unimplemented trap` stops on an unimplemented call; `zero` logs once and returns zero. Dynamic lookups must honour the same overrides and policy.

Console-only libraries may return pseudo handles. Persistent virtual drives map into `VICTORY_DATA_DIR`. `victory census` classifies imports without mapping. Even `run` without `--execute` is not a pure file scan.

## Pipeline creation

Shaders come from containers supplied at pipeline creation, not necessarily individual files. Decode GFX10 into SSA, structure EXEC as lane conditions, recover root parameters, lift I/O semantics and emit DXIL.

Cache hits depend on content and translation settings. `translate`, `warm` and `preload` perform work in advance. Check settings, adapter and keys before inspecting [loose pipelines](loose-pipelines.md) and [cross-lane operations](wave64-folded.md).

## Validation boundaries

Console objects are not host COM objects. Preserve layouts, tables, inlined field assumptions and lifetimes. For cross-crate work use [test tiers](testing-layout.md), [research](ai-research-guide.md) and [asset policy](asset-policy.md).

Implementation: [`apps/victory/src/run.rs`](../../apps/victory/src/run.rs) · [`crates/victory-gpu/src/host.rs`](../../crates/victory-gpu/src/host.rs) · [`crates/victory-shader/src/emit/mod.rs`](../../crates/victory-shader/src/emit/mod.rs)
