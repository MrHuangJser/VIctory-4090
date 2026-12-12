# Native GUI Generic External Script Runtime Toggle (2026-12-13)

[简体中文](../../../journal/engineering/2026-12-13-script-runtime-gui.md) · [Journal index](../README.md) · [Previous engineering entry](2026-12-12-docs.md)

## 2026-12-13-script-runtime-gui · Direct off-repo script runtime bootstrap from the native launcher

- **Context & goal**: Running an off-repo script runtime (such as VISE 0.4.0) previously relied on dropping an `xinput1_4.dll` proxy beside a duplicated `victory.exe`, mixing daily scripts with benchmark scripts and requiring a separate executable copy.
- **Changes & symbols**:
  - `crates/victory-core/src/launcher_config.rs`: added `ScriptRuntimeSettings { enabled: bool, dir: String }` (disabled by default; empty `dir` resolves to `<VICTORY_HOME>/vise-daily`), enforced `ensure_outside_repo` and directory existence in `validate_for_launch`, and emitted `VICTORY_SCRIPT_RUNTIME_DIR` from `build_launch_env` only when enabled.
  - `crates/victory-core/tests/unit/launcher_config.rs`: added `script_runtime_settings_default_off_round_trip_and_emit_env`.
  - `apps/victory/src/launcher.rs`: added a bilingual "External Script Runtime / Trainer (Off-Repo Plugin)" group on Page 0 (toggle checkbox, directory field, Browse button, and Scripts folder shortcut guarded by `ensure_outside_repo` and `target.is_dir()`).
  - `apps/victory/src/run.rs`: added `#[cfg(windows)] mod script_runtime`; when `VICTORY_SCRIPT_RUNTIME_DIR` is non-empty, resolves an absolute path via `std::path::absolute`, verifies `ensure_outside_repo`, loads `<dir>\vise_core.dll` with `LoadLibraryExW(LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_DEFAULT_DIRS)`, calls `vise_core_bootstrap` / `vise_core_bootstrap_utf8` between `bind_imports` and `spawn_main`, and invokes `vise_core_shutdown` on `Guard::drop` after `main.join()` (without calling `FreeLibrary` to avoid process-exit loader-lock races).
- **Verification & review**:
  - Independent review (Codex `gpt-6.3-astra`): caught and fixed 2 edge cases (P1: guard the Scripts button with `ensure_outside_repo` + `is_dir()` before `ShellExecuteW`; P2: resolve absolute paths before `LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR`).
  - `cargo test --locked -p victory-core --lib -- launcher_config`: **11 passed, 0 failed**.
  - `cargo clippy -p victory-core -p victory --all-targets --locked -- -D warnings`: **0 warnings**.
  - `cargo xtask policy --staged`: passed (zero game scripts, font atlases, or runtime DLLs in the repo).
- **Limits & next steps**: Verified via static checks, unit tests, and release build; live in-game verification via the GUI toggle is pending the user's next launch.
