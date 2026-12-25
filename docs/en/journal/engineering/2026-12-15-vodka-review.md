# Vodka comparison

[简体中文](../../../journal/engineering/2026-12-15-vodka-review.md) · [Journal](../README.md)

## 2026-12-15-vodka-review · R1

Three parallel static reviews of onboarding, compatibility and optimisation. User reports easier play; no GUI, game or matched benchmarks run. git log -1 and git status --short: Victory c4f3e1fb plus local edits (git diff --shortstat: 56 tracked files), Vodka 8ae22b0 clean. git merge-base with both object stores exited 1. Python compared src/**/*.rs relative paths: GPU 37 shared out of 163/173, shader 29 out of 42/73. This measures layout, not code similarity. Both Cargo.toml files declare GPL-3.0-or-later.

Prefer Night Drive tasks.rs and jobs.rs over a wholesale merge. Adapt launcher/src/runtimePlan.ts and preparation.ts: plan required repairs, then prepare and play; cancel or invalidate on input changes. Check map handoff (menumouse.rs) and audio recovery (spatial_fallback.rs) separately before considering a new base.

[Historical runs](../performance/2026-12-14-native-2k-40fps-optimization.md): benchmark watch.rs cold pages first; W16-1 slot savings are not FPS, W16-2/3 withdrawn. Compare clean first run, repeat play and failed dependency recovery, then matched frametimes and visual QA. No runtime changes to revert; retain original configs.

cargo xtask policy exited 1: unrelated finding, no exception added. crates/victory-loader/src/heap_sites/frame_users.rs (2022 hex digits).

## 2026-12-15 · PR #2598 / R2

Supersedes the initial baseline. Stopped 0.7.4; git merge-tree confirmed a render.ts conflict. Initial encoding failure left markers (TS1185); UTF-8 resolution preserved Frame Warp and native DLSS 2x. Fork main fast-forwarded to 926b76c; PR 14873fd MERGEABLE. Build dfc7871 has identical tree. No gameplay test; verify 2x next.

