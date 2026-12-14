# 夜航启动器 · 原生实现

[English](../../en/journal/engineering/2026-12-14-night-drive-native.md) · [工程日志目录](../README.md) · [设计评审 R1–R3](2026-12-14-launcher-design.md)

**公开版见 [0.0.7 · 夜航启动器](#night-drive-007)。** [N2](#original-trainer-n2) 是本机离线包；N1 的宿主辅助范围是历史记录。

## 2026-12-14-night-drive-native · N1 / 实现起点

用户确认侧栏布局、完整图形设置、MFG 下载和运行状态。基于 `44da3c92` 及四份未暂存的双语评审记录。先保存原始文件与散列，再从原始源构建对照版。仓库外使用独立配置，测试只启动 GUI，不传游戏内容。

- `cargo build --release --locked -p victory` 通过；`python probe.py` 观测原生窗口客户区 940 × 674，1 个标签控件，首页有“脚本目录”，没有侧栏和 6× 快捷键；正常关闭。改动前 `cargo xtask policy` 返回 1，仅报 `frame_users.rs` 既有 2022 位十六进制连续字面量告警，不改白名单。
- 核对 `launcher.rs`、`launcher_gfx.rs`、`launcher_config.rs` 和 `play.rs`，继续使用现有配置、参数表、预热和独立运行进程。窗口依照 [Microsoft 的每显示器 DPI 指南](https://learn.microsoft.com/en-us/windows/win32/hidpi/high-dpi-desktop-application-development-on-windows) 和 [WM_DPICHANGED](https://learn.microsoft.com/en-us/windows/desktop/hidpi/wm-dpichanged) 处理缩放。
- 排除把旧脚本目录硬编码。旧菜单依赖外部脚本运行时的调用和调度接口，当前仓库没有对应的游戏逻辑调用层。[VISE](https://github.com/letilav0/VISE) 等第三方方案不能直接作为内置功能签收。不导入游戏文件、脚本、第三方 DLL 或提取表；区分可用的宿主控制和未经验证的游戏动作。

## N1-A · 第一轮原生窗口与联动

- 在 `apps/victory/src/launcher/` 将逻辑布局、原生控件、GDI 绘制、偏好命令、组件任务和高级画质分开。启动页与图形页复用配置，不使用浏览器、演示显卡或静态画质表。保留 `VictoryLauncherWindow`、独立启动子进程、原始预热参数、HUD 绘制和 `--config`。天空、海岸、棕榈、灯光均由自有代码生成。窗口使用 [WM_DRAWITEM](https://learn.microsoft.com/windows/win32/controls/wm-drawitem)。
- `play.rs` 使用 [CryptHashCertificate2](https://learn.microsoft.com/windows/win32/api/wincrypt/nf-wincrypt-crypthashcertificate2) 核对固定版本；`launcher/jobs.rs` 将下载子树交给 [Job Objects](https://learn.microsoft.com/windows/win32/procthread/job-objects)。`session.rs` 使用[本地共享页](https://learn.microsoft.com/windows/win32/memory/creating-named-shared-memory)接收专属 MFG 加载结果，通用插件加载不再设置 MFG 标志。没有把已安装当成实际倍率。
- 首次 `cargo check --locked -p victory`（101）暴露天空绘制计数器类型不明确，显式限定后发布构建通过。首次启动器单测（101）发现脚本的有类型参数没有取到版本值；修正解析后 `cargo test --locked -p victory --bin victory` 通过 67 项。首次 Clippy（101）发现赋值间距和条件嵌套；修正后两种工作区 Clippy 均通过。仓库外 `python walk.py` 使用合成配置切换六个页面、倍率、画质筛选、预览和语言；实测客户区 1024 × 770，无旧标签栏和脚本目录入口。仅检查界面，不启动游戏。

## N1-B · 配置、会话与重绘核对

- 新配置由 `LauncherConfig::open_for_gui` 严格打开。旧配置备份后再询问是否启用，不继承外部脚本同意。配置保存使用同目录临时文件替换，过滤保留键。修改器、组件状态与倍率走不同字段；仅本次跳过不改长期偏好。保留独立的原始 CLI 兼容路径。未访问或迁移用户的真实配置。
- `launcher/trainer.rs` 使用不抢焦点的原生浮层，`gameinput::trainer` 在合并手柄输入后处理限幅，识别同一手柄组合键，菜单关闭提供释放宽限。相同绘制函数生成只读预览。场景 Gamma、动态模糊强度通过 `settings::runtime::session_picture` 复用已验证的重载队列，F6 刷新底层偏好，清除覆盖后还原最新值。无重载支持时只提供宿主输入控制。没有为天气、传送等动作增加未经验证的游戏调用或移植外部脚本。
- 首次布局测试因模块可见性编译失败（101），限定父模块可见后通过。仓库外 `python nativeqa.py` 初次用固定方向键次数选择弹出菜单失准（1）；用 [GetMenuBarInfo](https://learn.microsoft.com/windows/win32/api/winuser/nf-winuser-getmenubarinfo) 和 [GetMenuState](https://learn.microsoft.com/windows/win32/api/winuser/nf-winuser-getmenustate) 读取真实选中项。环境变量删除检查首次按固定延迟读到旧值（1），改为等待实际保存。复跑验证 4K、6× → FSR 2× → DLSS 6×、INI 修改与撤销、筛选后 3 项批量设置、取消下载、合成坏文件拒绝、旧配置双路径备份、重开和无参数入口。
- `python stability.py` 通过 [PrintWindow](https://learn.microsoft.com/windows/win32/api/winuser/nf-winuser-printwindow) 重复获取合成窗口时发现个别按钮内部全空白（1）。改为在同一缓冲区合成静态按钮面，切换绘制上下文前用 [GdiFlush](https://learn.microsoft.com/windows/win32/api/wingdi/nf-wingdi-gdiflush)，7 个页面各重复 12 次不再出现该现象。此结论只针对 GUI 取图，不是游戏画面验收。
- `python catalogqa.py` 对照 R2 清单，在中英文原生窗口分别展开并取消 88 个菜单，每种语言核对 421 个非默认取值，取消不写 INI。`python screens.py` 使用独立测试配置，NVIDIA 已有运行库只读检查为 8/8 签名有效。未执行第三方下载，未在游戏中加载 MFG。单独的跨进程测试用无效合成文件验证拒绝回执、共享偏好与关停清理。只对本轮新写内容做了隔离排版；未全仓格式化。

## N1-C · 发布、回归与撤回

- `cargo build --release --locked -p victory` 生成 `target/release/victory.exe`。保留原有链接器创建导入库的提示；未增加依赖包或修改 `Cargo.lock`。从源补丁还原的独立副本也能发布构建并打开新窗口。`cargo clippy --workspace --all-targets --locked -- -D warnings` 与 `cargo clippy --workspace --all-targets --all-features --locked -- -D warnings` 均通过。
- `python stress.py` 连续进行 14 轮、每轮 8 步切页，预热后与完成时 [GetGuiResources](https://learn.microsoft.com/windows/win32/api/winuser/nf-winuser-getguiresources) 的 GDI / USER 计数均为 26 / 48，期间采样峰值为 26 / 49。大窗口下高级列表滚至末尾仍可切换分类。这个短测不能证明长期无泄漏。
- `cargo test --workspace --locked --no-fail-fast` 首轮并发返回 101：`host::cross` 1 项、`hostmem` 2 项和既有资产政策失败。原始源码和新源码分别重跑 `cargo test --locked -p victory-gpu --lib`，两版都仅在相同 2 个全局内存计数断言失败；首次跨队列失败未再复现。三例隔离均通过，不能据此断言并发问题已修复。
- 参考 [Rust 测试线程说明](https://doc.rust-lang.org/book/ch11-02-running-tests.html)，`cargo test --locked -p victory-gpu --lib -- --test-threads=1` 通过 1184 项，忽略 121 项。`cargo test --workspace --locked --no-fail-fast -- --test-threads=1` 顶层汇总为 2525 通过、146 忽略、1 失败（101），唯一失败为 `policy::tests::repository_passes_policy`。另外单独执行 `session::tests::desktop_receipt_control_round_trip_in_a_clean_process` 通过。
- `git diff --check`、双语互链与编号、隔离索引的 `cargo xtask policy --staged` 验证 43 份变更文件通过。全树 `cargo xtask policy` 仍仅报告原有 `frame_users.rs`（1），未改无关文件、豁免或真实暂存区。
- 仓库外 `python proof.py` 在独立副本重放补丁，并用 `ROLLBACK.sh` 验证源码与发布文件。相同输入下的“脚本目录 / 侧栏 / 6× 快捷项”依次为有无无 → 无有有 → 有无无 → 无有有，进程均正常关闭。源码和原版二进制回退哈希匹配，工作区保留新版本。用户操作见[启动器指南](../../launcher-guide.md)。
- 待实机核对：实际下载及签名更新、受支持构建中的菜单焦点和按键释放、画质重载、帧生成采样。未启动游戏，未录制或签收游戏性能、稳定性与画面。游戏逻辑动作仍需可验证的本地接口，不能用宿主功能的通过结果代替。

## N1-D · 修改器可用性澄清

2026-12-14，复核 N1-B 的边界：`rg` 对照 `App::migrate`、`trainer::change` 和画面中的禁用项。新 GUI 不再加载旧脚本，开启内置菜单也不会恢复旧的游戏逻辑动作。用 `Test-Path` 只读核对原运行库、插件、菜单及五个功能模块，8/8 文件仍在。旧版程序的备份哈希与 N1 前一致。文件存在、配置可恢复和游戏内功能已实测是不同结论。本次未改程序或用户配置，未回退用户版本，也未验证实际游戏效果。完整的旧功能迁移仍未完成。

<a id="original-trainer-n2"></a>

## N2-A · 恢复原菜单的交付边界

2026-12-14，接 N1-D。基线为 `44da3c92` 工作树的 N1 版本，先在仓库外备份 43 个未提交文件及其余源码，核对发布程序哈希。基线程序执行 `trainer-check` 返回 2（未知子命令）。原始要求是只分发一个程序，不能用宿主控制替代原修改器。

- 只读跟踪 `victory_trainer_menu.luau` 的 `require`、`build_tab_rows` 与输入锁，得到 1 个入口、12 个依赖和 6 个分页。无须打包用户数据、日志、代理 DLL、额外插件或无关示例。最初 PowerShell 的花括号路径解析错误（1），改用显式路径。未改原包或真实偏好。
- 通过 GitHub 发布元数据校验 [VISE v0.4.0](https://github.com/letilav0/VISE/releases/tag/v0.4.0) 的 Windows 压缩包；本地运行库、插件、两份配置及 4 个辅助模块均匹配。保留包内 VISE、Luau 声明及 [MIT 条款](https://github.com/letilav0/VISE/blob/v0.4.0/LICENSE)。遵照 [Windows 字体再分发说明](https://learn.microsoft.com/en-us/typography/fonts/font-faq)，分发构建不照搬本机字体掩码，改用 [Noto Sans SC / OFL](https://github.com/google/fonts/blob/main/ofl/notosanssc/OFL.txt)。本机未安装 Pillow（1），仅在仓库外隔离工具环境安装。
- 下一步：把原始逻辑和运行时锁定在仓库外的发布输入里，接回现有启动、静音和关闭路径。单程序分发不是把游戏、第三方图形 SDK 或用户数据塞入仓库。尚未执行游戏。

## N2-B · 单文件发布与会话

- `apps/victory/trainer_pack.rs` 在构建时读取维护者的 `VICTORY_TRAINER_PACK`，只允许经 BLAKE3 确认的 23 个文件。入口和 11 个非字体模块保持原始字节；另 1 个字形模块用 OFL 字体重新生成，两种字号覆盖原有 565 个码点。另附原版运行库、插件、两份版本配置、INI 和 5 份声明。生成文件、构建目录、程序和输入均在仓库外。[Cargo 构建脚本](https://doc.rust-lang.org/cargo/reference/build-scripts.html#change-detection)负责输入变动重建，玩家运行程序时不读取构建变量。
- `pwsh -NoProfile -File scripts/build-portable.ps1` 通过 [静态 CRT](https://doc.rust-lang.org/reference/linkage.html#static-and-dynamic-c-runtimes) 和[显式目标](https://doc.rust-lang.org/cargo/reference/config.html#buildrustflags)避免依赖额外的 MSVC 运行库。保留链接器创建导入库的普通提示。只发布通过自检的 `dist/victory.exe`，不包含用户配置、游戏或可选图形 SDK。普通 Cargo 构建继续支持无包测试，不自动下载。单程序运行不代替分发授权；发布者需复核所有组件并按 [GPL 第 6 节](https://spdx.org/licenses/GPL-3.0-or-later.html)提供对应源码。本次未对外发布。
- `run::run` 仅在请求执行且启用时调用 `embedded_trainer::prepare`，通过已知版本判断后展开至用户目录。按文件内容与完整目录清单核对，拒绝链接重定向和并发使用，[共享只读句柄](https://doc.rust-lang.org/std/os/windows/fs/trait.OpenOptionsExt.html#tymethod.share_mode)保持到会话结束。缓存异常时先验证新副本，再隔离旧缓存并保留原数据。首次启用有本机旧版时只复制固定的偏好和书签 JSON，不加载旧目录代码，不覆盖新存档。仅本次跳过、预热及离线检查不会导入用户数据。
- 已绑定导入后、主线程开始前，`script_runtime::start_at` 通过 [LoadLibraryExW](https://learn.microsoft.com/windows/win32/api/libloaderapi/nf-libloaderapi-loadlibraryexw) 和原有启动接口加载受检运行库，退出时先停止辅助线程再关闭运行库。失败显式回报，不静默切换成宿主版。`session::Page.menu` 与宿主状态独立：仅在本局初始化和首次预绘两条记录都出现时显示菜单就绪，不复用旧日志。
- 原菜单独占 `F5`、`LB + ↑`、`F6`、`F8`。`gameinput::bind_trainer_storage` 在首次输入轮询前绑定本局数据，不修改运行中进程的环境；保持释放宽限。启用时两种窗口都把画质重载、载具回正改至 `F2`、`F11`。原生辅助改为 `Insert` 或 `Home`，保留 7 项调节。启动器直接从原文提取中英文菜单清单，按原顺序为 11、10、10、10、6、3 项，预览不发送游戏指令。

## N2-C · 对照验收和纠正

- 仓库外 `prepare.py` 复核所需文件和许可。使用独立中文空格路径，程序目录仅有 `victory.exe`。`packageqa.py` 复核全部 23 个文件，17 个原文件逐字节相同（运行库、插件、两份配置、INI 和 12 个脚本）。`trainer-check --licenses` 不生成缓存。重复检查没有重写固定文件。等长改写、额外脚本和额外插件三组各自触发隔离重建，合成的第 12 个书签保留。伪造仓库标记时拒绝写入。构建负例 `negative.py` 验证仓库内输入与输出、改动入口和缺插件均拒绝（101），缺发布输入时脚本停止（1）。
- 核对 [Luau 0.750](https://github.com/luau-lang/luau/releases/tag/0.750) 与 VISE 开发套件的发布摘要。探测离线工具帮助返回用法（1），改用文档规定的参数。`luau-compile --null` 首次传入中文绝对路径无法打开（1）；切到该目录后传相对路径，13 个模块全部编译通过。实际 Windows 程序和官方离线宿主均通过中文路径检查。`pin-test.ps1` 保持 23 个读锁；官方 `vise-sdk-host.exe` 加载缓存插件，`vise-offline-demo.exe --watch` 成功解析原菜单并按无游戏设计进入空闲。这不是游戏中的启动成功回执。
- `menu_qa.py` 在独立 Luau 进程用模拟接口分别执行原包和程序展开的菜单。中英文各用键盘和手柄输入，共 4 组；每组选择 50 项、触发 84 次操作、329 次画布更新、98 次存储事件和 752 次模拟调用。核对了 12 个书签位、语言切换、初始化和首帧回执、输入释放。逐组对照标签、事件类型序列与计数一致。模拟调用不执行游戏逻辑，不能说明真实数值变化、渲染效果或性能。
- `nativeqa.py`、`acceptance_gui.py` 和 `headless.py` 使用隔离配置，覆盖中英双主题、原版 6 页与独立辅助页、切换热键、保留与拒绝迁移、无参数启动。以不可执行的文本作为输入，GUI 普通启动与仅本次跳过分别携带和移除 `VICTORY_TRAINER`，持久偏好仍开启。`launch --config` 的启用、关闭及旧配置均未带入外部路径，文本被拒绝（1），没有执行游戏。只读确认本机存在旧配置和数据入口，未保存或更改它们。
- `catalogqa.py` 分别检查两种语言的 88 个图形选项和 421 个非默认值。取消后无 INI 写入。另核对 6×、切换至 FSR 再回 DLSS、MFG 异常文件拒绝和取消安装。`stress.py` 连续 14 轮各 8 步，前后 GDI / USER 计数均为 26 / 48，峰值 26 / 49。没有下载图形组件、启动游戏或验收帧率。

## N2-D · 从干净副本复建及路径保护

- `proof.py` 首次核对发现双语代码标识顺序不同（1），同步顺序后通过。初次无索引重放时新增的 PowerShell 脚本变为 LF（1）；按 [Git 属性](https://git-scm.com/docs/gitattributes)还原该新增块的 CRLF 与对象标识后，Windows shell 又在标准输入剥离回车，反向补丁失败（1）。直接检查补丁和脚本文件均成功。改用 [git apply](https://git-scm.com/docs/git-apply) 直接读取脚本内的补丁，重放和撤回哈希相符。相关失败均保存在仓库外证据中。
- 首次从补丁复建时，功能和内容校验通过，但额外路径检查失败（1）。只定位到两个编译目录字面值。`env!("CARGO_MANIFEST_DIR")` 在原有仓库保护与录制检查中绕过了 [Rust 源路径重映射](https://doc.rust-lang.org/rustc/remap-source-paths.html)。`victory_core::policy` 改用编译期路径标记额外拒绝本构建目录；不变更规范化祖先的 `.victory-root` 拒绝规则。该标记不用于授权，冲突只会多拒绝。录制和帧日志通过 `victory_pipeline` 复用同一检查，其他克隆和无法解析的输出也拒绝。没有增加依赖或改变 `Cargo.lock`。
- `cargo test --locked -p victory-core -p victory-pipeline --lib` 分别通过 37 和 13 项，`cargo test --locked -p victory-gpu --lib host::recorder::tests -- --test-threads=1` 通过 9 项。发布脚本增加本机路径和动态 CRT 导入检查。原工作树与独立重放树重新发布，均通过 `packageqa.py`。UTF-8 / UTF-16LE 检查不再发现受检源码、构建账户、旧包、发行输入或测试路径。两个独立编译的程序哈希不同，不宣称跨目录编译逐字节相同；两份程序展开的 23 个文件完全一致。

## N2-E · 最终验证与撤回

- `cargo test --locked -p victory --bin victory` 在带包和无包构建中最终均通过 82 项，另有 1 项忽略的桌面回执测试单独通过。覆盖同机旧偏好一次性迁移、跳过旧就绪日志、只读文件锁、目录外写保护和进程间结果。HLE 单测 426 项通过，5 项忽略；另单独验证隔离子进程中的按键归属、菜单静音和放开后的宽限。`cargo clippy --workspace --all-targets --locked -- -D warnings` 及增加 `--all-features` 的检查均通过。
- 两次 `cargo test --workspace --locked --no-fail-fast -- --test-threads=1` 均返回 101。首轮 2533 项通过，增加跨进程与路径回归后最终顶层汇总 2536 项通过、146 项忽略、1 项失败。唯一失败仍为 `policy::tests::repository_passes_policy`。全树 `cargo xtask policy` 仅报告既有 `crates/victory-loader/src/heap_sites/frame_users.rs` 连续 2022 位十六进制（1），文件与基线、HEAD 一致。未更改该文件或白名单。隔离索引 `cargo xtask policy --staged` 核对当前工作树 57 个变更文件通过；`git diff --check` 和双语链接、锚点、编号检查通过，真实暂存区未变。
- 同一程序副本、相同的 `trainer-check` 与合成窗口输入：N1 无原菜单（2，未知命令）→ N2 有原菜单（0，50 项）→ 撤回 N1（2）→ 重放 N2（0）。四次均无脚本目录，保留 6×，窗口探针均返回 0。`ROLLBACK.sh` 在独立源码和程序副本上恢复原始哈希，重新应用后逐项与新文件匹配。原发布文件和原修改器留在原处。正式单程序 25535488 字节；哈希和命令流保存在仓库外。
- 实机边界：没有启动游戏、写入真实存档、实际改动天气或角色状态，没有用离线结果签收这类效果。后续在获准的离线游戏环境中核对实际引导、首次菜单回执、各页效果、手柄输入和退出恢复。交付及使用见[启动器指南](../../launcher-guide.md#trainer-release)。

## N2-F · 发行文件复核

2026-12-14，针对构建状态追问，用 `Get-FileHash` 复核 N2 的 `dist/victory.exe`：目录中仅有该程序，25535488 字节，与 N2-E 发布摘要一致。独立副本执行 `trainer-check`，基线、发行版、撤回与重放的退出码为 2、0、2、0；发行版识别 23 个文件、13 个模块、6 页、50 项和 12 个书签位。复核没有重编程序、启动游戏或改动用户配置。实机验收边界沿用 N2-E。

<a id="night-drive-007"></a>

## 2026-12-14 · 0.0.7 / 夜航公开版

- 用户要求更新中英文首页并打标签发布。复核 `origin/main-4090` 位于 `44da3c92`，上个正式标签是 `0.0.6`。对照 N2-F 归档，57 个待提交文件与已验收副本一致。普通 Actions 构建没有完整菜单，而本机包包含不适合公开托管的版本数据，两者都不能原样作为公开发行文件。
- `scripts/build-portable.ps1 -PublicRelease` 使用独立构建和输出目录。公开清单锁定 21 个文件，包括原菜单、13 个 Luau 模块（含入口）、运行库、插件和许可；排除两份游戏版本配置。源码仓库不存放发行输入。经扫描，程序内 21 项内容均匹配，两份被排除的文件在 LF 和 CRLF 形式下均不存在。首页列出下载、自检、离线准备与编译差异，配套菜单源码包仅含同版文本和声明。
- `embedded_trainer::verified_package` 优先复用已验证的本机版本数据。`trainer-check` 不联网。只在明确运行 `trainer-check --prepare` 或为受支持版本启用修改器时，才通过 [WinHTTP](https://learn.microsoft.com/windows/win32/api/winhttp/nf-winhttp-winhttpreaddata) 从 [VISE v0.4.0](https://github.com/letilav0/VISE/releases/tag/v0.4.0) 固定修订取回缺少的配置。[禁止重定向](https://learn.microsoft.com/windows/win32/winhttp/option-flags)，限制响应体大小和[超时](https://learn.microsoft.com/windows/win32/api/winhttp/nf-winhttp-winhttpsettimeouts)，转换换行后按原版长度和 BLAKE3 核验。验证失败不会安装未受信文件，也不从网络取得可执行代码。
- 独立中文路径实测：首次自检 21 项，主动准备后 23 项与 N2 逐字节匹配；重开没有再请求，损坏一项仅重新取回一项且保留模拟书签。已具备本地配置时无需联网。官方离线宿主和编译器检查通过，中英文键盘、手柄合成对照各 50 项、84 次操作一致。普通版与公开版 `cargo test --locked -p victory --bin victory` 各通过 84 项、忽略 1 项；两种构建的默认及全特性工作区 Clippy 通过。未启动实际游戏，不将合成对照等同于实机效果。
- 按顺序提交双语说明与实现、创建带注释标签、发布核验过的程序、配套 ZIP 和校验清单。`release.yml` 保留 Windows 构建和打包；仅在提交尾注 `Portable-Release: 0.0.7` 与推送标签精确匹配时交由维护者发布，避免自动上传仅带宿主辅助的程序。发布操作使用 [gh release create](https://cli.github.com/manual/gh_release_create) 的草稿和标签校验，核对官方下载摘要后再设为正式版。完整结果保存在仓库外的发布审计记录。必要时退回上版，不覆盖已发布标签。

### 发布前核对与回退

- 公开程序为 24627200 字节。仓库外 `source.py` 逐项比对 19 个文本条目与程序内原文。从源码包和上游两份运行组件还原 21 个输入，在补丁还原的独立树上重建，`publicqa.py` 验证通过。不同构建位置的程序哈希不相同；两次准备后的 23 项内容一致。Windows ZIP 仅收录公开程序、示例配置、双语首页和许可，单文件与 ZIP 内程序须同哈希。
- 脚本目录始终不出现在 GUI。相同空目录执行 `trainer-check`：N2 本机包 23 项 → 公开包 21 项及待准备提示 → 回退 23 项 → 重放 21 项，均退出 0。独立源码与程序副本撤回后均与原哈希相符。`git diff --check`、首页锚点及双语互链通过，隔离索引 `cargo xtask policy --staged` 检查 60 份文件通过。全树 `cargo xtask policy` 仍因 N2-E 所记的未修改文件返回 1，无白名单变动。
