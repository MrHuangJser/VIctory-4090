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
