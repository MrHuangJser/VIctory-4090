# 环境变量：按源码查找

[English](en/env-switches.md) · [文档目录](README.md)

先在启动器确认最终预览，再核对本次进程的日志首行。大部分开关首次读取后由 `OnceLock` 缓存；除明确的热更新接口外，改变配置后请重新启动。

## 如何解读

- `toggled!`：只有字符串 `0` 关闭。`asked_for!`：只有 `1` 开启。其他类型可能有范围、前置条件或专用解析器。
- `VICTORY_QUAD_HELPER` 默认开启，`0` 用于对照。旧车灯探针 C1 已删除。`VICTORY_DESERIALIZE_COMPUTE` 则默认关闭。
- 目录按 `e8bd57f5` 工作区中 `apps/` 和 `crates/` 的 Rust 字符串字面量生成。包含测试和构建引用，不等同于全部可配置项。动态拼接的名称可能不在内；某条引用也不保证该分支已执行。

## 分组索引

共 769 个不同名称。表中范围省略共同前缀 `VICTORY_`。

| 领域 | 名称范围 | 数量 |
| --- | --- | --- |
| [启动、路径与界面](reference/launcher.md) | ALLOW_MODDED … WATCH | 61 |
| [显示、超分与帧生成](reference/display.md) | ASYNC_PRESENT … STREAMLINE_PRESENT | 42 |
| [光追与环境光](reference/rt.md) | AMBIENT … PROBE_NEUTRAL | 24 |
| [GPU 提交、同步与内存 · 1](reference/gpu-1.md) | AHEAD_GAP_KB … EXACT_POOL_MB | 90 |
| [GPU 提交、同步与内存 · 2](reference/gpu-2.md) | EXACT_SLAB … NO_EMPTY_GLOBAL_UAV | 90 |
| [GPU 提交、同步与内存 · 3](reference/gpu-3.md) | OFF_LINE … TABLED_REREAD | 90 |
| [GPU 提交、同步与内存 · 4](reference/gpu-4.md) | TABLED_TEXTURES … WRITE_SITES | 66 |
| [管线与缓存](reference/cache.md) | ACTIVATE_RAYS … WAVE_FOLDED_SKIP | 51 |
| [着色器翻译](reference/shader.md) | ADAPTER … ZERO_LDS_HALF_MEETS | 65 |
| [系统接口与加载](reference/system.md) | ASYNC_LOG … XMEM_SECTIONS | 85 |
| [诊断、采集与回放](reference/diagnostics.md) | AB … UPCOPY_CHECK | 52 |
| [测试、基准与示例](reference/testing.md) | A … XMEM_RANGE_LOCK_CHILD | 53 |

## 旧表中未定位的名称

下面这些名称未在当前扫描范围内找到完整字面量，不能据此断言全部删除。不要直接复制旧表里的默认值或 F1 可用性。

`VICTORY_ADVISOR` · `VICTORY_ADVISOR_FIRST` · `VICTORY_CLEAR_SHADERS` · `VICTORY_FORCE_MFG_RTX40` · `VICTORY_FPS_LINE` · `VICTORY_MENU_ARGS` · `VICTORY_MENU_CWD` · `VICTORY_MENU_DLSS` · `VICTORY_MENU_EXE` · `VICTORY_MENU_FG_TYPE` · `VICTORY_MENU_FILE` · `VICTORY_MENU_FPS` · `VICTORY_MENU_FRAMEGEN` · `VICTORY_MENU_KEY_BINDINGS` · `VICTORY_MENU_NO_DLSS_NOTE` · `VICTORY_MENU_OPEN` · `VICTORY_MENU_PAD` · `VICTORY_MENU_PLAY` · `VICTORY_MENU_RES` · `VICTORY_MENU_S_RES` · `VICTORY_PANEL` · `VICTORY_POOL_HOOKS` · `VICTORY_PRELOAD` · `VICTORY_PROMPTS` · `VICTORY_SNAPSHOT_POOL` · `VICTORY_TEST_PRELOAD_RESTART_RESULT` · `VICTORY_WARMUP_MARK` · `VICTORY_WARMUP_RESTART` · `VICTORY_WINDOWS_BUILD`

实现位置：[`crates/victory-gpu/src/switch.rs`](../crates/victory-gpu/src/switch.rs) · [`crates/victory-core/src/launcher_config.rs`](../crates/victory-core/src/launcher_config.rs)
