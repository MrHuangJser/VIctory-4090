# Upscaling and frame generation: validation guide

[简体中文](../upscaler-validation.md) · [Docs](README.md)

Use synthetic inputs without title files. Start a fresh process and record adapter, driver, SDK, mode and output size. Capability, SR readback and combined presentation are different evidence.

## 1 · SR in isolation

```text
victory.exe upscaler-check --validate --output 1920x1080
```

Set `VICTORY_STREAMLINE_DIR` and `VICTORY_DLSS_MODE`. The two reference colours are (0.125, 0.25, 0.5) and (0.75, 0.5, 0.25). Depth is 0.5, motion zero and exposure 1. Poison the FP16 output with NaNs before evaluation and readback.

Every RGB component must be finite and within [-0.1, 2.0]. Per-channel means in the outer quarters must be within 0.02 of the references. There is no colour oracle for alpha or the transition. The unpadded hash is not a portable golden value.

The default 12 iterations include three warm-ups. `--iterations` accepts 4–48. Time includes CPU recording, submission and waiting, not GPU time alone. With `VICTORY_CHECK_SKIP_EVALUATE=1` the check should fail. Require both `Readback PASS` and `Streamline shut down: ok (0)` for a pass.

<a id="combined"></a>

## 2 · Combined SR and FG

```text
victory.exe upscaler-check --validate-framegen --combined --output 1920x1080 --frames 120 --focus-wait 60
```

Keep the window in front. SR feeds HUD-less colour and composition. Check tokens, first and last readbacks, FG status, accepted presents and displayed counts. `--lifecycle` covers seven phases. Replacing the fixture between phases is not seamless live switching.

Combined mode accepts 30–18,000 frames; FG alone is limited to 600. Do not mix standalone `--validate` with `--present`. Record requested `VICTORY_FRAMEGEN_X` and observed output. Distinguish strict failure from authorised degradation.

## 3 · Negative controls and limits

`VICTORY_CHECK_MOTION=1` moves the split boundary. Use `VICTORY_CHECK_FG_CAP_2`, `VICTORY_CHECK_SR_INIT_FAIL` and `VICTORY_CHECK_DEGRADE` to distinguish limits, initialisation failure and allowed fallback. Vary one condition at a time. Static colour does not verify motion quality, scanout, leaks or device-loss recovery.

<a id="evidence"></a>

<details>
<summary>Historical evidence · old instructions and estimates are not current guidance</summary>

**Deterministic DLSS SR check**

`victory upscaler-check --validate --output 1920x1080` runs an original
synthetic fixture without title files. Set `VICTORY_STREAMLINE_DIR` to an
official, signed NVIDIA Streamline runtime and `VICTORY_DLSS_MODE` to `dlaa`,
`quality`, `balanced`, `performance` or `ultraperformance`.

Unlike the original `--device` smoke check, validation initializes all inputs
and reads back the entire FP16 output. The fixture has two constant RGB regions
(0.125/0.25/0.5 and 0.75/0.5/0.25), depth 0.5, zero motion and explicit exposure
1. The output starts as NaN. Every output RGB component must be finite and in
[-0.1, 2.0]; means in the outer quarters must match all three reference channels
within 0.02. Alpha and the split's transition region have no colour oracle.
The BLAKE3 digest excludes row padding; it is evidence, not a portable expected
hash across drivers or models.

The requested mode is queried once and its exact SDK-recommended render size
is used. The check does not query unsupported Ultra Quality. Normal application
mode selection is unchanged. SR-only validation cannot be combined with
`--present`, and it does not exercise FG/MFG. Output dimensions are bounded to
7680 per axis; unsupported SDK sizes fail with a nonzero exit status.

**Timing and memory**

Default `--iterations 12` performs three warm-up evaluations and nine measured
evaluations in one process, with resources allocated outside the timed loop.
Accepted counts are 4 through 48. Each submission is synchronously completed.
Reported p50/p95 include CPU recording, submission and waiting for GPU
completion, but exclude texture setup, readback and output validation. These
are **not GPU timestamp measurements**, throughput estimates or game frame
times. Initialization and all three warm-up times are reported separately.
The camera is reset for each evaluation; temporal convergence is not measured.

The process-local DXGI local/nonlocal budget and usage snapshots before fixture
allocation and after evaluation include SDK and fixture allocations. They are
not proof of a leak or of steady-state memory reclamation.

**Failure and lifecycle checks**

Missing runtime, unsupported SR, invalid output, device failure and failed
shutdown are errors with a nonzero exit status. Successful checks print both
`Readback PASS` and `Streamline shut down: ok (0)`. The original capability-only
check now also calls `slShutdown`, without creating a device just to shut down.
Use a fresh process per invocation: the underlying host/SDK globals do not
support same-process reinitialization.

