# Workspace Test Organization Standard

This repository is a ~200K-line multi-crate Rust systems project (`victory-gpu`,
`victory-shader`, `victory-hle`, `victory-loader`, etc.). Mixing unit tests into
implementation files inflates source files, adds AST/parse overhead during
performance-tuning builds, pollutes code search and AI context windows, and can
inadvertently churn build-script hashes (`VICTORY_TRANSLATOR`).

**Mandatory rule:** **`src/` is strictly production code.** No `#[test]`
functions, no inline `#[cfg(test)] mod ... { ... }` bodies, and no test files
may exist inside `**/src/**`.

## Three-Tier Test Layout

Every workspace crate (`crates/*`, `apps/*`, `xtask`) places **all** tests
under `<crate>/tests/` in three clearly separated tiers:

```text
<crate>/
├── src/                                  # 100% production code
│   ├── lib.rs                            # #[cfg(test)] #[path = "../tests/unit/lib.rs"] mod tests;
│   ├── main.rs                           # #[cfg(test)] #[path = "../tests/unit/app.rs"] mod tests;
│   ├── foo.rs                            # #[cfg(test)] #[path = "../tests/unit/foo.rs"] mod tests;
│   └── foo/
│       └── bar.rs                        # #[cfg(test)] #[path = "../../tests/unit/foo/bar.rs"] mod tests;
├── tests/
│   ├── unit/                             # Tier 1: White-box unit tests (mirrors src/)
│   │   ├── lib.rs                        # (NEVER name a file `tests/unit/main.rs`!)
│   │   ├── app.rs                        # Unit tests for `src/main.rs`
│   │   ├── foo.rs                        # Full `super::*` private visibility
│   │   └── foo/
│   │       ├── bar.rs
│   │       └── topic_tests.rs            # Topic-split suites for large modules (e.g. emit/, host/)
│   └── <feature>.rs                      # Tier 2: Black-box integration tests (Cargo auto-discovered)
└── benches/                              # Tier 3: Benchmarks (`cargo bench`)
```

### Tier 1 — White-Box Unit Tests (`<crate>/tests/unit/...`)
- Mirrors `src/` 1:1 so any module `src/a/b.rs` has its default test file at
  `tests/unit/a/b.rs`, linked from the bottom of `src/a/b.rs` by a single
  external module declaration:
  ```rust
  #[cfg(test)]
  #[path = "../../tests/unit/a/b.rs"]
  mod tests;
  ```
- Large modules that split tests by topic (for example `victory-shader`'s
  `emit/` or `victory-gpu`'s `host.rs` and `descriptor/`) place topic files
  under `tests/unit/<module>/<topic>.rs` (e.g., `tests/unit/host/relay_tests.rs`,
  `tests/unit/modules/xstore/abi.rs`) and mount them with the same 1-line
  `#[cfg(test)] #[path = "..."] mod <name>;` declaration.
- **Why `tests/unit/` works cleanly with Cargo:** Cargo only auto-discovers
  top-level `tests/*.rs` and `tests/<subdir>/main.rs` as standalone integration
  test binaries. Placing white-box unit tests in `tests/unit/` (and forbidding
  `tests/unit/main.rs` — use `tests/unit/app.rs` for `src/main.rs`!) guarantees
  they compile only into the crate's single unit-test target (`cargo test --lib`
  / `--bin`), keep full `super::*` private visibility without leaking `pub`,
  and are completely skipped by `rustc` during `cargo build` / `--release`.
- **Nested inline modules (`mod inner { ... }` inside `src/a/b.rs`):** Rust
  resolves `#[path]` inside an inline submodule of a non-`mod.rs` file relative
  to `src/a/b/inner/`. Point `#[path]` accordingly to
  `<crate>/tests/unit/a/b/inner.rs`.
- **Private test-seam helpers:** Minimal `#[cfg(test)]` helper hooks on
  production structs/statics (e.g. resetting a `Mutex` or exposing a private
  counter for assertions) remain permitted in `src/` provided they contain
  **zero** `#[test]` functions and no inline test modules.

### Tier 2 — Black-Box Integration Tests (`<crate>/tests/*.rs`)
- Top-level `.rs` files in `<crate>/tests/` test public crate APIs, cross-module
  workflows, and synthetic fixtures (e.g. `load_probe.rs`, `title_dlls.rs`,
  `no_dll_planting.rs`, `replay.rs`, `census.rs`).
- Shared fixtures live under `tests/fixtures/` (pure authored code only; Rule #1
  in `docs/asset-policy.md` still applies unconditionally).

### Tier 3 — Hardware/Rig Measurements & Benchmarks
- Rig-dependent tests stay in `tests/unit/` or `tests/` marked with an explicit
  `#[ignore = "<runbook reason>"]` attribute (e.g. `#[ignore = "benchmark"]`).
- Standalone `[[bench]]` targets live in `<crate>/benches/`.

## Static Enforcement (`cargo xtask policy`)

`xtask/src/test_layout.rs` enforces this layout on every `cargo xtask policy`,
pre-commit hook (`cargo xtask policy --staged`), and CI test run
(`xtask::policy::tests::repository_passes_policy`):

1. **No test files in `src/`**: rejects `tests.rs`, `*_tests.rs`, `tests/**`,
   and `*_tests/**` anywhere under `**/src/**`.
2. **No `#[test]` in `src/`**: rejects any `#[test]` attribute outside comments
   and string literals in `**/src/**/*.rs`.
3. **No inline test modules in `src/`**: rejects any pure-test
   `#[cfg(test)]` / `#[cfg(all(...test...))]` `mod <name> { ... }` block body in
   `**/src/**/*.rs`.
4. **Explicit `tests/unit/` target**: every pure-test external `mod <name>;` in
   `**/src/**/*.rs` must carry `#[path = "...tests/unit/..."]`.
5. **No `tests/unit/main.rs`**: prevents Cargo from auto-discovering
   `tests/unit/` as a standalone integration test binary (use `tests/unit/app.rs`
   instead).

## Adding Tests for New or Modified Code

1. Write production code cleanly in `<crate>/src/<path>.rs`.
2. Create or append to `<crate>/tests/unit/<path>.rs` (or
   `<crate>/tests/unit/<path>/<topic>.rs` for large modules).
3. Add the 1-line link at the end of `<crate>/src/<path>.rs`:
   ```rust
   #[cfg(test)]
   #[path = "../tests/unit/<path>.rs"]
   mod tests;
   ```
4. Verify with `cargo xtask policy` before committing.
