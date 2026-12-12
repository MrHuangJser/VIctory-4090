# Display, upscaling and FG

[简体中文](../../reference/display.md) · [Docs](../README.md)

Back to [environment index](../env-switches.md). One source reference per literal, not a promise of launcher support. Inspect the reader for unspecified defaults.

| Name | Type / read convention | Source |
| --- | --- | --- |
| `VICTORY_ASYNC_PRESENT` | On; 0 disables | [`crates/victory-gpu/src/host/flight.rs`](../../../crates/victory-gpu/src/host/flight.rs) |
| `VICTORY_CHECK_TEARDOWN` | bool | [`crates/victory-gpu/src/streamline.rs`](../../../crates/victory-gpu/src/streamline.rs) |
| `VICTORY_DISPLAY_MODE` | mode / string | [`crates/victory-gpu/src/dxgi.rs`](../../../crates/victory-gpu/src/dxgi.rs) |
| `VICTORY_DISPLAY_REFRESH` | numeric / tuning | [`crates/victory-gpu/src/dxgi.rs`](../../../crates/victory-gpu/src/dxgi.rs) |
| `VICTORY_DLSS` | mode / string | [`crates/victory-gpu/src/streamline.rs`](../../../crates/victory-gpu/src/streamline.rs) |
| `VICTORY_DLSS_JITTER` | mode / string | [`crates/victory-gpu/src/streamline.rs`](../../../crates/victory-gpu/src/streamline.rs) |
| `VICTORY_DLSS_LIVE` | See source | [`crates/victory-core/src/launcher_config.rs`](../../../crates/victory-core/src/launcher_config.rs) |
| `VICTORY_DLSS_MODE` | mode / string | [`crates/victory-gpu/src/streamline.rs`](../../../crates/victory-gpu/src/streamline.rs) |
| `VICTORY_DLSS_MV` | mode / string | [`crates/victory-gpu/src/streamline.rs`](../../../crates/victory-gpu/src/streamline.rs) |
| `VICTORY_DLSS_PRESET` | mode / string | [`crates/victory-gpu/src/streamline.rs`](../../../crates/victory-gpu/src/streamline.rs) |
| `VICTORY_DLSS_RANGE` | bool | [`crates/victory-gpu/src/streamline.rs`](../../../crates/victory-gpu/src/streamline.rs) |
| `VICTORY_DLSS_REACTIVE` | mode / string | [`crates/victory-gpu/src/streamline.rs`](../../../crates/victory-gpu/src/streamline.rs) |
| `VICTORY_DLSS_START_OFF` | See source | [`crates/victory-gpu/src/streamline.rs`](../../../crates/victory-gpu/src/streamline.rs) |
| `VICTORY_FG_BARS_CLEAR` | bool | [`crates/victory-gpu/src/streamline/fg_rect.rs`](../../../crates/victory-gpu/src/streamline/fg_rect.rs) |
| `VICTORY_FG_RECT` | mode / string | [`crates/victory-gpu/src/streamline/fg_rect.rs`](../../../crates/victory-gpu/src/streamline/fg_rect.rs) |
| `VICTORY_FIDELITYFX_DIR` | path | [`crates/victory-gpu/src/streamline/fsr.rs`](../../../crates/victory-gpu/src/streamline/fsr.rs) |
| `VICTORY_FRAMEGEN` | mode / string | [`crates/victory-gpu/src/streamline.rs`](../../../crates/victory-gpu/src/streamline.rs) |
| `VICTORY_FRAMEGEN_CYCLE` | numeric / tuning | [`crates/victory-gpu/src/streamline.rs`](../../../crates/victory-gpu/src/streamline.rs) |
| `VICTORY_FRAMEGEN_HUDLESS` | mode / string | [`crates/victory-gpu/src/streamline/fsr.rs`](../../../crates/victory-gpu/src/streamline/fsr.rs) |
| `VICTORY_FRAMEGEN_REARM` | numeric / tuning | [`crates/victory-gpu/src/streamline.rs`](../../../crates/victory-gpu/src/streamline.rs) |
| `VICTORY_FRAMEGEN_X` | numeric / tuning | [`crates/victory-gpu/src/streamline.rs`](../../../crates/victory-gpu/src/streamline.rs) |
| `VICTORY_FSR_FRAMEGEN` | mode / string | [`crates/victory-gpu/src/streamline/fsr.rs`](../../../crates/victory-gpu/src/streamline/fsr.rs) |
| `VICTORY_FSR_FRAMEGEN_DEBUG` | bool | [`crates/victory-gpu/src/streamline/fsr.rs`](../../../crates/victory-gpu/src/streamline/fsr.rs) |
| `VICTORY_FSR_STREAMLINE_PRESENT` | bool | [`crates/victory-gpu/src/streamline.rs`](../../../crates/victory-gpu/src/streamline.rs) |
| `VICTORY_MENU_CONSOLE` | mode / string | [`crates/victory-gpu/src/streamline.rs`](../../../crates/victory-gpu/src/streamline.rs) |
| `VICTORY_MFG_UNLOCKER_DLL` | path | [`crates/victory-gpu/src/streamline.rs`](../../../crates/victory-gpu/src/streamline.rs) |
| `VICTORY_MOVIE_GATE` | bool | [`crates/victory-gpu/src/streamline.rs`](../../../crates/victory-gpu/src/streamline.rs) |
| `VICTORY_MOVIE_GATE_SCENE` | bool | [`crates/victory-gpu/src/streamline.rs`](../../../crates/victory-gpu/src/streamline.rs) |
| `VICTORY_PRESENT_PACE` | On; 0 disables | [`crates/victory-gpu/src/queue/behind.rs`](../../../crates/victory-gpu/src/queue/behind.rs) |
| `VICTORY_PRESENT_PACE_MAX_US` | See source | [`crates/victory-gpu/src/queue/behind.rs`](../../../crates/victory-gpu/src/queue/behind.rs) |
| `VICTORY_PRESENT_PACE_MIN_US` | See source | [`crates/victory-gpu/src/queue/behind.rs`](../../../crates/victory-gpu/src/queue/behind.rs) |
| `VICTORY_PRESENT_PACE_RATIO_PCT` | See source | [`crates/victory-gpu/src/queue/behind.rs`](../../../crates/victory-gpu/src/queue/behind.rs) |
| `VICTORY_SEND_PRESENT_PACE` | On; 0 disables | [`crates/victory-gpu/src/host/flight.rs`](../../../crates/victory-gpu/src/host/flight.rs) |
| `VICTORY_SEND_PRESENT_PACE_LEAD` | See source | [`crates/victory-gpu/src/host/flight.rs`](../../../crates/victory-gpu/src/host/flight.rs) |
| `VICTORY_SEND_PRESENT_PACE_MAX_US` | See source | [`crates/victory-gpu/src/host/flight.rs`](../../../crates/victory-gpu/src/host/flight.rs) |
| `VICTORY_SEND_PRESENT_PACE_MIN_US` | See source | [`crates/victory-gpu/src/host/flight.rs`](../../../crates/victory-gpu/src/host/flight.rs) |
| `VICTORY_SEND_PRESENT_PACE_PREPREP` | On; 0 disables | [`crates/victory-gpu/src/host/flight.rs`](../../../crates/victory-gpu/src/host/flight.rs) |
| `VICTORY_SEND_PRESENT_PACE_RATIO_PCT` | See source | [`crates/victory-gpu/src/host/flight.rs`](../../../crates/victory-gpu/src/host/flight.rs) |
| `VICTORY_SHADOW_LIFT` | mode / string | [`crates/victory-gpu/src/compose.rs`](../../../crates/victory-gpu/src/compose.rs) |
| `VICTORY_STREAMLINE_DIR` | path | [`apps/victory/src/play.rs`](../../../apps/victory/src/play.rs) |
| `VICTORY_STREAMLINE_LOG` | path | [`crates/victory-gpu/src/streamline.rs`](../../../crates/victory-gpu/src/streamline.rs) |
| `VICTORY_STREAMLINE_PRESENT` | mode / string | [`crates/victory-gpu/src/streamline.rs`](../../../crates/victory-gpu/src/streamline.rs) |