For a negative control, set `VICTORY_CHECK_SKIP_EVALUATE=1` and run `--validate`.
The command still initializes the fixture but skips evaluation; the untouched
NaN output must fail. Unset it for actual validation. CPU tests also reject flat
output, poisoned output, wrong channel values and incomplete readbacks.

This is a bounded SR data-path and coarse colour-reference check. It does not
validate moving scenes, jitter conventions, edge reconstruction, presentation,
temporal image quality, device-loss recovery or compatibility with any title.

**Recorded validation (2026-11-28)**

On upstream main `64d4931b3dd90305134512b805fc98f04119fb6e`, implementation
`f9eecdf37fdaaa0f8a2a3012582460c950199e07` was tested on Windows 26300,
RTX 5090 (driver 621.24), Ryzen 9 9950X3D, Streamline 2.14.16 / NGX 310.9.16
(official release; all 16 runtime DLL signatures valid).

- 1920x1080, 2560x1440 and 3840x2160, each with DLAA, Quality, Balanced,
  Performance and Ultra Performance: 15/15 passes, 12 evaluations per run.
- Two additional 1080p Quality processes passed: 17 successful processes and
  204 evaluations total, final full-output readback per process. All successful
  processes shut down cleanly, without runtime WARN/ERROR messages or timeouts.
- Missing runtime and skipped evaluation each returned 1 as expected. The latter
  detected NaN at pixel 0 and still shut down cleanly. Capability-only query
  returned 0 and reported successful shutdown. All 20 case expectations passed.
- The three independent 1080p Quality readbacks had identical BLAKE3
  `66afde1c27fdb5af577813bbb2951134bb6c69da3dbf5e129affffa7adf39d75`.
  Their synchronized host p50/p95 milliseconds were 0.585/0.832, 0.537/0.617
  and 0.545/0.608. These nine-sample measurements are not comparative FPS claims.
- The 15-case matrix's p50 values ranged from 0.484 to 1.108 ms. Initialization
  was about 9.9–10.0 seconds; first evaluation/model startup is reported separately
  and excluded from those p50s. This change amortizes setup within the probe; it
  does not claim to accelerate NVIDIA's initialization or application rendering.
- `cargo test -p victory-gpu --lib --locked streamline:: -- --test-threads=1`:
  15 passed, including two new checker tests. Scoped all-targets Clippy exited 0
  with existing warnings, none in the new probe modules. Asset policy passed.

Related #237 addresses FG option switching and refusal messages. This change
does not include those fixes. A merge-tree check against #237 retained only its
existing conflict with main in `streamline/fsr.rs`; the probe reads shared plan
state so it does not depend on #237's changed initialization return type.
After that return-type decoupling, the final source was rebuilt: all 15 focused
unit tests passed again, and a fresh 1080p Quality process passed 12 evaluations,
full readback (the same digest above) and shutdown. The full 15-mode/size matrix
was not repeated for this capability-state lookup change.

---

**Combined SR and frame-generation validation**

Run `upscaler-check --validate-framegen --combined --output 1920x1080 --frames 120 --focus-wait 60`. Keep the test window in front. Select SR with `VICTORY_DLSS_MODE` and supported FG multipliers with `VICTORY_FRAMEGEN_X`; `--lifecycle` exercises the existing seven phases. Combined runs accept 30..18000 frames; FG-only keeps its 600-frame bound.

Each frame evaluates SR at the SDK optimal render extent. The FP16 output feeds both HUD-less FG and the existing two-plane compositor with transparent UI, producing the RGBA8 swapchain input. Depth 0.5, zero motion and stationary split colours are initialized. History resets at phase start. First/final SR readbacks check all RGB pixels for finite/range validity and compare outer-quarter means with references. `VICTORY_CHECK_SKIP_EVALUATE=1` must fail on poisoned output. FG focus/count/DXGI acceptance is inherited from PR #527 (head 111c14ee32b0ab2165b99f78a06aeef4a0264597).

Each frame uses one frame-token index for the SR constants, the FG constants and the present markers (`VICTORY_CHECK_SPLIT_TOKEN=1` restores the earlier separate SR counter, for A/B only). SR is waited for by default, as every default-mode host submission is; `VICTORY_CHECK_SR_ASYNC=1` sends it unwaited on the direct queue, ordered before the compositor's present and fenced before its list is reset or its textures released. Each phase also logs its five slowest measured intervals with the advance/present/settle split, sleep lateness and SDK frames shown, the sampled local-VRAM usage peak, and the process private commit, peak private commit and peak working set (process-lifetime peaks).

Readback reserves packed output storage before mapping and restores the actual entry resource state in the copy submission. Combined readback uses one synchronized submission instead of three. The SR-only wrapper retains its UAV entry state. Boundary logs distinguish readback and CPU inspection from measured presents.

**Validation**

