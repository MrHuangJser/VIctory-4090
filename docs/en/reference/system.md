# System APIs and loading

[简体中文](../../reference/system.md) · [Docs](../README.md)

Back to [environment index](../env-switches.md). One source reference per literal, not a promise of launcher support. Inspect the reader for unspecified defaults.

| Name | Type / read convention | Source |
| --- | --- | --- |
| `VICTORY_ASYNC_LOG` | bool | [`crates/victory-hle/src/modules/xasync.rs`](../../../crates/victory-hle/src/modules/xasync.rs) |
| `VICTORY_ASYNC_LOG_MS` | duration / interval | [`crates/victory-hle/src/modules/xasync.rs`](../../../crates/victory-hle/src/modules/xasync.rs) |
| `VICTORY_AUDIO_CAPTURE` | bool | [`crates/victory-hle/src/modules/audio/capture.rs`](../../../crates/victory-hle/src/modules/audio/capture.rs) |
| `VICTORY_AUDIO_CAPTURE_OF` | mode / string | [`crates/victory-hle/src/modules/audio/capture.rs`](../../../crates/victory-hle/src/modules/audio/capture.rs) |
| `VICTORY_CLZERO_ASK` | mode / string | [`crates/victory-loader/src/console_insn.rs`](../../../crates/victory-loader/src/console_insn.rs) |
| `VICTORY_CONTROLS` | mode / string | [`crates/victory-hle/src/modules/gameinput.rs`](../../../crates/victory-hle/src/modules/gameinput.rs) |
| `VICTORY_DARK_TITLE` | mode / string | [`crates/victory-hle/src/modules/theme.rs`](../../../crates/victory-hle/src/modules/theme.rs) |
| `VICTORY_DPI_AWARE` | bool | [`crates/victory-hle/src/modules/lifecycle.rs`](../../../crates/victory-hle/src/modules/lifecycle.rs) |
| `VICTORY_DSP_CONVOLVE` | bool | [`crates/victory-hle/src/modules/dsp.rs`](../../../crates/victory-hle/src/modules/dsp.rs) |
| `VICTORY_DSP_GAIN` | numeric / tuning | [`crates/victory-hle/src/modules/dsp.rs`](../../../crates/victory-hle/src/modules/dsp.rs) |
| `VICTORY_DSTORAGE_BUFFERS` | bool | [`crates/victory-hle/src/modules/dstorage.rs`](../../../crates/victory-hle/src/modules/dstorage.rs) |
| `VICTORY_DSTORAGE_BUFFER_BUDGET` | numeric / tuning | [`crates/victory-hle/src/modules/dstorage.rs`](../../../crates/victory-hle/src/modules/dstorage.rs) |
| `VICTORY_DSTORAGE_HALF` | bool | [`crates/victory-hle/src/modules/dstorage.rs`](../../../crates/victory-hle/src/modules/dstorage.rs) |
| `VICTORY_DSTORAGE_IO` | mode / string | [`crates/victory-hle/src/modules/dstorage.rs`](../../../crates/victory-hle/src/modules/dstorage.rs) |
| `VICTORY_DSTORAGE_LOG` | path | [`crates/victory-hle/src/modules/dstorage.rs`](../../../crates/victory-hle/src/modules/dstorage.rs) |
| `VICTORY_DSTORAGE_PRIORITY` | numeric / tuning | [`crates/victory-hle/src/modules/dstorage.rs`](../../../crates/victory-hle/src/modules/dstorage.rs) |
| `VICTORY_DSTORAGE_RETRIES` | numeric / tuning | [`crates/victory-hle/src/modules/dstorage.rs`](../../../crates/victory-hle/src/modules/dstorage.rs) |
| `VICTORY_DSTORAGE_STAGING_MB` | size / budget | [`crates/victory-hle/src/modules/dstorage.rs`](../../../crates/victory-hle/src/modules/dstorage.rs) |
| `VICTORY_DSTORAGE_STUCK_MS` | duration / interval | [`crates/victory-hle/src/modules/dstorage.rs`](../../../crates/victory-hle/src/modules/dstorage.rs) |
| `VICTORY_DSTORAGE_TRACE` | numeric / tuning | [`crates/victory-hle/src/modules/dstorage.rs`](../../../crates/victory-hle/src/modules/dstorage.rs) |
| `VICTORY_DSTORAGE_WORKERS` | numeric / tuning | [`crates/victory-hle/src/modules/dstorage.rs`](../../../crates/victory-hle/src/modules/dstorage.rs) |
| `VICTORY_DUALSENSE` | mode / string | [`crates/victory-hle/src/modules/gameinput/playstation.rs`](../../../crates/victory-hle/src/modules/gameinput/playstation.rs) |
| `VICTORY_EFFICIENCY_MODE` | bool | [`crates/victory-hle/src/runtime.rs`](../../../crates/victory-hle/src/runtime.rs) |
| `VICTORY_FILE_BACKED_PAGES` | mode / string | [`crates/victory-hle/src/modules/xmem.rs`](../../../crates/victory-hle/src/modules/xmem.rs) |
| `VICTORY_FILE_BUFFERED` | bool | [`crates/victory-hle/src/modules/files.rs`](../../../crates/victory-hle/src/modules/files.rs) |
| `VICTORY_FULLSCREEN` | mode / string | [`crates/victory-hle/src/modules/lifecycle.rs`](../../../crates/victory-hle/src/modules/lifecycle.rs) |
| `VICTORY_FULLSCREEN_BARS` | bool | [`crates/victory-hle/src/modules/lifecycle.rs`](../../../crates/victory-hle/src/modules/lifecycle.rs) |
| `VICTORY_FULLSCREEN_RES` | mode / string | [`crates/victory-hle/src/modules/lifecycle.rs`](../../../crates/victory-hle/src/modules/lifecycle.rs) |
| `VICTORY_GAMEPAD_LOG` | bool | [`crates/victory-hle/src/modules/gameinput.rs`](../../../crates/victory-hle/src/modules/gameinput.rs) |
| `VICTORY_GAMEPAD_SHIM` | bool | [`crates/victory-hle/src/modules/gameinput.rs`](../../../crates/victory-hle/src/modules/gameinput.rs) |
| `VICTORY_GENERIC_PADS` | bool | [`crates/victory-hle/src/modules/gameinput/generic.rs`](../../../crates/victory-hle/src/modules/gameinput/generic.rs) |
| `VICTORY_HID_PADS` | bool | [`crates/victory-hle/src/modules/gameinput/stadia.rs`](../../../crates/victory-hle/src/modules/gameinput/stadia.rs) |
| `VICTORY_ICON` | mode / string | [`crates/victory-hle/src/modules/icon.rs`](../../../crates/victory-hle/src/modules/icon.rs) |
| `VICTORY_IMAGE_HOLD` | mode / string | [`crates/victory-hle/src/image_watch.rs`](../../../crates/victory-hle/src/image_watch.rs) |
| `VICTORY_IMAGE_WATCH` | mode / string | [`crates/victory-hle/src/image_watch.rs`](../../../crates/victory-hle/src/image_watch.rs) |
| `VICTORY_IME_ALLOW` | bool | [`crates/victory-hle/src/modules/lifecycle.rs`](../../../crates/victory-hle/src/modules/lifecycle.rs) |
| `VICTORY_INPUT_RECORD` | mode / string | [`crates/victory-hle/src/modules/gameinput.rs`](../../../crates/victory-hle/src/modules/gameinput.rs) |
| `VICTORY_INPUT_REPLAY` | mode / string | [`crates/victory-hle/src/modules/gameinput.rs`](../../../crates/victory-hle/src/modules/gameinput.rs) |
| `VICTORY_KEEP_AWAKE` | mode / string | [`crates/victory-hle/src/awake.rs`](../../../crates/victory-hle/src/awake.rs) |
| `VICTORY_KEYS` | mode / string | [`crates/victory-hle/src/modules/gameinput.rs`](../../../crates/victory-hle/src/modules/gameinput.rs) |
| `VICTORY_KEYS_FILE` | path | [`crates/victory-hle/src/modules/gameinput.rs`](../../../crates/victory-hle/src/modules/gameinput.rs) |
| `VICTORY_KEYS_FROM` | mode / string | [`crates/victory-hle/src/modules/gameinput.rs`](../../../crates/victory-hle/src/modules/gameinput.rs) |
| `VICTORY_LAZY_VIEWS` | bool | [`crates/victory-hle/src/modules/xmem.rs`](../../../crates/victory-hle/src/modules/xmem.rs) |
| `VICTORY_MAP_LEAN` | bool | [`crates/victory-hle/src/modules/xmem.rs`](../../../crates/victory-hle/src/modules/xmem.rs) |
| `VICTORY_MAP_RUNS` | bool | [`crates/victory-hle/src/modules/xmem.rs`](../../../crates/victory-hle/src/modules/xmem.rs) |
| `VICTORY_MAP_THREADS` | numeric / tuning | [`crates/victory-hle/src/modules/xmem.rs`](../../../crates/victory-hle/src/modules/xmem.rs) |
| `VICTORY_MNK` | bool | [`crates/victory-hle/src/modules/gameinput.rs`](../../../crates/victory-hle/src/modules/gameinput.rs) |
| `VICTORY_MOUSE_FLOOR` | mode / string | [`crates/victory-hle/src/modules/gameinput.rs`](../../../crates/victory-hle/src/modules/gameinput.rs) |
| `VICTORY_MOUSE_INVERT_Y` | bool | [`crates/victory-hle/src/modules/gameinput.rs`](../../../crates/victory-hle/src/modules/gameinput.rs) |
| `VICTORY_MOUSE_SENS` | mode / string | [`crates/victory-hle/src/modules/gameinput.rs`](../../../crates/victory-hle/src/modules/gameinput.rs) |
| `VICTORY_MOUSE_STICK` | bool | [`crates/victory-hle/src/modules/gameinput.rs`](../../../crates/victory-hle/src/modules/gameinput.rs) |
| `VICTORY_MOUSE_WARP` | bool | [`crates/victory-hle/src/modules/lifecycle.rs`](../../../crates/victory-hle/src/modules/lifecycle.rs) |
| `VICTORY_NATIVE_MOUSE` | bool | [`crates/victory-hle/src/modules/gameinput.rs`](../../../crates/victory-hle/src/modules/gameinput.rs) |
| `VICTORY_ONE_PAD` | bool | [`crates/victory-hle/src/modules/gameinput.rs`](../../../crates/victory-hle/src/modules/gameinput.rs) |
| `VICTORY_OWNED` | See source | [`crates/victory-hle/src/modules/xstore.rs`](../../../crates/victory-hle/src/modules/xstore.rs) |
| `VICTORY_PAD_BUTTONS` | mode / string | [`crates/victory-hle/src/modules/gameinput/generic.rs`](../../../crates/victory-hle/src/modules/gameinput/generic.rs) |
| `VICTORY_PAD_LOG` | bool | [`crates/victory-hle/src/modules/gameinput/stadia.rs`](../../../crates/victory-hle/src/modules/gameinput/stadia.rs) |
| `VICTORY_PATCH_CLZERO` | bool | [`crates/victory-loader/src/console_insn.rs`](../../../crates/victory-loader/src/console_insn.rs) |
| `VICTORY_PATCH_SSE4A` | bool | [`crates/victory-loader/src/console_insn.rs`](../../../crates/victory-loader/src/console_insn.rs) |
| `VICTORY_PATCH_WAITS` | bool | [`crates/victory-loader/src/console_insn.rs`](../../../crates/victory-loader/src/console_insn.rs) |
| `VICTORY_PROCESS_PRIORITY` | mode / string | [`crates/victory-hle/src/runtime.rs`](../../../crates/victory-hle/src/runtime.rs) |
| `VICTORY_PROFILE` | mode / string | [`crates/victory-loader/src/profile.rs`](../../../crates/victory-loader/src/profile.rs) |
| `VICTORY_READ_BOUNCE` | bool | [`crates/victory-hle/src/modules/files.rs`](../../../crates/victory-hle/src/modules/files.rs) |
| `VICTORY_RELAUNCHED_FROM` | mode / string | [`crates/victory-hle/src/modules/lifecycle.rs`](../../../crates/victory-hle/src/modules/lifecycle.rs) |
| `VICTORY_REMAP_SAME` | bool | [`crates/victory-hle/src/modules/xmem.rs`](../../../crates/victory-hle/src/modules/xmem.rs) |
| `VICTORY_SECTION_CACHE_MB` | size / budget | [`crates/victory-hle/src/modules/xmem.rs`](../../../crates/victory-hle/src/modules/xmem.rs) |
| `VICTORY_SECTION_WINDOW` | bool | [`crates/victory-hle/src/modules/xmem.rs`](../../../crates/victory-hle/src/modules/xmem.rs) |
| `VICTORY_SKIP_BINK` | numeric / tuning | [`crates/victory-hle/src/modules/bink.rs`](../../../crates/victory-hle/src/modules/bink.rs) |
| `VICTORY_SOFT_VIEWS` | mode / string | [`crates/victory-hle/src/modules/xmem.rs`](../../../crates/victory-hle/src/modules/xmem.rs) |
| `VICTORY_STACKS` | mode / string | [`crates/victory-loader/src/stacks.rs`](../../../crates/victory-loader/src/stacks.rs) |
| `VICTORY_STACKS_AT_KILL` | bool | [`crates/victory-loader/src/crash.rs`](../../../crates/victory-loader/src/crash.rs) |
| `VICTORY_STARTUP_PRIORITIES` | mode / string | [`crates/victory-hle/src/modules/kernel.rs`](../../../crates/victory-hle/src/modules/kernel.rs) |
| `VICTORY_STREAM_NOTICE` | bool | [`crates/victory-hle/src/modules/xmem.rs`](../../../crates/victory-hle/src/modules/xmem.rs) |
| `VICTORY_STREAM_PRIORITY` | bool | [`crates/victory-hle/src/modules/xmem.rs`](../../../crates/victory-hle/src/modules/xmem.rs) |
| `VICTORY_TEST_REFUSE_MB` | size / budget | [`crates/victory-hle/src/modules/xmem.rs`](../../../crates/victory-hle/src/modules/xmem.rs) |
| `VICTORY_TITLE_AFFINITY` | mode / string | [`crates/victory-hle/src/modules/kernel.rs`](../../../crates/victory-hle/src/modules/kernel.rs) |
| `VICTORY_TITLE_PRIORITIES` | bool | [`crates/victory-hle/src/modules/kernel.rs`](../../../crates/victory-hle/src/modules/kernel.rs) |
| `VICTORY_TITLE_SPARE_MB` | size / budget | [`crates/victory-hle/src/modules/xmem.rs`](../../../crates/victory-hle/src/modules/xmem.rs) |
| `VICTORY_VOICE_LOG` | path | [`crates/victory-hle/src/modules/audio.rs`](../../../crates/victory-hle/src/modules/audio.rs) |
| `VICTORY_WATCH_LARGE_XMEM` | bool | [`crates/victory-hle/src/modules/xmem.rs`](../../../crates/victory-hle/src/modules/xmem.rs) |
| `VICTORY_WHEEL_SCROLL_INVERT` | bool | [`crates/victory-hle/src/modules/gameinput.rs`](../../../crates/victory-hle/src/modules/gameinput.rs) |
| `VICTORY_WHEEL_SENS` | mode / string | [`crates/victory-hle/src/modules/gameinput.rs`](../../../crates/victory-hle/src/modules/gameinput.rs) |
| `VICTORY_WINDOW_MAX` | mode / string | [`crates/victory-hle/src/modules/lifecycle.rs`](../../../crates/victory-hle/src/modules/lifecycle.rs) |
| `VICTORY_XMA_DUMP` | mode / string | [`crates/victory-hle/src/modules/audio.rs`](../../../crates/victory-hle/src/modules/audio.rs) |
| `VICTORY_XMEM_SECTIONS` | bool | [`crates/victory-hle/src/modules/xmem.rs`](../../../crates/victory-hle/src/modules/xmem.rs) |
