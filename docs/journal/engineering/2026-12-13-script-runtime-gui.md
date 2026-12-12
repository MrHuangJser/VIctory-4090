# 原生 GUI 通用外部脚本运行时开关（2026-12-13）

[English](../../en/journal/engineering/2026-12-13-script-runtime-gui.md) · [工程日志目录](../README.md) · [上一篇工程记录](2026-12-12-docs.md)

## 2026-12-13-script-runtime-gui · 启动器直接托管仓库外脚本运行时（无需代理 DLL 与重复 exe）

- **背景与目标**：此前运行仓库外脚本运行时（如 VISE 0.4.0）需要将 `xinput1_4.dll` 代理与整套目录复制到一份单独的 `victory.exe` 旁，导致日常游玩与基准脚本共用目录且需要维护两份主程序。
- **实现与文件符号**：
  - `crates/victory-core/src/launcher_config.rs`：新增 `ScriptRuntimeSettings { enabled: bool, dir: String }`（默认关闭；留空时默认指向 `<VICTORY_HOME>/vise-daily`），在 `validate_for_launch` 中强制执行 `ensure_outside_repo` 与目录存在性检查，在 `build_launch_env` 中仅于开启时注入 `VICTORY_SCRIPT_RUNTIME_DIR`。
  - `crates/victory-core/tests/unit/launcher_config.rs`：新增 `script_runtime_settings_default_off_round_trip_and_emit_env` 单元测试。
  - `apps/victory/src/launcher.rs`：在首页右下新增双语「外部脚本运行时 / 游戏内修改器（仓库外通用插件）」分组（开关、目录输入框、目录浏览与「脚本目录」快捷打开按钮；打开前严格校验 `ensure_outside_repo` 且 `target.is_dir()`）。
  - `apps/victory/src/run.rs`：新增 `#[cfg(windows)] mod script_runtime`；仅当 `VICTORY_SCRIPT_RUNTIME_DIR` 非空时先经 `std::path::absolute` 规范化绝对路径并经 `ensure_outside_repo` 校验，再通过受限搜索标记 `LoadLibraryExW(LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_DEFAULT_DIRS)` 加载 `<dir>\vise_core.dll`，在 `bind_imports` 之后、`spawn_main` 之前调用 `vise_core_bootstrap` / `vise_core_bootstrap_utf8`，退出后通过 RAII `Guard` 在 loader lock 外调用 `vise_core_shutdown`（不热卸载 DLL）。
- **验证与评审**：
  - 独立评审（Codex `gpt-6.3-astra`）：发现并修复 2 项边界问题（P1：`脚本目录` 按钮增加 `ensure_outside_repo` + `is_dir()` 校验防止误执行文件；P2：`LoadLibraryExW` 要求绝对路径，增加 `std::path::absolute` 归一化）。
  - `cargo test --locked -p victory-core --lib -- launcher_config`：**11 passed, 0 failed**。
  - `cargo clippy -p victory-core -p victory --all-targets --locked -- -D warnings`：**0 warnings**。
  - `cargo xtask policy --staged`：通过（仓库内不含任何游戏脚本、字体图集或运行时 DLL）。
- **限制与下一步**：以上为代码检查、单元测试与离线构建验证；待用户在真机启动 GUI 勾选开关后验证运行时加载与菜单热键响应。

## 2026-12-13-script-runtime-input-mute · 外部脚本叠层打开时的主机层游戏输入静音

- **现象与原因**：在外部脚本运行时开启 DX12 叠层菜单时，脚本层通过游戏脚本线程每帧屏蔽控制键只能按 ~9 Hz 生效，且高风险角色控制 native 容易导致关闭菜单后人物原地卡死；需要从 `victory-hle::gameinput` 统一屏蔽传给游戏的手柄、键盘与鼠标输入，同时不干扰外部运行时读取原始宿主硬件输入。
- **实现与文件符号**：
  - `crates/victory-hle/src/modules/gameinput.rs`：新增通用 `script_mute` 监听模块与 `script_runtime_input_muted()`；仅在 `VICTORY_SCRIPT_RUNTIME_DIR` 非空时每 16 ms 检查 `<dir>\scripts\.data\*.json` 的顶层布尔键 `"input_muted"`（未配置时单次 `OnceLock` 直接返回 `false`，零文件 I/O）。通过启动时间戳过滤历史残留文件，遇到瞬时 I/O 错误或截断 JSON 时保留上次状态并重试；关闭静音时进入最多 220 ms 的按键/扳机/鼠标释放宽限（松手即刻解除），防止关闭键漏进游戏。静音期间保持已连接手柄返回中性 `PadState::default()`（不弹出“手柄已断开”提示）、清空键盘与滚轮、置零 `MouseLook` 与原始鼠标增量、并暂停手柄震动。
  - `crates/victory-hle/src/modules/mnk.rs`：在 `sample()` 与 `wheel_scroll()` 中接入 `script_runtime_input_muted()`，静音时释放光标归中并丢弃滚轮累计。
  - `crates/victory-hle/tests/unit/modules/gameinput.rs`：新增 `script_mute_json_parser_checks_top_level_boolean` 与 `script_mute_watcher_tracks_mtime_and_release_grace` 单元测试。
- **验证与评审**：
  - 独立评审（Codex `gpt-6.3-astra`）：无 P0/安全问题；已合入其提出的 P1/P2 加固（截断 JSON 与非 `NotFound` I/O 失败保留状态重试、`MouseLook` 平滑速度归零、宽限期覆盖鼠标按键与扳机、`mnk::wheel_scroll` 静音丢弃）。
  - `cargo test --locked -p victory-hle --lib -- gameinput`：**76 passed, 0 failed, 2 ignored**。
  - `cargo clippy -p victory-hle -p victory --all-targets --locked -- -D warnings`：**0 warnings**。
  - `cargo xtask policy --staged`：通过。
- **限制与下一步**：本次改动已通过单测、静态复审与 `--release` 构建；需关闭旧运行实例并重启新版 `victory.exe` 后在实机验证打开/操作/关闭叠层菜单时人物完全静止且关闭后无按键泄漏。
