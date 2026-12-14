# 启动器评审稿：夜航与内置修改器

[English](../../en/journal/engineering/2026-12-14-launcher-design.md) · [工程日志目录](../README.md) · [上次的外部运行时方案](2026-12-13-script-runtime-gui.md)

**公开版请看 [0.0.7 发布记录](2026-12-14-night-drive-native.md#night-drive-007)。**

**已确认，参见[原生实现 N1](2026-12-14-night-drive-native.md) 和[原版修改器单文件发行 N2](2026-12-14-night-drive-native.md#original-trainer-n2)**。N2 替代 N1 仅提供宿主辅助的交付方案。评审历史：[R3 · 组件与缓存中的 MFG](#launcher-mfg-r3) · [R2 · 侧栏启动台的完整图形设置](#launcher-graphics-r2)。R1 留作对照。

## 2026-12-14-launcher-design · R1 / 待评审

基于 `44da3c92`。这是交互提案，不是已发布的功能。目标：配好一次后即可启动；开启修改器不需要寻找、安装或维护脚本。只做界面原型和文档，不改启动代码、用户配置和仓库外原件。

### 为什么改

- 复现条件：已有可用配置，再次打开 GUI。按 [原图解](../../launcher-guide.md) 和 `apps/victory/src/launcher.rs` 的 `build_controls` 核对，首屏仍有四个位置输入框，底部六个操作并列。源码还有引擎画质页和后加的修改器目录组，不能把旧四页图解当作现状。
- 假设：把一次性配置移走，比只换配色更能减少日常操作。对照 VODKA `0585b408` 的 [窗口框架](https://github.com/skuza-oss/vodka/blob/0585b4086b34ce767e0e2e16274ddab240ceba9a/launcher/src/shell.css#L1-L55)、[启动页](https://github.com/skuza-oss/vodka/blob/0585b4086b34ce767e0e2e16274ddab240ceba9a/launcher/src/main.ts#L1326-L1479) 和 [操作栏](https://github.com/skuza-oss/vodka/blob/0585b4086b34ce767e0e2e16274ddab240ceba9a/launcher/src/main.ts#L4837-L4917)，借用常驻导航、按就绪状态换页、少量快捷项和固定启动位置。按[上游说明](https://github.com/skuza-oss/vodka#mods)，不沿用其文件式 Mods 管理。仅查阅公开源码与说明，未运行对方程序。
- 排除“隐藏输入框即可”：`LauncherConfig::effective_script_runtime_dir` 仍会回退到外部目录；`validate_for_launch` 仍验目录；`build_launch_env` 最后还有自定义覆盖；`run.rs::script_runtime` 与 `gameinput.rs::script_mute` 仍依赖外部运行时与文件。

### 评审决定 1 · 日常首屏

推荐 **侧栏启动台**。打开后既能直接启动，也能在同一屏核对原生分辨率、光追和修改器，不用翻到高级页确认本次配置。**全景启动** 把画质项收进二级页，适合很少改动设置的用户；**双栏调校** 同时展示画质和修改器，适合频繁对照。三种排版仅供取舍，不建议维护三套产品。

桌面设计基准为 1024 × 645。沿用 Windows 中英文字体，跟随系统深浅色，可手动切换。以石墨色衬底、青柠色主操作、细分隔线和原绘海湾剪影取代密集的组框。当前画质方案本身可点选。场景、硬件和状态都是示例，不取游戏素材或实机监测值。

| 区域 | 建议保留 | 移出日常操作 |
|---|---|---|
| 首次启动 | 已有配置直接复用；否则只需定位游戏并检查必要组件 | 使用独立默认存档与缓存位置；以后在设置修改 |
| 启动台 | 画质方案、分辨率、超分、帧生成、光追和修改器总开关 | 选项改变时同步摘要，偏离预设显示“自定义” |
| 图形设置 | 显示与渲染、引擎画质 | 88 项浏览器、搜索、导入和生效时机归到引擎画质，不删功能 |
| 修改器 | 世界、玩家、载具、传送、镜头 | 无运行时、插件安装、脚本选择或目录操作 |
| 输入与 HUD | 手柄、键鼠、改键、F3、录制 | 保留 HUD 实时预览，明确与启动生效的选项区分 |
| 组件与缓存 / 设置 | 依赖检查与修复、预热范围、语言、运行模式 | 路径、重置、自定义环境、实际生效值与日志仅在需要时展开 |
| 固定底栏 | 就绪状态、预热着色器、启动游戏 | 有效改动自动保存，保存失败留在原页解释；不与六个同权按钮抢位置 |

### 评审决定 2 · 修改器属于产品，不是插件入口

1. **启动前**：新配置默认关。首页开关和详情页共用同一份偏好；关着也可预设、预览。试选“世界 → 深夜”，在菜单预览里换到正午，返回后仍为深夜。预览不启动游戏、不改正式配置。启动按钮旁的“仅本次不启用修改器”不清空偏好。
2. **游戏中**：保留现用菜单习惯 `F5` / `LB + ↑`。启动时从偏好复制本局状态，连接确认后才显示“已连接”。启动器与浮层共享本局值；关闭浮层即交还输入。仅预览和本局可改变的值不得回写启动方案。传送、修复等单次动作只允许本局主动触发，不随启动重放。退出清除本局状态。
3. **键位冲突**：仅核了仓库外菜单的交互标签与按键，未导入其实现。原菜单快捷操作与 `crates/victory-hle/src/modules/lifecycle.rs` 的 `F6` 画质重载、原生键鼠下的 `F8` 载具镜头切换存在潜在冲突。首版保留宿主键位，冲突动作进菜单，改键时查重。没有实机复现双触发。
4. **异常**：修改器不可用或版本不兼容时说明原因，提供“仅启动游戏”，不要求重新找文件。游戏本身未配置时单独引导，不把两类问题混在一起。

### 评审后才开始的工程边界

- 保留 `victory.exe gui`、`launch --config` 和 `launch_game_detached` 的进程边界。先用原生布局与主题控件验证首页、焦点、键盘导航、缩放和中英文；不在游戏进程内引入网页界面。沿用 `LauncherConfig`、预热范围、缓存隔离和 HUD 数据源。原型没有实现全部高级控件。
- 拟用无路径的 `TrainerSettings` 管理开关、快捷键与持续项。旧配置先备份，保留其他字段，首次迁移需确认是否开启；忽略旧目录，不扫描、删除或自动执行旧脚本。GUI 和无界面配置启动统一处理旧键，合并 `custom_env` 后也不能让 `VICTORY_SCRIPT_RUNTIME_DIR` 重新生效。预热与本次跳过均不启用修改器。
- 目标是随程序构建的自有模块：启动器管理，运行进程执行，浮层与启动器走同一套状态和应答。以菜单开关状态直接控制输入，替代文件轮询；退出、失焦或断连释放输入。不能把外部目录改成固定值，也不把第三方 DLL、游戏相关脚本或提取数据复制进仓库。功能逐项确认能否独立实现，在无外部运行时、离线环境中验证。未通过的项目标“不可用”，不承诺整套旧菜单已移植。
- 签收顺序：评审排版和本局语义 → 用合成状态验证界面 → 核对迁移、关闭与异常路径 → 真机核对菜单输入、单次操作不重放和关闭时的基准。撤回时保留旧配置和仓库外文件，避免不可逆迁移。

### 核对与撤回

`git status -sb` 起始干净；`git rev-parse --short HEAD` 为 `44da3c92`。改动前 `cargo xtask policy` 返回 1：`crates/victory-loader/src/heap_sites/frame_users.rs` 已有连续 2022 位十六进制字面量告警；该文件相对 HEAD 无差异。不改白名单。原型在仓库外，撤回只需去掉本条记录和两版索引增量。

- R1 是仓库外合成交互，不是运行时测试。用 `rg`、`Get-Content`、`Invoke-RestMethod` 查阅上述源码与公开参考；一次 PowerShell 花括号路径解析失败（1），改用显式路径。无现成可解析的 Playwright 模块，在仓库外隔离使用 `playwright-core@1.57.0`。
- `python render.py` 包装临时检查页，`node view.cjs` 检查深浅色、窄屏和菜单。首轮发现窄屏导航拥挤，改为短标签；`node check.cjs` 首次检查失败（1，英文侧栏文字溢出），缩短中等宽度的间距后复跑通过（0）。3 种布局 × 2 种语言 × 6 页 × 9 个宽度（320–1024 px）共 324 组水平溢出检查，另有 171 次模拟操作，覆盖预设、自定义、关闭时预览、单次跳过、菜单改键、本局恢复和首次配置。未验证实际手柄、存档、原生 DPI、性能或游戏画面；未启动游戏或运行 Rust 测试套件。
- 仓库外 `python review.py` 首次双语核对因标识符顺序不同失败（1），对齐英文语序后通过。首次补丁重放因仓库外缺少行尾规则而出现 CRLF，哈希对比失败（1）。只对副本使用 `git -c core.autocrlf=false apply --no-index`，未改 Git 配置。两版索引各自的本条链接数为 0 → 2 → 0，`ROLLBACK.sh` 还原的哈希与原始值相同；重新应用后四份文档逐字节相符。
- 互链、章节、编号、命令、`git diff --check` 和隔离索引下的 `cargo xtask policy --staged` 通过（`asset policy: 4 files ok`）。改动后全树 `cargo xtask policy` 仍仅报上述原有问题（1），实际暂存区不变。下一步请确认首页布局及本局设置是否应在退出时还原。

<a id="launcher-graphics-r2"></a>

## 2026-12-14-launcher-graphics · R2 / 侧栏启动台

### 评审反馈与基线

同一版本 `44da3c92`。要求完整展示高级图形选项，并能选 MFG 多帧倍率。对 R1 执行 `node state.cjs`：图形设置只有两个分组；高级项独立编辑器数为 0，首页只有关闭、DLSS 2×、FSR 2×，没有 4× 入口。这是评审稿的遗漏，不是原生程序缺少这些枚举。改动仍限于合成设计与双语记录。

### 数据与判断依据

- 对照 `apps/victory/src/launcher.rs` 的 `FG_MULT_OPTS`、`FG_TYPE_OPTS`，以及 `crates/victory-core/src/launcher_config.rs` 的 `compute_resolutions`、`effective_dlss_mode`、`build_launch_env`。NVIDIA 和自动后端可请求关闭或 2×–6×；项目中显式 FSR 3 / 实验 FSR 4 仅发出 2×。后端自动选择不等于动态倍率。
- `python catalog.py` 只取 `crates/victory-game/src/settings.rs` 的设置元数据和 `apps/victory/src/launcher_gfx.rs` 的双语文案。核对 9 类、88 个键、421 个非默认取值、21 个旧别名、3 个反向项，未复制布局偏移或游戏内容。参照[生效时机](../../hidden-gfx-settings-research.md)与[帧生成说明](../../dlss.md)。
- [NVIDIA 支持表](https://www.nvidia.com/en-us/geforce/technologies/dlss/)和[固定倍率说明](https://www.nvidia.com/en-us/geforce/news/nvidia-app-dlss-4-5-dynamic-multi-frame-generation-available-now/)用于区分 RTX 40 原生 FG 和 RTX 50 MFG。按 [Streamline §6.2、§14.1](https://github.com/NVIDIA-RTX/Streamline/blob/main/docs/ProgrammingGuideDLSS_G.md) 与 [DLSS-G 接口](https://github.com/NVIDIA-RTX/Streamline/blob/main/include/sl_dlss_g.h)，核对 `crates/victory-gpu/src/streamline.rs` 的 `dlssg_generated_frames`：固定倍率减 1 是请求的生成帧数，受 `numFramesToGenerateMax` 限制。请求、设备上限与实测呈现不是同一个数。

### 评审路径

本轮锁定侧栏布局。图形页基准为 1024 × 770，进入时直接展示高级画质。倍率由启动台、高级画质快捷栏和帧生成页共用。评审稿中的“启动”“写入”和“导入”只操作合成状态，未读取本机游戏配置。中英对照图册每种语言 25 页，页首可跳转索引和同页译本。

| 评审位置 | 查看内容 |
|---|---|
| 01–03 · 总览、显示输出、超分与光追 | 主机模式、标准与自定义尺寸、基础帧率、录制、HUD、6 档超分、6 种模型选择、3 条光追路径。各自显示选择值与预计内部尺寸。 |
| 04–06 · 帧生成 | 关闭、2× FG、3× / 4× / 5× / 6× MFG。RTX 4090 原生示例选 4× 时保留请求并提示上限 2×；切换 RTX 5090 的 6× 示例可看到 1 帧渲染加 5 帧生成。FSR 只允许关闭或 2×。保留过场暂停，第三方兼容选项与原生 MFG、内置修改器分开。 |
| 07–19 · 高级画质 | 阴影 10、光照 8、光追 5、体积 3、水体 8、贴图与 LOD 23、世界细节 16、后期与显示 11、实验 4。“展开全部”显示全部 88 项，单击名称看解释、规范键、旧别名、来源与生效时机。 |
| 20–21 · 单项与批量 | 支持双语搜索、按生效时机和已修改项筛选。批量操作跨页但限于匹配结果；未定义的值保留，可先确认后撤销。 |
| 22–24 · 运行与配置 | 单项覆盖优先于预设；`default` 继承当前预设，不是强行关闭。性能、高画质、极致分别定义 57、72、72 项。可检查模拟 INI、兼容导入、运行模式、自定义环境变量与只读预览。 |
| 25 · 启动台 | 回到首页检查倍率与超分联动。修改器仍可单独启停或仅本次跳过，无脚本路径控件。 |

71 项为 `Now`，支持热重载的运行条件下可用 F6 请求更新；17 项为 `Reset`，默认重启生效，实验性重建单独标注。极致预设仍把全局光照设为高、体积全分辨率步进设为关，反向项以 0 为最高质量。

### 验证、撤回与边界

- 先运行 `cargo test --locked -p victory-game --lib -- settings`（7 通过）和 `cargo test --locked -p victory-core --lib -- launcher_config`（11 通过）。这些是现有 Rust 配置测试，不证明 GPU 支持指定倍率。
- 仓库外 `node state.cjs` 初次沿用 R1 的选择器超时（1），改为同时识别两版图形导航。首轮窄屏检查发现设置页链接越界和触屏长名称被截断（1），修正边距和输入框留白。最终 `node checks.cjs` 逐项核对 88 个编辑器及说明、别名、预设、批量范围、回退和后端切换；`node roundtrip.cjs` 核对 421 个非默认值往返及 576 组输出联动。执行 `node layout.cjs` 和 `node layout.cjs touch`，每轮覆盖 782 组水平布局检查（320–1024 px）。
- `node book.cjs` 先后因禁用后的模型框和空结果专用按钮超时（各 1），已按真实控件状态调整操作顺序。首轮排版检查发现密集页溢出和 Gamma 枚举断行问题（1），收紧行距、增加断行点后复核通过。`python pdf-check.py` 用 pypdf 逐项核对两种语言的 88 个键和 421 个取值、120 个内部链接及 8 处外部引用；Poppler 渲染 50 页，抽看倍率、长列表、批量与导入页面。图册及检查输出均在仓库外。
- 仓库外 `python transaction.py` 对文档和预览副本独立重放。同一探针观测到 R1 → R2 → 回退 → 重放的独立画质编辑器数为 0 → 88 → 0 → 88，4× 请求为无 → 可选 → 无 → 可选。两版索引在 HEAD → R2 → 撤回时各为 0 → 2 → 0 个本条链接，原始哈希一致。保留 R1；`git diff --check`、双语互链及锚点、隔离索引的 `cargo xtask policy --staged`（4 份文档）通过。改动前后全树 `cargo xtask policy` 均返回 1，仅报 R1 记录的 `frame_users.rs` 既有问题，未改白名单。
- 主程序、配置和运行时未修改。未做实机帧生成、帧率、画质、游戏内交互或性能签收。下一步只待评审：核对是否保留超过设备上限的目标倍率，以及分类和全量视图的切换方式。

<a id="launcher-mfg-r3"></a>

## 2026-12-14-launcher-mfg · R3 / 组件与缓存

### 漏项与核对

- `44da3c92`，延续 R2 的侧栏设计。用 `node state.cjs` 打开“组件与缓存”：没有 MFG Unlocker 下载按钮、独立状态或帧生成页的直达入口；原帧生成页只有第三方开关。不是项目没有下载能力。`apps/victory/src/main.rs` 已有 `GetMfg`，`apps/victory/src/play.rs` 的 `get_mfg` 调用仓库内的下载工具。原生 `launcher.rs` 的 `ID_MFG_UNLOCK` 只用于启用偏好。
- **原生路径**：`victory get-dlss` 使用 `scripts/get-nvidia-sdks.ps1`，默认 Streamline `v2.14.16`，8 个 DLL 含 `sl.dlss_g.dll` 和 `nvngx_dlssg.dll`。`has_streamline` 只检查基础文件，不能单凭超分可用判断帧生成组件齐全。文件齐全也不说明设备支持所选倍率，参见 [Streamline §14](https://github.com/NVIDIA-RTX/Streamline/blob/main/docs/ProgrammingGuideDLSS_G.md)。
- **第三方路径**：`victory get-mfg` 对应 `scripts/get-mfg-unlocker.ps1` 固定的 [MFG Unlocker v1.7.2](https://github.com/dashdogy/MFG-Unlocker/releases/tag/v1.7.2)，约 5 MB，校验压缩包和 DLL 的 SHA-256。固定版本不等于上游最新版。安装、`mfg_unlocker` 偏好、`load_mfg_if_requested` 的加载结果与实际呈现必须分开。

### 评审路径与实现边界

1. 组件页将 NVIDIA 官方运行库和第三方兼容组件分行。下载前先确认来源、版本与校验方式；可以取消，校验失败提供重试。安装后默认不启用。帧生成页在缺失时提供“去下载”，安装后两页共用一个启用偏好。选择 FSR 时不使用此组件。
2. 本次运行单独显示未加载、待启动、已加载或加载失败。运行期间不替换文件。载入成功不等于已生成额外帧；缺少呈现样本时保持待确认。右上角可切换 8 种模拟场景。所有操作均不访问真实安装目录，不下载、不执行、不移除任何组件。
3. 实现时不能把 `spawn_victory_tool` 成功拉起进程当下载成功，需等待退出并复查目标文件。另一个误报风险：`play.rs::load_mods` 也调用 `crates/victory-gpu/src/streamline.rs` 的 `load_mod`，任意成功分支都会设置 `MFG_LOADED`。仅据这个通用标志不能确定是 MFG Unlocker 成功加载。应由本次游戏进程回报该组件的专有结果；无回执时不宣称已加载。以上为源码检查，并非复现了真实设备误报。

### 验证与撤回

- `node components.cjs` 验证确认、取消、下载进度、校验、重试、修复、双页联动、FSR 排除、本局回执和 88 项回归；加载评审界面后观察到 0 次 HTTP 请求、0 次浏览器下载和 0 个页面异常。`node layout.cjs` 和 `node layout.cjs touch` 分别通过 1380 组布局检查。
- 仓库外 `node book.cjs` 生成中英对照补充图册；`python validate.py` 核对项目固定版本、文件清单、12 页渲染、34 个内部链接和 6 处来源链接。抽看首次进入、安装确认、已加载、失败重试页面。
- `python transaction.py` 在独立副本上检查 R2 → R3 → 回退 → 重放，组件下载入口和状态栏数量均为 0 → 1 → 0 → 1，回退哈希匹配。双语互链、锚点、`git diff --check` 和隔离索引的 `cargo xtask policy --staged`（4 份文档）通过。改动前后全树 `cargo xtask policy` 仍仅报 `frame_users.rs` 原有问题（1）。未改正式代码、用户配置或白名单；没有实际下载或实机倍率验证。下一步待界面评审后再接入原生下载器和专属状态回执。