Owner-run Windows RTX 5090 synthetic validation on a local integration of #527 plus this patch: debug build and four focused probe unit tests pass; scoped all-targets Clippy exits 0 with warnings; asset policy passes (293 files). Positive 120-frame combined smoke and expected skip-SR failure pass. Baseline and optimized matrices each pass five processes: 600-frame 2x and 6x, seven lifecycle phases, and two 3600-frame 2x runs. Matching frame-count SR hashes agree. Optimized executable SHA256: AB38669B2FBB6FB238497D2B1BF4D9DBBC4022E3AC464E4199666D5BAD61D3EC.

The 1 Hz sampled end-stage private-memory increment drops from 46.78 MiB to 31.62/31.63 MiB, approximately 15.15 MiB less. This is not a percentage reduction in whole-process memory or VRAM, and instantaneous peak memory is not established. Long-run host p50 is 0.920/0.922 ms before and 0.923/0.919 ms after; no FPS gain is claimed. One optimized lifecycle interval maximum of 42.739 ms is retained. Readback plus CPU checking takes about 0.53 s in this debug build outside measured frames; no matched before/after speed claim.

**Limits**

Static synthetic output does not establish generated-image quality, per-frame pixel correctness, physical scanout or leak freedom. Errors fail strictly; graceful fallback and device-loss recovery are not implemented. Repeat runs use fresh processes, not same-process SDK reinitialization. Lifecycle fixture replacement disables FG between phases and does not establish uninterrupted production toggling. Fullscreen, multi-minute stress, full-workspace/all-features suites and the 18000-frame maximum were not tested. Public contribution transplantation is checked separately from the tested local integration; it is not a new hardware run.

**Follow-up integration**

SR and FG now share a frame-token index. `VICTORY_CHECK_SR_ASYNC=1` opts into submitting SR without an immediate CPU wait; the default remains synchronous. The fixture waits on its own fence before reusing its command allocator or destroying resources. A Signal failure after submission, a failed fence wait, or device removal uses the existing fatal GPU failure path. These failures are not graceful fallback or recovery: continuing teardown without established completion would be unsafe.

Slow-interval and process peak-memory diagnostics are included. The earlier 21-case RTX 5090 matrix on the follow-up source covered SR modes, 1080p/1440p/4K, supported FG multipliers, repeated processes, lifecycle, debug layer/GBV, and one 18000-frame run. That evidence supersedes the earlier untested-maximum statement for that revision only. Final integration checks are recorded separately; no temporal-quality or leak-free claim is added.

**Opt-in acceptance extensions**

`VICTORY_CHECK_DEGRADE=1` permits two initialization-time degradations: an FG request above the observed SDK maximum continues SR with FG off, and an SR fixture initialization error continues the existing native-resolution FG fixture. Default remains strict. Probe controls `VICTORY_CHECK_FG_CAP_2=1` restrict observed FG capability to at most2x, and `VICTORY_CHECK_SR_INIT_FAIL=1` injects an SR initialization error. These are controlled test scenarios, not proof of every driver/runtime failure mode. Runtime SR evaluation failures and unavailable FG runtime initialization still fail strictly.

`VICTORY_CHECK_MOTION=1` moves a split-colour boundary one render pixel per frame with matching horizontal motion vectors. Every frame's SR output is checked for finite values and reference mismatch away from an8-output-pixel edge band (RGB tolerance0.05, at most0.1% bad checked channels). A unit negative control rejects stale/frozen reference positions and NaN. This is a narrow moving SR correctness check; the ignored edge band, disocclusion quality and generated FG image pixels are not validated. Full readback makes it unsuitable for timing/performance measurements.

`tools/vn03e-recover.ps1 -Exe <victory.exe>` supervises fresh probe processes, bounded to1..3 attempts and10..300seconds per child. Success requires a zero exit, SR readback, FG PASS and orderly shutdown. Timeout children are terminated and reaped; exhaustion returns1. Configure official runtime and reserve GPU before using it. Optional `-FaultExe`/`-PersistentFault` are test controls for a separately built fault-injection executable; they are not a production device-reset mechanism.

Final RTX5090 checks: FG-cap strict/degraded, SR-init strict/degraded and60-frame moving-reference cases all met expected verdicts. Recovery fault->healthy passed on attempt2; persistent fault stopped after2 attempts with exhaustion.5focused CPU tests, strict scoped all-target Clippy, build, and asset policy306files passed on the private integration. New GPU results do not include GBV or generated-frame image capture. Process-level recovery was owner-selected; same-process SDK/device reconstruction remains a separate future project.

</details>

Implementation: [`crates/victory-gpu/src/streamline/probe.rs`](../../crates/victory-gpu/src/streamline/probe.rs) · [`crates/victory-gpu/src/streamline/probe/combined.rs`](../../crates/victory-gpu/src/streamline/probe/combined.rs)
