# Diagnostics, capture and replay

[简体中文](../../reference/diagnostics.md) · [Docs](../README.md)

Back to [environment index](../env-switches.md). One source reference per literal, not a promise of launcher support. Inspect the reader for unspecified defaults.

| Name | Type / read convention | Source |
| --- | --- | --- |
| `VICTORY_AB` | numeric / tuning | [`crates/victory-gpu/src/ab.rs`](../../../crates/victory-gpu/src/ab.rs) |
| `VICTORY_BARRIER_STATS` | bool | [`crates/victory-gpu/src/barstat.rs`](../../../crates/victory-gpu/src/barstat.rs) |
| `VICTORY_BARRIER_TEST` | mode / string | [`crates/victory-gpu/src/copystat.rs`](../../../crates/victory-gpu/src/copystat.rs) |
| `VICTORY_CALL_STATS` | bool | [`crates/victory-gpu/src/copystat.rs`](../../../crates/victory-gpu/src/copystat.rs) |
| `VICTORY_CAPTURE` | path | [`crates/victory-gpu/src/capture.rs`](../../../crates/victory-gpu/src/capture.rs) |
| `VICTORY_CAPTURE_AHEAD` | bool | [`crates/victory-gpu/src/capture.rs`](../../../crates/victory-gpu/src/capture.rs) |
| `VICTORY_CAPTURE_FRAMES` | numeric / tuning | [`crates/victory-gpu/src/capture.rs`](../../../crates/victory-gpu/src/capture.rs) |
| `VICTORY_CAPTURE_ON_REQUEST` | bool | [`crates/victory-gpu/src/capture.rs`](../../../crates/victory-gpu/src/capture.rs) |
| `VICTORY_CAPTURE_WORLD` | bool | [`crates/victory-gpu/src/capture.rs`](../../../crates/victory-gpu/src/capture.rs) |
| `VICTORY_CAPTURE_WORLD_ALSO` | mode / string | [`crates/victory-gpu/src/capture.rs`](../../../crates/victory-gpu/src/capture.rs) |
| `VICTORY_CAPTURE_WORLD_SECONDS` | duration / interval | [`crates/victory-gpu/src/capture.rs`](../../../crates/victory-gpu/src/capture.rs) |
| `VICTORY_CARD_METER` | mode / string | [`crates/victory-gpu/src/cardmeter.rs`](../../../crates/victory-gpu/src/cardmeter.rs) |
| `VICTORY_CARD_METER_NAMES` | bool | [`crates/victory-gpu/src/cardmeter.rs`](../../../crates/victory-gpu/src/cardmeter.rs) |
| `VICTORY_CARD_METER_PIPELINES` | bool | [`crates/victory-gpu/src/cardmeter.rs`](../../../crates/victory-gpu/src/cardmeter.rs) |
| `VICTORY_COPY_MODE` | mode / string | [`crates/victory-gpu/src/copystat.rs`](../../../crates/victory-gpu/src/copystat.rs) |
| `VICTORY_DUMP_RAW` | bool | [`crates/victory-gpu/src/capture.rs`](../../../crates/victory-gpu/src/capture.rs) |
| `VICTORY_DUMP_TARGETS` | bool | [`crates/victory-gpu/src/capture.rs`](../../../crates/victory-gpu/src/capture.rs) |
| `VICTORY_EMIT_DUMP` | mode / string | [`apps/victory/src/translate.rs`](../../../apps/victory/src/translate.rs) |
| `VICTORY_FAULT_BOOK` | mode / string | [`crates/victory-gpu/src/faultbook.rs`](../../../crates/victory-gpu/src/faultbook.rs) |
| `VICTORY_FAULT_BOOK_AT` | mode / string | [`crates/victory-gpu/src/faultbook.rs`](../../../crates/victory-gpu/src/faultbook.rs) |
| `VICTORY_FETCH_CHECK` | bool | [`crates/victory-gpu/src/host/torn.rs`](../../../crates/victory-gpu/src/host/torn.rs) |
| `VICTORY_GPU_RECORD` | See source | [`crates/victory-gpu/src/host/recorder.rs`](../../../crates/victory-gpu/src/host/recorder.rs) |
| `VICTORY_GPU_RECORD_CODEC` | See source | [`crates/victory-gpu/src/host/recorder.rs`](../../../crates/victory-gpu/src/host/recorder.rs) |
| `VICTORY_GPU_RECORD_CQ` | See source | [`crates/victory-gpu/src/host/recorder.rs`](../../../crates/victory-gpu/src/host/recorder.rs) |
| `VICTORY_GPU_RECORD_FPS` | See source | [`crates/victory-gpu/src/host/recorder.rs`](../../../crates/victory-gpu/src/host/recorder.rs) |
| `VICTORY_GPU_RECORD_LOSSLESS` | See source | [`crates/victory-gpu/src/host/recorder.rs`](../../../crates/victory-gpu/src/host/recorder.rs) |
| `VICTORY_GPU_RECORD_SKIP_INTRO` | On; 0 disables | [`crates/victory-gpu/src/host/recorder.rs`](../../../crates/victory-gpu/src/host/recorder.rs) |
| `VICTORY_GPU_RECORD_TRIGGER` | See source | [`crates/victory-gpu/src/host/recorder.rs`](../../../crates/victory-gpu/src/host/recorder.rs) |
| `VICTORY_MEMORY_MAP` | bool | [`crates/victory-gpu/src/copystat.rs`](../../../crates/victory-gpu/src/copystat.rs) |
| `VICTORY_MEM_PROBE` | mode / string | [`crates/victory-gpu/src/memprobe.rs`](../../../crates/victory-gpu/src/memprobe.rs) |
| `VICTORY_POP_ALL` | bool | [`crates/victory-gpu/src/popwatch.rs`](../../../crates/victory-gpu/src/popwatch.rs) |
| `VICTORY_POP_FOLDER` | path | [`crates/victory-gpu/src/popwatch.rs`](../../../crates/victory-gpu/src/popwatch.rs) |
| `VICTORY_POP_WATCH` | numeric / tuning | [`crates/victory-gpu/src/popwatch.rs`](../../../crates/victory-gpu/src/popwatch.rs) |
| `VICTORY_PRIVATE_RESIDENCY` | Off; 1 enables | [`crates/victory-gpu/src/procmem/resident.rs`](../../../crates/victory-gpu/src/procmem/resident.rs) |
| `VICTORY_PROCESS_HEAPS` | bool | [`crates/victory-gpu/src/procmem.rs`](../../../crates/victory-gpu/src/procmem.rs) |
| `VICTORY_PROCESS_MEMORY` | bool | [`crates/victory-gpu/src/procmem.rs`](../../../crates/victory-gpu/src/procmem.rs) |
| `VICTORY_RECORD` | path | [`crates/victory-gpu/src/replay/record.rs`](../../../crates/victory-gpu/src/replay/record.rs) |
| `VICTORY_RECORD_ALWAYS` | bool | [`crates/victory-gpu/src/replay/record.rs`](../../../crates/victory-gpu/src/replay/record.rs) |
| `VICTORY_RECORD_AT` | numeric / tuning | [`crates/victory-gpu/src/replay/record.rs`](../../../crates/victory-gpu/src/replay/record.rs) |
| `VICTORY_RECORD_FRAMES` | numeric / tuning | [`crates/victory-gpu/src/replay/record.rs`](../../../crates/victory-gpu/src/replay/record.rs) |
| `VICTORY_REPLAY_GBV` | bool | [`crates/victory-gpu/src/replay/play.rs`](../../../crates/victory-gpu/src/replay/play.rs) |
| `VICTORY_REPLAY_KEEP` | mode / string | [`crates/victory-gpu/src/replay/play.rs`](../../../crates/victory-gpu/src/replay/play.rs) |
| `VICTORY_REPLAY_LEAN` | mode / string | [`crates/victory-gpu/src/replay/play.rs`](../../../crates/victory-gpu/src/replay/play.rs) |
| `VICTORY_REPLAY_PEEK` | bool | [`crates/victory-gpu/src/replay/play/diverge.rs`](../../../crates/victory-gpu/src/replay/play/diverge.rs) |
| `VICTORY_REPLAY_STEPS` | bool | [`crates/victory-gpu/src/replay/play.rs`](../../../crates/victory-gpu/src/replay/play.rs) |
| `VICTORY_REPLAY_VENDOR` | bool | [`crates/victory-gpu/src/replay/play.rs`](../../../crates/victory-gpu/src/replay/play.rs) |
| `VICTORY_SLOT_CHECK` | bool | [`crates/victory-gpu/src/book.rs`](../../../crates/victory-gpu/src/book.rs) |
| `VICTORY_TIMELINE` | path | [`crates/victory-gpu/src/timeline/record.rs`](../../../crates/victory-gpu/src/timeline/record.rs) |
| `VICTORY_TIMELINE_AT` | numeric / tuning | [`crates/victory-gpu/src/timeline/record.rs`](../../../crates/victory-gpu/src/timeline/record.rs) |
| `VICTORY_TIMELINE_FRAMES` | numeric / tuning | [`crates/victory-gpu/src/timeline/record.rs`](../../../crates/victory-gpu/src/timeline/record.rs) |
| `VICTORY_TIMELINE_STALL` | numeric / tuning | [`crates/victory-gpu/src/timeline/record.rs`](../../../crates/victory-gpu/src/timeline/record.rs) |
| `VICTORY_UPCOPY_CHECK` | bool | [`crates/victory-gpu/src/host/upcheck.rs`](../../../crates/victory-gpu/src/host/upcheck.rs) |