node --test tests/*.test.mjs: 167 OK; cargo test --locked: 292 OK, 8 ignored. scripts/build-release.ps1 -SkipInstaller: OK. vodka.exe --version: 0.7.3 → 0.7.5; ROLLBACK.sh: 0.7.3; live: 0.7.5. cargo xtask policy: frame_users.rs (2022 hex digits).

## 2026-12-15 · MFG / R3

Get-Process: launcher only. Select-String and ConvertFrom-Json: prior 13:25 run loaded the DLL, external DLSS appliedMultiplier=4. plan.rs configure_frame_generation overrides the saved preference for recognised RTX 4090 2x. Check current PID next launch; no changes to revert.

## 2026-12-15 · MFG UI / R4

Local only, 14873fd + working changes. render.ts runtimeNote: verified packages previously hid the route. runner.rs execute records the child request; frameMetrics.ts updateFgRoute separates DLL loading from the latest DLSS report. RTX 4090 fixture: blank → native 2× / Unlocker 4× → blank on rollback, original hash restored. Fixed missing translations and DOM fixture failures. No GUI or gameplay validation; verify both modes next.

node --test tests/*.test.mjs: 169 OK; cargo test --locked: 292 OK, 8 ignored; pnpm run build + cargo build --release --locked: OK. cargo xtask policy: frame_users.rs (2022 hex digits).

R4 · 2026-12-15: File.Replace replaced only the local launcher. Get-FileHash matched R4 and the backup matched the old launcher. vodka.exe --version returned 0.7.5 before and after; no game run.

## 2026-12-15 · Full PSO / R5

Slow start: prior Full reported 25,758 pipeline checks, not just shaders. Graphics checks can pair stubs. One startup loaded all 3,520 objects from blobs; render phases reached 5,062, none made without a blob. Do not equate startup time with driver compilation. [D3D12 cached state](https://learn.microsoft.com/windows/win32/api/d3d12/ns-d3d12-d3d12_cached_pipeline_state) is not a live object.

A separate handoff prototype failed Rust E0277 and was discarded. Integrated [#2330](https://github.com/skuza-oss/vodka/pull/2330) with credit in [#2636](https://github.com/skuza-oss/vodka/pull/2636), 787b410. prepare_shaders → prepare_full_history → prepare_recorded. Full shares the logical CPU budget, retaining AMD and memory guards. ShaderStats and updateShaderDrawer separate stages. No history means no PSOs. git push: fork main 523c7fb includes #2598 and #2636. Local 1dacf16 adds the previous MFG indicator only.

Synthetic 100/100 shaders then 5/20 PSOs showed 25%. node --test tests/*.test.mjs: 168 passed, combined 171. cargo test --locked -p larp --bin vodka: 106 passed, 1 ignored; cargo test --locked -p larp-gpu --lib pipeline:: — 138 passed, 2 ignored. Full GPU suite: 1057 passed, 39 ignored; both Frame Warp telemetry and texture reader sizing also failed on a fresh v0.7.5 GPU baseline. Strict clippy blocked by existing abc.rs:100. No gameplay timing. Compare repeated Full on the same history, then measure startup; keep the original installation for rollback.

R5 · scripts/build-release.ps1 -SkipInstaller: 1dacf16 archive verified. prepare-shaders --help showed the old baseline and rollback text vs recorded PSOs in the preview. Isolated rollback and reapplication hashes matched. cargo xtask policy still flags 2022 hex digits in frame_users.rs.

## 2026-12-15 · VISE Menu / R6

Wardrobe hub: 20 untranslated fields in the baseline offline page builder. Missing exact strings and composed counters, not a font failure. Updated menu_i18n.cpp translate_zh_cn_dynamic and menu_ui.cpp localize_menu_page. Covered 65 pages including 9 model and 43 wardrobe categories, excluding raw identifiers and individual product names from the coverage claim. C2065 fixed by reordering helpers. Both local installations verified by hash; isolated rollback matched original. No gameplay test. Check text fit and remaining names in game.

cmake --build build-zh --config Release --target vise_menu_asi vise_menu_ui_tests vise_menu_portable_tests --parallel 12: OK. vise_menu_ui_tests: PASS; vise_menu_portable_tests: 40/40. cargo xtask policy: frame_users.rs (2022 hex digits).

2026-12-15 · R7: User confirmed PSO validation. Replaced only the two main installation executables, preserving settings and plugins. prepare-shaders --help now mentions recorded PSOs. Rollback on a copy restored the original help and hashes. Get-FileHash matched the preview; gameplay not rerun.

## 2026-12-15 · VISE Menu / R8

Corrects the scope of [R6](#2026-12-15--vise-menu--r6): that branch audit missed world_zones. VISE 81f76bf plus local changes. Compared identical offline inputs through localize_menu_page: 79 fixed routes plus recursive targets and fallback cases, 316 IDs (including an alias), 80,051 nonempty fields with all genders. 43,351 changed. Added menu_zh_extra.inl, zh_menu_fields, translated telemetry and fallback measurements. world_zones: 24 → 0 English-only candidates among 36 fields. No titles, descriptions or input prompts without Chinese in the fixture. 7,576 Latin candidates remain including repeated raw model IDs, vehicle codes, units and English language choice. This does not measure wording quality or cover every live state.

cmake --build build-zh --config Release --target vise_menu_asi vise_menu_ui_tests vise_menu_portable_tests vise_menu_missions_anims_stats_tests vise_menu_overlay_tests --parallel 12: OK. UI, portable (40/40), missions/anims/stats, overlay: PASS.

Binary string probe: 0/9 → 9/9 → 0/9 on rollback copy with original hash → 9/9 installed. Secondary PSO folder absent at deployment; only the main plugin replaced. No game run. Next: inspect clipping and live data in the game. cargo xtask policy: prior frame_users.rs finding (2022 hex digits).

2026-12-15 · R9: R8 model ID follow-up. External Chinese locale, 136 bilingual name matches (not identity proof), others existing, manual or inferred. vise_menu_ui_tests across 316 routes: Chinese plus original ID 2188 → 9276 → rollback 2188 → reapplied 9276. No live check. Local only. cargo xtask policy still flags frame_users.rs.

R10 · 2026-12-15: Python recheck of R9 offline fields: 402+402+3 vehicle rows have Chinese names; 162 wardrobe rows show only item or outfit plus hash. Static inspection of scarlett_runtime.cpp shows live fallbacks. No live test or plugin changes. Next: inspect item name sources.

2026-12-15 · R11: R10 counted 162 bare hashes; including variants, 194. Local paired resource lookup matched 6074 base names by unique English text, not ID. MenuI18n::translate_locked, localize_menu_page. UI audit: 316 routes, 9276 bilingual ped rows; generic hash labels 194 → 0 → 194 on rollback. Release installed, no live test. vise_menu_ui_tests PASS; vise_menu_portable_tests 40/40. cargo xtask policy: frame_users.rs.
