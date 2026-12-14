# Launcher review: Night Drive and the built-in trainer

[简体中文](../../../journal/engineering/2026-12-14-launcher-design.md) · [Journal index](../README.md) · [Previous external runtime design](2026-12-13-script-runtime-gui.md)

**For the public build see the [0.0.7 release record](2026-12-14-night-drive-native.md#night-drive-007).**

**Approved; see [native implementation N1](2026-12-14-night-drive-native.md) and [single-file original trainer release N2](2026-12-14-night-drive-native.md#original-trainer-n2)**. N2 supersedes the host-only delivery of N1. Review history: [R3 · MFG in Components & cache](#launcher-mfg-r3) · [R2 · Full graphics settings in the sidebar launchpad](#launcher-graphics-r2). R1 is retained for comparison.

## 2026-12-14-launcher-design · R1 / pending review

Based on `44da3c92`. This is an interaction proposal, not a shipped feature. The goal: launch after a one-time setup and turn on the trainer without finding, installing or maintaining scripts. Only the UI prototype and docs are in scope. No changes to launcher code, user settings or off-repo originals.

### Why change

- Reproduction: open the GUI again with a working configuration. Comparing the [illustrated guide](../../launcher-guide.md) with `apps/victory/src/launcher.rs` (`build_controls`) shows four path fields on the first screen and six competing actions at the bottom. The source also includes an engine graphics page and a newer trainer directory group; the old four-page guide is not the current interface.
- Hypothesis: moving one-time setup out of the way helps everyday use more than a palette change. See VODKA `0585b408` [window shell](https://github.com/skuza-oss/vodka/blob/0585b4086b34ce767e0e2e16274ddab240ceba9a/launcher/src/shell.css#L1-L55), [Play page](https://github.com/skuza-oss/vodka/blob/0585b4086b34ce767e0e2e16274ddab240ceba9a/launcher/src/main.ts#L1326-L1479) and [action bar](https://github.com/skuza-oss/vodka/blob/0585b4086b34ce767e0e2e16274ddab240ceba9a/launcher/src/main.ts#L4837-L4917). Adopt persistent navigation, readiness-based content, a few quick settings and a consistent launch position. Do not carry over [upstream file-based Mods management](https://github.com/skuza-oss/vodka#mods). Reviewed public source and documentation only, not the running program.
- Ruled out hiding the field: `LauncherConfig::effective_script_runtime_dir` still falls back to an external location, `validate_for_launch` checks it, `build_launch_env` applies custom overrides last, and `run.rs::script_runtime` and `gameinput.rs::script_mute` still depend on an external runtime and files.

### Review decision 1 · Everyday home

Prefer the **sidebar launchpad**. Start immediately or check native resolution, ray tracing and the trainer in one place, without opening advanced settings. **Panoramic launch** moves graphics controls one level down for users who rarely make changes. **Split tuning** shows graphics and trainer settings together for frequent comparisons. These are three review layouts, not a proposal to maintain three products.

Desktop reference size: 1024 × 645. Use Windows fonts in both languages and follow the system appearance with a manual override. Replace dense group boxes with graphite surfaces, a lime primary action, fine separators and an original bay silhouette. The active graphics profile is also the picker. The scene, hardware and states are examples, not game assets or machine telemetry.

| Area | Keep in reach | Move off the everyday path |
|---|---|---|
| First launch | Reuse a working configuration; otherwise locate the game and check prerequisites | Use separate default save and cache locations; edit them later in Settings |
| Home | Graphics preset, resolution, upscaling, frame generation, ray tracing and trainer switch | Update the summary on changes and show Custom for deviations |
| Graphics | Display and rendering, engine quality | Retain the browser for 88 options, search, import and apply timing under engine quality |
| Trainer | World, player, vehicle, travel, camera | No runtime, plugin installation, script selection or folder controls |
| Input & HUD | Controllers, mouse and keyboard, remapping, F3, recording | Keep live HUD preview and distinguish changes that require a launch |
| Components & cache / Settings | Check and repair dependencies, preload scope, language, run mode | Reveal paths, reset, environment overrides, effective values and logs on demand |
| Persistent footer | Readiness, preload shaders, Play | Autosave valid edits and explain failures in place instead of six competing buttons |

### Review decision 2 · A product feature, not a plugin manager

1. **Before launch**: default off for new configurations. Home and details share preferences; allow setup and preview even when off. Choose World → Midnight, change to Noon in the menu preview, then return to Midnight. Preview does not launch the game or change production settings. Skip trainer this time next to Play leaves preferences intact.
2. **During play**: keep the familiar `F5` / `LB + ↑` menu shortcut. Copy preferences into the session on launch. Report Connected only after acknowledgement. The launcher and overlay share session values; closing the overlay releases input. Do not write preview or session-only changes back to the launch preset. One-shot actions such as travel or repair require an explicit in-session request and never replay on launch. Discard session state on exit.
3. **Shortcut conflicts**: checked only off-repo interaction labels and key assignments; no implementation imported. In `crates/victory-hle/src/modules/lifecycle.rs`, existing menu shortcuts potentially overlap with `F6` graphics reload and, with native mouse input, `F8` vehicle camera switching. Preserve host shortcuts, move conflicting actions into the menu and check duplicates on rebind. No double trigger reproduced on hardware.
4. **Errors**: if the trainer is unavailable or incompatible, explain why and offer Play without trainer, never a file picker. Treat a missing game configuration as a distinct first-run task.

### Engineering boundaries after approval

- Keep `victory.exe gui`, `launch --config` and the `launch_game_detached` process boundary. First validate the home screen, focus, keyboard navigation, scaling and both languages with native layouts and themed controls; no web UI in the game process. Reuse `LauncherConfig`, preload scopes, cache isolation and HUD data sources. The prototype does not cover every advanced control.
- Proposed path-free `TrainerSettings` contains the switch, shortcuts and persistent options. Back up legacy configurations, preserve other fields and confirm activation on migration. Ignore the old directory; never scan, delete or automatically run old scripts. GUI and headless config launches should handle old keys consistently. After merging `custom_env`, prevent `VICTORY_SCRIPT_RUNTIME_DIR` from being reinstated. Preload and one-time bypass both leave the trainer inactive.
- Target a first-party module built with the program. The launcher manages preferences, the runtime executes actions, and both UIs share state and acknowledgements. Use explicit menu state for input capture instead of file polling; release on exit, focus loss or disconnect. Do not hardcode an external directory or copy third-party DLLs, title scripts or extracted data into the repository. Evaluate independent implementation feature by feature, testing offline with no external runtime. Label unsupported features unavailable; the existing menu has not been ported.
- Acceptance sequence: review layout and session semantics → validate UI with synthetic state → check migration, disabled and failure paths → verify real menu input, non-replay of one-shot actions and baseline when off. Keep the old configuration and external files intact for rollback.

### Checks and withdrawal

Initial `git status -sb` clean; `git rev-parse --short HEAD` returned `44da3c92`. Before editing, `cargo xtask policy` returned 1 for an existing run of 2022 hex digits in `crates/victory-loader/src/heap_sites/frame_users.rs`; no diff against HEAD for that file. No allowlist changes. The prototype is outside the repository. Withdraw only this entry and its index additions in both languages.

- R1 is an off-repo synthetic interaction, not a runtime test. Inspected the above source and public references with `rg`, `Get-Content` and `Invoke-RestMethod`. One PowerShell brace-path parsing failure (1) was corrected with explicit paths. No Playwright module resolved initially; used isolated `playwright-core@1.57.0` outside the repository.
- `python render.py` wrapped a temporary inspection page. `node view.cjs` checked dark and light appearances, narrow widths and the menu. Initial crowding on small screens led to short navigation labels. The first `node check.cjs` check failed (1, English sidebar overflow); reducing spacing at medium widths made the rerun pass (0). 3 layouts × 2 languages × 6 pages × 9 widths (320–1024 px) gave 324 horizontal overflow checks and 171 simulated actions covering preset selection, custom settings, preview while off, one-time bypass, remapping, session restoration and first setup. Real controller input, saves, native DPI, performance and game visuals remain untested. Neither the game nor the Rust test suite ran.
- The first off-repo `python review.py` parity check failed on identifier ordering (1); English wording was aligned and the check passed. Initial patch replay outside the repository lacked the line-ending rules and produced CRLF, failing hash comparison (1). Used `git -c core.autocrlf=false apply --no-index` only on copies; no Git configuration changes. Each index went from 0 → 2 → 0 links to this entry, `ROLLBACK.sh` restored both original hashes, and reapplying reproduced all four documents byte for byte.
- Reciprocal links, headings, IDs, commands, `git diff --check` and `cargo xtask policy --staged` with an isolated index passed (`asset policy: 4 files ok`). The full-tree `cargo xtask policy` still reported only the pre-existing issue (1). The real index was untouched. Next: confirm the home layout and whether session changes should revert on exit.

<a id="launcher-graphics-r2"></a>

## 2026-12-14-launcher-graphics · R2 / Sidebar launchpad

### Feedback and baseline

Same revision `44da3c92`. Show every advanced graphics option and offer MFG multipliers. Running `node state.cjs` against R1 found two graphics sections, 0 individual advanced field editors, and only Off, DLSS 2× and FSR 2× on Home, with no 4× control. The omission was in the mockup, not the native option tables. Work remains limited to the synthetic design and bilingual records.

### Data and rationale

- Checked `apps/victory/src/launcher.rs` for `FG_MULT_OPTS` and `FG_TYPE_OPTS`, then `crates/victory-core/src/launcher_config.rs` for `compute_resolutions`, `effective_dlss_mode` and `build_launch_env`. NVIDIA and Auto can request Off or 2×–6×; explicit FSR 3 / experimental FSR 4 only emit 2× in this project. Backend auto-selection is not dynamic multiplication.
- `python catalog.py` reads only setting metadata in `crates/victory-game/src/settings.rs` and bilingual UI copy in `apps/victory/src/launcher_gfx.rs`. Verified 9 categories, 88 keys, 421 non-default choices, 21 legacy aliases and 3 inverted controls. No layout offsets or game content were copied. See [apply timing](../../hidden-gfx-settings-research.md) and [frame generation](../../dlss.md).
- [NVIDIA support matrix](https://www.nvidia.com/en-us/geforce/technologies/dlss/) and [fixed multiplier notes](https://www.nvidia.com/en-us/geforce/news/nvidia-app-dlss-4-5-dynamic-multi-frame-generation-available-now/) distinguish native RTX 40 FG from RTX 50 MFG. Checked [Streamline §§6.2, 14.1](https://github.com/NVIDIA-RTX/Streamline/blob/main/docs/ProgrammingGuideDLSS_G.md) and the [DLSS-G interface](https://github.com/NVIDIA-RTX/Streamline/blob/main/include/sl_dlss_g.h) against `crates/victory-gpu/src/streamline.rs`, `dlssg_generated_frames`: the requested number of generated frames is the fixed multiplier minus 1, limited by `numFramesToGenerateMax`. A request, a device limit and measured presentation are different quantities.

### Review path

This revision uses the sidebar layout. The graphics page targets 1024 × 770 and opens directly on advanced quality. Home, the advanced shortcut and frame generation share a multiplier. Play, write and import operate only on synthetic state, not local game settings. The bilingual review book has 25 pages per language. Its header links to the index and the translated page.

| Review location | What to check |
|---|---|
| 01–03 · Overview, display, upscaling and RT | Console profile, standard and custom sizes, base FPS cap, recording, HUD, 6 scaling choices, 6 model choices and 3 RT paths. Show both the selected setting and estimated internal resolution. |
| 04–06 · Frame generation | Off, 2× FG, 3× / 4× / 5× / 6× MFG. On the native RTX 4090 sample, choosing 4× preserves the request and shows the 2× limit. The RTX 5090 example at 6× shows 1 rendered and 5 generated frames. FSR allows only Off or 2×. Retain cutscene suspension and distinguish third-party compatibility from native MFG and the trainer. |
| 07–19 · Advanced quality | Shadows 10, lighting 8, RT 5, volumetrics 3, water 8, textures and LOD 23, world detail 16, post FX and display 11, experimental 4. All settings shows all 88 controls. Select a name to see its explanation, canonical key, alias, source and timing. |
| 20–21 · Single and batch edits | Bilingual search, timing and edited-only filters. Batches span pages but only match the active filter. Undefined values are retained. Confirm and undo are available. |
| 22–24 · Run and configuration | Manual choices take precedence over presets. `default` inherits the current preset rather than forcing Off. Performance, High and Ultra specify 57, 72 and 72 settings. Inspect the simulated INI, legacy import, run mode, custom environment and read-only preview. |
| 25 · Home | Return to verify shared multiplier and upscaling behavior. The trainer can be toggled or skipped once without a script-path control. |

71 entries use `Now`, allowing F6 requests when live reload is supported. 17 use `Reset` and normally require a restart, with experimental rebuilds labelled separately. Ultra retains High GI, disables full-resolution volumetric marching and uses 0 for the highest quality on inverted fields.

### Validation, withdrawal and limits

- Ran `cargo test --locked -p victory-game --lib -- settings` (7 passed) and `cargo test --locked -p victory-core --lib -- launcher_config` (11 passed). These existing Rust configuration tests do not establish GPU support for any multiplier.
- Off-repo `node state.cjs` initially timed out on the R1 selector (1); the probe now recognizes both layouts. Initial narrow checks found an overhanging settings link and truncated long touch labels (1). Adjusted spacing and input padding. Final `node checks.cjs` exercised 88 editors and descriptions, aliases, presets, batch scope, rollback and backend switching. `node roundtrip.cjs` checked all 421 non-default values and 576 output combinations. Ran `node layout.cjs` and `node layout.cjs touch`, each covering 782 horizontal layout cases (320–1024 px).
- `node book.cjs` timed out on a disabled model picker and an empty-state-only button (1 each); the capture sequence now reflects control availability. Initial layout checks reported dense-page overflow and Gamma wrapping (1). Tighter spacing and additional break opportunities passed. `python pdf-check.py` used pypdf to check both languages for 88 keys and 421 choices, 120 internal links and 8 external citations. Poppler rendered 50 pages. Visually inspected multipliers, long lists, batch and import screens. The book and check outputs are outside the repository.
- The off-repo `python transaction.py` replayed independent document and preview copies. With the same probe across R1 → R2 → rollback → replay, individual quality editors went 0 → 88 → 0 → 88, and the 4× request went absent → selectable → absent → selectable. Each index contained 0 → 2 → 0 links to this entry across HEAD → R2 → rollback. Original hashes matched. R1 retained. `git diff --check`, bilingual links and anchors, and `cargo xtask policy --staged` with an isolated index (4 documents) passed. Before and after editing, full-tree `cargo xtask policy` returned 1 only for the pre-existing `frame_users.rs` issue recorded in R1. No allowlist changes.
- No changes to the executable, configuration or runtime. No hardware validation of frame generation, FPS, visuals, in-game interaction or performance. Next: review retaining requests above the device cap and switching between category and all-settings views.

<a id="launcher-mfg-r3"></a>

## 2026-12-14-launcher-mfg · R3 / Components & cache

### Missing controls and source check

- `44da3c92`, continuing R2’s sidebar. Opening Components & cache with `node state.cjs` found no MFG Unlocker download button, separate status or direct link from the frame-generation page. That page had only a third-party switch. Download support already exists: `apps/victory/src/main.rs` defines `GetMfg`, and `apps/victory/src/play.rs` uses `get_mfg` to invoke the project fetcher. The native `launcher.rs` control `ID_MFG_UNLOCK` only holds the opt-in preference.
- **Native path**: `victory get-dlss` uses `scripts/get-nvidia-sdks.ps1`, defaulting to Streamline `v2.14.16`. Its 8 DLLs include `sl.dlss_g.dll` and `nvngx_dlssg.dll`. The basic files checked by `has_streamline` are not sufficient to establish FG package completeness. Complete files do not establish device support either. See [Streamline §14](https://github.com/NVIDIA-RTX/Streamline/blob/main/docs/ProgrammingGuideDLSS_G.md).
- **Third-party path**: `victory get-mfg` maps to the [MFG Unlocker v1.7.2](https://github.com/dashdogy/MFG-Unlocker/releases/tag/v1.7.2) pin in `scripts/get-mfg-unlocker.ps1` (about 5 MB), with SHA-256 checks for the archive and the DLL. A pin need not be the latest upstream release. Distinguish installation, the `mfg_unlocker` preference, the result of `load_mfg_if_requested` and actual presentation.

### Review path and implementation boundaries

1. Show the native NVIDIA runtime and optional third-party component separately. Confirm source, pin and checks before downloading. Offer cancellation and retry on verification failure. Installation leaves the preference off. The frame-generation page links to the download when missing. Both pages share one preference after installation. FSR does not use this component.
2. Indicate session status separately: not loaded, pending launch, loaded or load failed. Do not replace files during play. A successful load does not prove extra frames were presented. Leave the actual multiplier unconfirmed without a sample. The top-right selector exposes 8 simulated scenarios. No real installation location is read and no component is downloaded, executed or removed.
3. Starting a child process via `spawn_victory_tool` does not establish a successful download. Wait for exit and recheck the target. Another false-positive risk: `play.rs::load_mods` also calls `crates/victory-gpu/src/streamline.rs`’s `load_mod`, which sets `MFG_LOADED` after any successful load. That shared flag cannot identify a successful MFG Unlocker load. Require a component-specific receipt from the current game process. Do not claim Loaded without one. This is source review, not a reproduced hardware false positive.

### Validation and withdrawal

- `node components.cjs` verified confirmation, cancellation, progress, verification, retry, repair, shared state, FSR exclusion, session receipts and the 88-setting regression check. Observed 0 HTTP requests, 0 browser downloads and 0 page errors after mounting the review. `node layout.cjs` and `node layout.cjs touch` each passed 1380 layout cases.
- Off-repo `node book.cjs` generated the bilingual supplement. `python validate.py` checked project pins, package contents, 12 rendered pages, 34 internal links and 6 source links. Visually inspected initial entry, confirmation, successful loading and retry screens.
- `python transaction.py` checked R2 → R3 → rollback → replay on copies. Both download and status control counts went 0 → 1 → 0 → 1, with matching rollback hashes. Bilingual links, anchors, `git diff --check` and isolated `cargo xtask policy --staged` (4 documents) passed. Full-tree `cargo xtask policy` still reported only the pre-existing `frame_users.rs` issue before and after editing (1). Production code, user settings and allowlists were untouched. No real download or multiplier test. Next: connect the native downloader and dedicated session receipt only after review.
