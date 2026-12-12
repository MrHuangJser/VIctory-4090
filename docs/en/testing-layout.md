# Test layout and acceptance

[简体中文](../testing-layout.md) · [Docs](README.md)

**Keep production code in `src/` and tests under the package’s `tests/`.** Tests must not change title-thread behaviour or require local title data or a GPU to pass on a bare runner.

## Tier 1: white-box unit tests

Map `src/foo.rs` to `tests/unit/foo.rs` and `src/foo/bar.rs` to `tests/unit/foo/bar.rs`. Declare the external module at the end of the implementation and use `use super::*;` in the test file to retain private access.

```rust
#[cfg(test)]
#[path = "../tests/unit/foo.rs"]
mod tests;
```

Adjust the relative path for deeper modules. Use `tests/unit/app.rs` for `src/main.rs`; Cargo would discover `tests/unit/main.rs` as a separate integration target. Small test seams are allowed, not `#[test]`, inline test modules or test files under production paths.

## Tier 2: public interfaces

Each `tests/*.rs` binary uses public APIs only. The loader’s synthetic probe has a separate target directory to avoid nested Cargo locks. Assert properties or length and hash pairs on synthetic inputs, not stored snapshots.

## Tier 3: hardware and measurements

Use `#[ignore = "reason and run instructions"]` or `benches/` for rig-specific work. Report a skip when resources are absent. A passing harness does not prove validator, WARP or GPU execution.

```text
cargo test --locked -p victory-shader --lib
cargo test --locked -p victory-gpu --features diagnostics
cargo test --release --locked -p <crate> <name> -- --ignored --nocapture
cargo bench --locked -p victory-shader --bench guard_runs
```

## Pre-merge checks

`xtask/src/test_layout.rs` checks layout alongside the asset policy. Replay integration coverage also requires Windows and `diagnostics`. Avoid whole-tree formatting and check the current diff.

```text
cargo xtask policy
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo clippy --workspace --all-targets --all-features --locked -- -D warnings
cargo test --workspace --locked
cargo xtask policy --staged
```

## Shared acceptance criteria for performance proposals

Start with synthetic correctness and boundaries, alternate a fixed offline input, then reproduce on an authorised rig. Match build, route, resolution, cache state, recording and RT. Report P50, P95, maximum, submission and GPU times, memory and visual regressions. Planned targets are not results.

See [research and visual QA](ai-research-guide.md) and [asset policy](asset-policy.md).

Implementation: [`xtask/src/test_layout.rs`](../../xtask/src/test_layout.rs) · [`.github/workflows/ci.yml`](../../.github/workflows/ci.yml)
