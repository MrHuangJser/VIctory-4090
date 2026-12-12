# 诊断、采集与回放

[English](../en/reference/diagnostics.md) · [文档目录](../README.md)

返回[环境开关索引](../env-switches.md)。表中给出一个源码引用，不代表启动器可直接设置；未注明默认值的项目请检查读取点。

| 名称 | 类型 / 读取方式 | 源码位置 |
| --- | --- | --- |
| `VICTORY_AB` | 数值 | [`crates/victory-gpu/src/ab.rs`](../../crates/victory-gpu/src/ab.rs) |
| `VICTORY_BARRIER_STATS` | 布尔 | [`crates/victory-gpu/src/barstat.rs`](../../crates/victory-gpu/src/barstat.rs) |
| `VICTORY_BARRIER_TEST` | 模式或字符串 | [`crates/victory-gpu/src/copystat.rs`](../../crates/victory-gpu/src/copystat.rs) |
| `VICTORY_CALL_STATS` | 布尔 | [`crates/victory-gpu/src/copystat.rs`](../../crates/victory-gpu/src/copystat.rs) |
| `VICTORY_CAPTURE` | 路径 | [`crates/victory-gpu/src/capture.rs`](../../crates/victory-gpu/src/capture.rs) |
| `VICTORY_CAPTURE_AHEAD` | 布尔 | [`crates/victory-gpu/src/capture.rs`](../../crates/victory-gpu/src/capture.rs) |
| `VICTORY_CAPTURE_FRAMES` | 数值 | [`crates/victory-gpu/src/capture.rs`](../../crates/victory-gpu/src/capture.rs) |
| `VICTORY_CAPTURE_ON_REQUEST` | 布尔 | [`crates/victory-gpu/src/capture.rs`](../../crates/victory-gpu/src/capture.rs) |
| `VICTORY_CAPTURE_WORLD` | 布尔 | [`crates/victory-gpu/src/capture.rs`](../../crates/victory-gpu/src/capture.rs) |
| `VICTORY_CAPTURE_WORLD_ALSO` | 模式或字符串 | [`crates/victory-gpu/src/capture.rs`](../../crates/victory-gpu/src/capture.rs) |
| `VICTORY_CAPTURE_WORLD_SECONDS` | 时长或间隔 | [`crates/victory-gpu/src/capture.rs`](../../crates/victory-gpu/src/capture.rs) |
| `VICTORY_CARD_METER` | 模式或字符串 | [`crates/victory-gpu/src/cardmeter.rs`](../../crates/victory-gpu/src/cardmeter.rs) |
| `VICTORY_CARD_METER_NAMES` | 布尔 | [`crates/victory-gpu/src/cardmeter.rs`](../../crates/victory-gpu/src/cardmeter.rs) |
| `VICTORY_CARD_METER_PIPELINES` | 布尔 | [`crates/victory-gpu/src/cardmeter.rs`](../../crates/victory-gpu/src/cardmeter.rs) |
| `VICTORY_COPY_MODE` | 模式或字符串 | [`crates/victory-gpu/src/copystat.rs`](../../crates/victory-gpu/src/copystat.rs) |
| `VICTORY_DUMP_RAW` | 布尔 | [`crates/victory-gpu/src/capture.rs`](../../crates/victory-gpu/src/capture.rs) |
| `VICTORY_DUMP_TARGETS` | 布尔 | [`crates/victory-gpu/src/capture.rs`](../../crates/victory-gpu/src/capture.rs) |
| `VICTORY_EMIT_DUMP` | 模式或字符串 | [`apps/victory/src/translate.rs`](../../apps/victory/src/translate.rs) |
| `VICTORY_FAULT_BOOK` | 模式或字符串 | [`crates/victory-gpu/src/faultbook.rs`](../../crates/victory-gpu/src/faultbook.rs) |
| `VICTORY_FAULT_BOOK_AT` | 模式或字符串 | [`crates/victory-gpu/src/faultbook.rs`](../../crates/victory-gpu/src/faultbook.rs) |
| `VICTORY_FETCH_CHECK` | 布尔 | [`crates/victory-gpu/src/host/torn.rs`](../../crates/victory-gpu/src/host/torn.rs) |
| `VICTORY_GPU_RECORD` | 见实现 | [`crates/victory-gpu/src/host/recorder.rs`](../../crates/victory-gpu/src/host/recorder.rs) |
| `VICTORY_GPU_RECORD_CODEC` | 见实现 | [`crates/victory-gpu/src/host/recorder.rs`](../../crates/victory-gpu/src/host/recorder.rs) |
| `VICTORY_GPU_RECORD_CQ` | 见实现 | [`crates/victory-gpu/src/host/recorder.rs`](../../crates/victory-gpu/src/host/recorder.rs) |
| `VICTORY_GPU_RECORD_FPS` | 见实现 | [`crates/victory-gpu/src/host/recorder.rs`](../../crates/victory-gpu/src/host/recorder.rs) |
| `VICTORY_GPU_RECORD_LOSSLESS` | 见实现 | [`crates/victory-gpu/src/host/recorder.rs`](../../crates/victory-gpu/src/host/recorder.rs) |
| `VICTORY_GPU_RECORD_SKIP_INTRO` | 默认开，0 关闭 | [`crates/victory-gpu/src/host/recorder.rs`](../../crates/victory-gpu/src/host/recorder.rs) |
| `VICTORY_GPU_RECORD_TRIGGER` | 见实现 | [`crates/victory-gpu/src/host/recorder.rs`](../../crates/victory-gpu/src/host/recorder.rs) |
| `VICTORY_MEMORY_MAP` | 布尔 | [`crates/victory-gpu/src/copystat.rs`](../../crates/victory-gpu/src/copystat.rs) |
| `VICTORY_MEM_PROBE` | 模式或字符串 | [`crates/victory-gpu/src/memprobe.rs`](../../crates/victory-gpu/src/memprobe.rs) |
| `VICTORY_POP_ALL` | 布尔 | [`crates/victory-gpu/src/popwatch.rs`](../../crates/victory-gpu/src/popwatch.rs) |
| `VICTORY_POP_FOLDER` | 路径 | [`crates/victory-gpu/src/popwatch.rs`](../../crates/victory-gpu/src/popwatch.rs) |
| `VICTORY_POP_WATCH` | 数值 | [`crates/victory-gpu/src/popwatch.rs`](../../crates/victory-gpu/src/popwatch.rs) |
| `VICTORY_PRIVATE_RESIDENCY` | 默认关，1 开启 | [`crates/victory-gpu/src/procmem/resident.rs`](../../crates/victory-gpu/src/procmem/resident.rs) |
| `VICTORY_PROCESS_HEAPS` | 布尔 | [`crates/victory-gpu/src/procmem.rs`](../../crates/victory-gpu/src/procmem.rs) |
| `VICTORY_PROCESS_MEMORY` | 布尔 | [`crates/victory-gpu/src/procmem.rs`](../../crates/victory-gpu/src/procmem.rs) |
| `VICTORY_RECORD` | 路径 | [`crates/victory-gpu/src/replay/record.rs`](../../crates/victory-gpu/src/replay/record.rs) |
| `VICTORY_RECORD_ALWAYS` | 布尔 | [`crates/victory-gpu/src/replay/record.rs`](../../crates/victory-gpu/src/replay/record.rs) |
| `VICTORY_RECORD_AT` | 数值 | [`crates/victory-gpu/src/replay/record.rs`](../../crates/victory-gpu/src/replay/record.rs) |
| `VICTORY_RECORD_FRAMES` | 数值 | [`crates/victory-gpu/src/replay/record.rs`](../../crates/victory-gpu/src/replay/record.rs) |
| `VICTORY_REPLAY_GBV` | 布尔 | [`crates/victory-gpu/src/replay/play.rs`](../../crates/victory-gpu/src/replay/play.rs) |
| `VICTORY_REPLAY_KEEP` | 模式或字符串 | [`crates/victory-gpu/src/replay/play.rs`](../../crates/victory-gpu/src/replay/play.rs) |
| `VICTORY_REPLAY_LEAN` | 模式或字符串 | [`crates/victory-gpu/src/replay/play.rs`](../../crates/victory-gpu/src/replay/play.rs) |
| `VICTORY_REPLAY_PEEK` | 布尔 | [`crates/victory-gpu/src/replay/play/diverge.rs`](../../crates/victory-gpu/src/replay/play/diverge.rs) |
| `VICTORY_REPLAY_STEPS` | 布尔 | [`crates/victory-gpu/src/replay/play.rs`](../../crates/victory-gpu/src/replay/play.rs) |
| `VICTORY_REPLAY_VENDOR` | 布尔 | [`crates/victory-gpu/src/replay/play.rs`](../../crates/victory-gpu/src/replay/play.rs) |
| `VICTORY_SLOT_CHECK` | 布尔 | [`crates/victory-gpu/src/book.rs`](../../crates/victory-gpu/src/book.rs) |
| `VICTORY_TIMELINE` | 路径 | [`crates/victory-gpu/src/timeline/record.rs`](../../crates/victory-gpu/src/timeline/record.rs) |
| `VICTORY_TIMELINE_AT` | 数值 | [`crates/victory-gpu/src/timeline/record.rs`](../../crates/victory-gpu/src/timeline/record.rs) |
| `VICTORY_TIMELINE_FRAMES` | 数值 | [`crates/victory-gpu/src/timeline/record.rs`](../../crates/victory-gpu/src/timeline/record.rs) |
| `VICTORY_TIMELINE_STALL` | 数值 | [`crates/victory-gpu/src/timeline/record.rs`](../../crates/victory-gpu/src/timeline/record.rs) |
| `VICTORY_UPCOPY_CHECK` | 布尔 | [`crates/victory-gpu/src/host/upcheck.rs`](../../crates/victory-gpu/src/host/upcheck.rs) |
