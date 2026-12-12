# 显示、超分与帧生成

[English](../en/reference/display.md) · [文档目录](../README.md)

返回[环境开关索引](../env-switches.md)。表中给出一个源码引用，不代表启动器可直接设置；未注明默认值的项目请检查读取点。

| 名称 | 类型 / 读取方式 | 源码位置 |
| --- | --- | --- |
| `VICTORY_ASYNC_PRESENT` | 默认开，0 关闭 | [`crates/victory-gpu/src/host/flight.rs`](../../crates/victory-gpu/src/host/flight.rs) |
| `VICTORY_CHECK_TEARDOWN` | 布尔 | [`crates/victory-gpu/src/streamline.rs`](../../crates/victory-gpu/src/streamline.rs) |
| `VICTORY_DISPLAY_MODE` | 模式或字符串 | [`crates/victory-gpu/src/dxgi.rs`](../../crates/victory-gpu/src/dxgi.rs) |
| `VICTORY_DISPLAY_REFRESH` | 数值 | [`crates/victory-gpu/src/dxgi.rs`](../../crates/victory-gpu/src/dxgi.rs) |
| `VICTORY_DLSS` | 模式或字符串 | [`crates/victory-gpu/src/streamline.rs`](../../crates/victory-gpu/src/streamline.rs) |
| `VICTORY_DLSS_JITTER` | 模式或字符串 | [`crates/victory-gpu/src/streamline.rs`](../../crates/victory-gpu/src/streamline.rs) |
| `VICTORY_DLSS_LIVE` | 见实现 | [`crates/victory-core/src/launcher_config.rs`](../../crates/victory-core/src/launcher_config.rs) |
| `VICTORY_DLSS_MODE` | 模式或字符串 | [`crates/victory-gpu/src/streamline.rs`](../../crates/victory-gpu/src/streamline.rs) |
| `VICTORY_DLSS_MV` | 模式或字符串 | [`crates/victory-gpu/src/streamline.rs`](../../crates/victory-gpu/src/streamline.rs) |
| `VICTORY_DLSS_PRESET` | 模式或字符串 | [`crates/victory-gpu/src/streamline.rs`](../../crates/victory-gpu/src/streamline.rs) |
| `VICTORY_DLSS_RANGE` | 布尔 | [`crates/victory-gpu/src/streamline.rs`](../../crates/victory-gpu/src/streamline.rs) |
| `VICTORY_DLSS_REACTIVE` | 模式或字符串 | [`crates/victory-gpu/src/streamline.rs`](../../crates/victory-gpu/src/streamline.rs) |
| `VICTORY_DLSS_START_OFF` | 见实现 | [`crates/victory-gpu/src/streamline.rs`](../../crates/victory-gpu/src/streamline.rs) |
| `VICTORY_FG_BARS_CLEAR` | 布尔 | [`crates/victory-gpu/src/streamline/fg_rect.rs`](../../crates/victory-gpu/src/streamline/fg_rect.rs) |
| `VICTORY_FG_RECT` | 模式或字符串 | [`crates/victory-gpu/src/streamline/fg_rect.rs`](../../crates/victory-gpu/src/streamline/fg_rect.rs) |
| `VICTORY_FIDELITYFX_DIR` | 路径 | [`crates/victory-gpu/src/streamline/fsr.rs`](../../crates/victory-gpu/src/streamline/fsr.rs) |
| `VICTORY_FRAMEGEN` | 模式或字符串 | [`crates/victory-gpu/src/streamline.rs`](../../crates/victory-gpu/src/streamline.rs) |
| `VICTORY_FRAMEGEN_CYCLE` | 数值 | [`crates/victory-gpu/src/streamline.rs`](../../crates/victory-gpu/src/streamline.rs) |
| `VICTORY_FRAMEGEN_HUDLESS` | 模式或字符串 | [`crates/victory-gpu/src/streamline/fsr.rs`](../../crates/victory-gpu/src/streamline/fsr.rs) |
| `VICTORY_FRAMEGEN_REARM` | 数值 | [`crates/victory-gpu/src/streamline.rs`](../../crates/victory-gpu/src/streamline.rs) |
| `VICTORY_FRAMEGEN_X` | 数值 | [`crates/victory-gpu/src/streamline.rs`](../../crates/victory-gpu/src/streamline.rs) |
| `VICTORY_FSR_FRAMEGEN` | 模式或字符串 | [`crates/victory-gpu/src/streamline/fsr.rs`](../../crates/victory-gpu/src/streamline/fsr.rs) |
| `VICTORY_FSR_FRAMEGEN_DEBUG` | 布尔 | [`crates/victory-gpu/src/streamline/fsr.rs`](../../crates/victory-gpu/src/streamline/fsr.rs) |
| `VICTORY_FSR_STREAMLINE_PRESENT` | 布尔 | [`crates/victory-gpu/src/streamline.rs`](../../crates/victory-gpu/src/streamline.rs) |
| `VICTORY_MENU_CONSOLE` | 模式或字符串 | [`crates/victory-gpu/src/streamline.rs`](../../crates/victory-gpu/src/streamline.rs) |
| `VICTORY_MFG_UNLOCKER_DLL` | 路径 | [`crates/victory-gpu/src/streamline.rs`](../../crates/victory-gpu/src/streamline.rs) |
| `VICTORY_MOVIE_GATE` | 布尔 | [`crates/victory-gpu/src/streamline.rs`](../../crates/victory-gpu/src/streamline.rs) |
| `VICTORY_MOVIE_GATE_SCENE` | 布尔 | [`crates/victory-gpu/src/streamline.rs`](../../crates/victory-gpu/src/streamline.rs) |
| `VICTORY_PRESENT_PACE` | 默认开，0 关闭 | [`crates/victory-gpu/src/queue/behind.rs`](../../crates/victory-gpu/src/queue/behind.rs) |
| `VICTORY_PRESENT_PACE_MAX_US` | 见实现 | [`crates/victory-gpu/src/queue/behind.rs`](../../crates/victory-gpu/src/queue/behind.rs) |
| `VICTORY_PRESENT_PACE_MIN_US` | 见实现 | [`crates/victory-gpu/src/queue/behind.rs`](../../crates/victory-gpu/src/queue/behind.rs) |
| `VICTORY_PRESENT_PACE_RATIO_PCT` | 见实现 | [`crates/victory-gpu/src/queue/behind.rs`](../../crates/victory-gpu/src/queue/behind.rs) |
| `VICTORY_SEND_PRESENT_PACE` | 默认开，0 关闭 | [`crates/victory-gpu/src/host/flight.rs`](../../crates/victory-gpu/src/host/flight.rs) |
| `VICTORY_SEND_PRESENT_PACE_LEAD` | 见实现 | [`crates/victory-gpu/src/host/flight.rs`](../../crates/victory-gpu/src/host/flight.rs) |
| `VICTORY_SEND_PRESENT_PACE_MAX_US` | 见实现 | [`crates/victory-gpu/src/host/flight.rs`](../../crates/victory-gpu/src/host/flight.rs) |
| `VICTORY_SEND_PRESENT_PACE_MIN_US` | 见实现 | [`crates/victory-gpu/src/host/flight.rs`](../../crates/victory-gpu/src/host/flight.rs) |
| `VICTORY_SEND_PRESENT_PACE_PREPREP` | 默认开，0 关闭 | [`crates/victory-gpu/src/host/flight.rs`](../../crates/victory-gpu/src/host/flight.rs) |
| `VICTORY_SEND_PRESENT_PACE_RATIO_PCT` | 见实现 | [`crates/victory-gpu/src/host/flight.rs`](../../crates/victory-gpu/src/host/flight.rs) |
| `VICTORY_SHADOW_LIFT` | 模式或字符串 | [`crates/victory-gpu/src/compose.rs`](../../crates/victory-gpu/src/compose.rs) |
| `VICTORY_STREAMLINE_DIR` | 路径 | [`apps/victory/src/play.rs`](../../apps/victory/src/play.rs) |
| `VICTORY_STREAMLINE_LOG` | 路径 | [`crates/victory-gpu/src/streamline.rs`](../../crates/victory-gpu/src/streamline.rs) |
| `VICTORY_STREAMLINE_PRESENT` | 模式或字符串 | [`crates/victory-gpu/src/streamline.rs`](../../crates/victory-gpu/src/streamline.rs) |
