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

## 2026-12-13-script-runtime-input-mute · Host-level gameplay input muting for external script overlays

- **Symptom & root cause**: While an external script runtime displays a DX12 overlay menu, per-tick script-thread control suppression only runs at ~9 Hz and leaks input between frames, whereas invasive character-control natives risk trapping player movement on close. Muting inside `victory-hle::gameinput` blocks 100% of gamepad, keyboard, and mouse input delivered to the title while leaving raw OS input open for the overlay itself.
- **Changes & symbols**:
  - `crates/victory-hle/src/modules/gameinput.rs`: added a generic `script_mute` watcher and `script_runtime_input_muted()`; active only when `VICTORY_SCRIPT_RUNTIME_DIR` is set (zero filesystem I/O otherwise), scanning `<dir>\scripts\.data\*.json` at most every 16 ms for top-level `"input_muted": true`. Ignores files older than watcher startup (crash-safe), preserves cached state on transient I/O errors or truncated mid-write JSON, and applies a post-close release-grace window (up to 220 ms, ending immediately once buttons/triggers/keys/mouse buttons are released) so menu-close keys do not leak into gameplay. While muted, connected pads return neutral `PadState::default()` (preventing "controller disconnected" prompts), keys/wheel/raw mouse deltas/rumble are silenced, and `MouseLook` smoothing state is zeroed.
  - `crates/victory-hle/src/modules/mnk.rs`: gated `sample()` and `wheel_scroll()` on `script_runtime_input_muted()` so legacy MNK releases cursor centering and drops wheel deltas while muted.
  - `crates/victory-hle/tests/unit/modules/gameinput.rs`: added `script_mute_json_parser_checks_top_level_boolean` and `script_mute_watcher_tracks_mtime_and_release_grace`.
- **Verification & review**:
  - Independent review (Codex `gpt-6.3-astra`): no P0 or safety issues; applied P1/P2 hardenings (retry on truncated JSON / non-`NotFound` I/O errors, zero `MouseLook` eased velocity, cover mouse buttons and analog triggers in release grace, drop `mnk::wheel_scroll` while muted).
  - `cargo test --locked -p victory-hle --lib -- gameinput`: **76 passed, 0 failed, 2 ignored**.
  - `cargo clippy -p victory-hle -p victory --all-targets --locked -- -D warnings`: **0 warnings**.
  - `cargo xtask policy --staged`: passed.
- **Limits & next steps**: Verified via unit tests, static review, and release build; requires restarting with the rebuilt `victory.exe` to confirm zero character movement while the overlay is open and zero key leak on close.
