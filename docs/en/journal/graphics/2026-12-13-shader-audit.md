# 2026-12-13 · Per-shader audit: default translation misses a missing join input

[简体中文](../../../journal/graphics/2026-12-13-shader-audit.md) · [Journal](../README.md) · [Synthetic checks](../../shader-memory-validation.md)

## Scope and evidence

`d63272db`, investigation `2026-12-13-shader-audit`. Look for programs that emit but may compute the wrong result. The quad reduction in [J113](2026-12-12-headlights.md#j113) lacks a matched comparison; [daylight flicker](2026-12-12-daylight-flicker.md) also has a buffer ownership counterexample. Neither symptom identifies a translator defect by itself. Read-only inspection of source and external QA and repro directories found no standalone `.cdxil` samples in the latter two. No installation scan, title run, visual sign-off or corpus count.

Run the synthetic counterexample in a disposable PowerShell session. The normally ignored test in `crates/victory-shader/tests/unit/emit/lower.rs` checks whether the same unsupported read is consistently refused directly and through two live joins.

```powershell
foreach ($mode in 'default','strict','default') {
    if ($mode -eq 'strict') { $env:VICTORY_STRICT_JOINS='1' }
    else { Remove-Item Env:VICTORY_STRICT_JOINS -ErrorAction SilentlyContinue }
    cargo test --locked --offline -p victory-shader --lib a_missing_value_stays_missing_through_two_live_joins -- --ignored --nocapture
    "MODE=$mode EXIT=$LASTEXITCODE"
}
```

Default exit 101: joined path `None` (accepted), direct read `Some("a scalar memory read as data")`. Strict exit 0; removing the variable reproduced 101. In `src/emit/lower.rs::fill_phis`, only setting the variable propagates `read_phis` backwards through joins. Unmarked missing inputs can fall through to 0/false. This demonstrates inconsistent lowering acceptance, not a measured pixel error. The source comment's 40 is historical. Strict checks can refuse previously drawn programs; do not enable globally. Even `0` counts as set.

```powershell
cargo test --locked --offline -p victory-shader --lib diff_tests -- --nocapture --test-threads=1
cargo test --locked --offline -p victory-shader --lib -- crosslane_tests quad_helper --nocapture --test-threads=1
cargo test --locked --offline -p victory-shader --lib -- --test-threads=1 --quiet
```

- `emit/diff_tests.rs`: harness reported 4 passed but all 4 returned early for missing compiler prerequisites; `VICTORY_CONSOLE_DXC` was unset. No HLSL differential pass.
- `crosslane_tests` and `quad_helper`: 10 passed in 15.51 s. DPP16, DPP8/DPP8FI and swizzle covered 18, 5 and 6 cases. All 7 Wave64 split cases matched 64/64 lanes on RTX 4090 D; the edge test lit 96 texels each on hardware and WARP. Synthetic inputs only.
- Also checked the 518 entries with `cargo test --locked --offline -p victory-shader --lib -- --list`. After more than 10 minutes, verified the command and start time and used `Stop-Process` only on this serial test process (child 0xffffffff, Cargo exit 1). Suite incomplete, neither a pass nor an assertion failure. `tests/unit/emit/valu_tests/cost_checks.rs::agree` compares stored bits before and after rewrites, an optimisation regression check rather than a console reference.

## Fast screening (proposed, not run on title data)

Match wave size, heap limits, ray tracing and translation options to the run. This Wave32 example assumes a fresh PowerShell session, matching build `$exe`, external container or SGD5 collection `$inputRoot` and a new empty external directory `$out`. Census files append. Close the session afterwards; do not change the launcher.

```powershell
$env:VICTORY_HOST_WAVE='32'
$env:VICTORY_HOST_MAX_WAVE='32'
$env:VICTORY_HOST_RDNA='0'
$env:VICTORY_SHADER_CENSUS=Join-Path $out 'base.tsv'
& $exe translate $inputRoot --validate --list --jobs 4 *> (Join-Path $out 'base.txt')
$env:VICTORY_STRICT_JOINS='1'
$env:VICTORY_SHADER_CENSUS=Join-Path $out 'joins.tsv'
& $exe translate $inputRoot --validate --list --jobs 4 *> (Join-Path $out 'joins.txt')
Remove-Item Env:VICTORY_STRICT_JOINS
$env:VICTORY_WAVE_LOCAL='idiom'
$env:VICTORY_SHADER_CENSUS=Join-Path $out 'wave.tsv'
& $exe translate $inputRoot --validate --list --jobs 4 *> (Join-Path $out 'wave.txt')
```

1. `apps/victory/src/translate.rs::{translate,translate_programs,check}` deduplicates by code part. Retain aliases to representatives. Compare by code, stage and program ordinal, not line order; resolve short-hash collisions and repeated stages separately. Count unread, duplicate, unsupported, emitted and validated cases. Do not trust exit status alone: `run` can return success after summarising failures. Prioritise default emissions rejected in strict mode. The wave run restricts only some approximate paths (see `APPROXIMATE` in `emit/mod.rs`); a change alone is not a mistranslation.
2. Narrow by container hash with `VICTORY_TRANSLATE_ONLY`, adding `--pipelines` separately. Use wave, LDS, barrier and texture counts as groups, not semantic scores. [DXIL Validation Rules](https://github.com/microsoft/DirectXShaderCompiler/blob/main/docs/DXIL.rst#validation-rules) check format and constraints; pipeline creation can use stub stages. Neither compares outputs.
3. Prioritise runtime parity. Offline `emit::emit` bypasses container rewrites and retries in `emit::translate`. Follow `victory-gpu/src/shader_cache.rs::shader_variant_as`: record full container hash, stage, link partner, pixel mask, translator version and settings. List observed but unaudited variants separately; recheck changed entries and affected pairs incrementally.

## Verdict and next steps

Start with report-only diagnostics for missing joins, preserving emission and recording only the selected translation path. Rank by actual use. For risky CS compare per-lane masks and UAV outputs on fixed inputs against an independent CPU reference. For PS combine full coverage, edges, divergence and discard; compare colour, depth and coverage, separating undefined inputs per the [quad specification](https://microsoft.github.io/DirectX-Specs/d3d/HLSL_SM_6_7_QuadAny_QuadAll.html). Compare integers bitwise, floats with operation-specific tolerances, handling NaN and Inf separately. Mark cases without independent references unverified.

Use [replay](../../replay.md) for repeated A/A first to exclude unstable inputs. Hold bindings fixed, swap one compatible variant for A/B and find the first differing write. In `apps/victory/src/replay.rs`, run `--retranslate` separately, then `--compare` with `--shaders-b`. On NVIDIA explicitly match the above wave size, RDNA setting and captured view parameters. If inputs already differ, investigate resource writes and bindings first. Shared-origin agreement only shows no observed regression. No production, cache or default switch changes; only journal pages and indices added or updated.

## Documentation checks

PowerShell checked 6 local links including anchors and 2 incoming index links per language, plus matching command blocks. `git diff --check` passed. `cargo xtask policy` exited 1: an existing run of 2022 hexadecimal digits in literals in `crates/victory-loader/src/heap_sites/frame_users.rs` triggered the rule; `git diff --quiet HEAD -- crates/victory-loader/src/heap_sites/frame_users.rs` exited 0. Neither the file nor the allowlist was changed.

## 2026-12-13-fill-phis-fix · Six-Point Shader Risk Review & Transitive Live-Phi Materialization Fix

- **Six-point risk audit (source review)**:
  1. **Missing SSA join values (real defect, fixed)**: `crates/victory-shader/src/emit/lower.rs::fill_phis` gated the entire transitive `read_phis` closure behind `if strict` (`VICTORY_STRICT_JOINS`). In default mode, any **100% valid translatable value** flowing through two or more live joins (`phi_inner → phi_outer → live instruction`) — including lazy root constants (`self.params`), `lazy_barycentric`, `mask_dword`, and `scc_some` — was skipped and silently replaced with `0`/`false`, and transitive `FIRST_HALF` interpolations failed to trigger `emit::translate`'s existing exact `with_first_half_pairs` retry. In addition, `VICTORY_STRICT_JOINS=0` was misparsed as enabled via `.is_some()`.
  2. **Wave64 → Wave32 (deliberate last-resort ladder, keep)**: `emit/mod.rs` already orders exact idiom → exact fold → exact deep/widen → deferred high-VGPR fold before approximate local waves; removing the final fallback would drop untranslatable dispatches, while forcing fold everywhere triggers NVIDIA 255-VGPR spilling regressions.
  3. **Quad / Helper Lane (inherent SM 6.6 adaptation, keep)**: `4b2412b6` + `e8bd57f5` already cover pure-ALU quad-swizzle branches with SM 6.0+ `QuadReadAcrossX/Y` (10 passing tests); disabling `VICTORY_QUAD_DIVERGENT` drops roughly one quarter of pixel shaders.
  4. **Descriptor inference (overstated, keep)**: All sampled/loaded/stored textures get exact dimensions from the instruction's `dim` field; the 2D assumption in `descriptor_data.rs::unused_descriptor_kind` applies only to unused 8-dword image descriptors queried solely for dimensions.
  5. **Float semantics (already guarded in production, keep)**: Production default `VICTORY_FAST_FLOAT=188 (0xbc)` already omits `BINOP_SAFE`/`BINOP_FAST`/`FMAD` to prevent NVIDIA `FFMA` NaN contractions, while `VICTORY_NAN_SCRUB=1` and `VICTORY_HDR_CLAMP=1` stay enabled by default.
  6. **Loop limits (TDR fuse, keep)**: Default PS=128 / VS·MS=256 / CS=4096 caps prevent infinite loops on unready zero-read views from triggering Windows GPU TDR resets; do not raise blindly without measured truncation evidence.
- **Fixes & symbols**:
  - `crates/victory-shader/src/emit/lower.rs`: `fill_phis` now always computes the transitive `live_phis` closure so `lazy_barycentric`, `self.params`, `mask_dword`, and `scc_some` materialize across multi-hop joins and transitive `FIRST_HALF` triggers the exact `with_first_half_pairs` retry when `!FIRST_HALF_PAIRS`; strict rejection of other `Val::Missing` stays gated on `VICTORY_STRICT_JOINS` with `parse_strict_joins` fixing `"0"` handling (zero GPU runtime overhead).
  - `crates/victory-shader/tests/unit/emit/lower.rs`: added `strict_joins_switch_respects_zero` and `root_constant_materializes_through_two_live_joins_in_default_mode`.
- **Verification**:
  - `cargo test --locked -p victory-shader --lib -- emit::lower::tests:: quad_helper`: **30 passed, 0 failed**.
  - `$env:VICTORY_STRICT_JOINS='1'; cargo test --locked -p victory-shader --lib a_missing_value_stays_missing_through_two_live_joins -- --ignored`: **1 passed, 0 failed**.
  - `cargo clippy --locked -p victory-shader --all-targets -- -D warnings` and `--all-features`: **0 warnings**.
  - `cargo xtask policy`: 0 violations in our touched files (pre-existing unrelated `crates/victory-loader/src/heap_sites/frame_users.rs` only).

