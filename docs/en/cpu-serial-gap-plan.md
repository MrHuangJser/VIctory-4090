# CPU serial gaps: a comparison plan

[简体中文](../cpu-serial-gap-plan.md) · [Docs](README.md)

This is an experiment plan, not a default profile. One run had a 6.5–9.5 ms gap beyond the larger of submission and GPU time. Their intervals do not start together. Find the non-overlapping work on a timeline first.

## Baseline

Track `cpu_submit_ms`, `gpu_busy_ms`, GPU gaps, waits, list counts and landing on the same route. Thread-milliseconds are not elapsed frame time. Separate normal, turning and streaming windows.

## Five independent questions

1. **S1 Split** by cost rather than count. Check dependencies around RT, fences and wait boundaries.
2. **S2 Prepare early** only where final descriptors are irrelevant. Leave mutable state until submission.
3. **S3 Merge** adjacent small lists within a batch. Measure merging independently of CCD affinity.
4. **S4 Wait** per shadow in `wait_send_taken()` while preserving read-after-write dependencies for aliases.
5. **S5 Shorten locks** around `host.submitted` without changing release, signalling or present order.

## Rejection criteria

Reject shifted waits, worse P95, device errors and visual regressions. Apply [tiered acceptance](testing-layout.md) and compare [J075 and J076](journal/memory/2026-12-09-watermarks.md#j075).

[Original evidence](../cpu-serial-gap-plan.md#evidence) (historical material, not current guidance).
