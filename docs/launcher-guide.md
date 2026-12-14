# 启动器：从首次配置到复现实验

[English](en/launcher-guide.md) · [文档目录](README.md)

这是 Windows 原生“夜航”启动器的操作说明。先确认使用的是同一份 `victory.exe` 和同一份配置。旧版标签页图解仅供历史对照。实现与测试范围见[工程日志](journal/engineering/2026-12-14-night-drive-native.md)。

## 第一次启动

双击[公开发行版](https://github.com/MrHuangJser/VIctory-4090/releases/tag/0.0.7)的程序，或在程序所在目录执行第一条命令。选择游戏程序后再按“启动游戏”。要更换程序或数据、缓存、工作目录，进入“设置”。这些位置必须在仓库外，存档目录不能放进缓存。左下角切换语言；主题可跟随系统或单独选择深色、浅色。小窗口可滚轮或 Page Up / Page Down 滚动。

```powershell
.\victory.exe gui
.\victory.exe gui --config <profile.toml>
.\victory.exe launch --config <profile.toml>
```

默认配置为 `VICTORY_HOME` 下的 `victory-launcher.toml`，未指定时在 `%LOCALAPPDATA%\victory`。选择项自动保存；自定义尺寸在离开输入框时提交。格式损坏的配置不会被当作新配置覆盖。多组设置用不同的 `--config` 文件。

## 1 · 启动台

点击顶部方案名选择原生 1440p、4K 画质、1440p 高帧率或 1440p 画质。快捷栏可以更改输出分辨率、超分、帧生成、光追和修改器。需要排查时先关闭帧生成；组件和缓存状态可直接跳转查看。

## 2 · 图形设置

- **显示输出**：主机模式、输出尺寸、全屏、帧率上限、录制和 HUD。Series S 固定 1920 × 1080。预计内部尺寸仅供参考，实际输入以运行时为准。
- **超分与光追**：选择 DLSS 模式及模型，或关闭超分。光追选择硬件、软件或关闭。见[超分与帧生成](dlss.md)、[光追路径](fork-ray-tracing.md)。
- **帧生成**：关闭、2×、3×、4×、5×、6×。项目的 FSR 3 与实验 FSR 4 后端只允许 2× 或关闭。自动是后端选择，不是动态倍率。RTX 4090 的原生上限参考为 2×，更高请求不代表更高的实际呈现。运行期间如有 DLSS 呈现样本，底栏显示最近一次读数。
- **高级画质**：9 类 88 项。按中英文标签、键、描述或旧别名搜索；点击名称展开详情，右侧更改取值。可展开所有类别、只看已修改项或按生效时机筛选。“批量”覆盖筛选结果的所有分页，预设没定义的项不改；“撤销”回到上次设置。单项默认值继承预设。
- **运行与配置**：全局画质预设、INI 查看与导入、运行模式、逐条环境变量覆盖和只读预览。先确认导入的有效项和忽略项。外部编辑后点“重新读取”，避免覆盖磁盘上的更新。`F6`（启用原版修改器时为 `F2`）请求重载 71 个 `Now` 项，17 个 `Reset` 项默认需重启。实验重建可能停顿。见[设置说明](hidden-gfx-settings-research.md)。

<a id="trainer-release"></a>

## 3 · 内置修改器

**玩家只需单文件发行版里的 `victory.exe`。** 打开「修改器 → 随游戏启用」，正常启动受支持的游戏版本，按 `F5` 或 `LB + ↑` 打开原版 v13 菜单。仅用于离线单机。默认关闭；「启动游戏」旁的下拉菜单能仅本次跳过。修改器运行库和菜单已内置，无需选择脚本目录。公开版不附带游戏版本数据；它优先复用本机通过校验的两份配置。只有实际启用且本机缺少有效配置时才自动从 [VISE v0.4.0](https://github.com/letilav0/VISE/releases/tag/v0.4.0) 获取，准备好后可离线使用。游戏本体和可选图形 SDK 不在程序内。

| 原菜单 | 项数 | 示例 |
|---|---:|---|
| 玩家 | 11 | 恢复状态、无限体力、移动选项 |
| 载具 | 10 | 修复清洗、翻正、载具选择 |
| 世界 | 10 | 天气、时间、环境与交通 |
| 传送 | 10 | 标记点、返回、地标、12 个本地书签 |
| 视角 | 6 | 自由镜头、视野、遥测、快照 |
| 设置 | 3 | 语言、单位、恢复默认 |

- **入口与状态**：启动器展示菜单原文，不把预览当作游戏指令。「已启用」是下次启动偏好，「运行库已加载」只说明 VISE 启动成功，「菜单已就绪」来自本次菜单记录。遇到不支持的版本或初始化失败，可仅本次跳过，不要手动放入其他插件。
- **操作**：`Q / E` 或 `LB / RB` 切页，方向键或十字键选择和调整，`Enter / A` 确认，`Esc / B` 返回，`F / Y` 恢复默认。`F6` 自由镜头，`F8` 快照。启用原菜单的本局，画质重载和载具镜头回正改为 `F2`、`F11`；否则仍是 `F6`、`F8`。
- **辅助**：保留 7 项独立的输入、震动、回正、Gamma 和动态模糊调节。用 `Insert` 或 `Home` 打开辅助面板，避免抢原菜单快捷键。辅助面板本局调节不写回预设，原菜单自己的持久选项与书签仍会保存。
- **迁移与缓存**：首次打开带 `[script_runtime]` 的旧配置时保留同目录 `*.toml.pre-night-N.bak`，原来启用的用户重新确认。GUI 和 `launch --config` 均不按旧路径执行代码。首次实际启用时，若本机同一数据目录下有旧版偏好与书签，则只沿用菜单自己的数据文件（包括已开选项），不覆盖新数据。运行库从程序内自动展开至 `VICTORY_HOME/trainer/v13`，未指定时使用默认用户目录。校验不符时隔离旧缓存并重新生成，旧包、原始偏好和日志均不打入发布文件。
- **自检与离线准备**：`victory.exe trainer-check` 不联网，检查公开版的 21 个内置文件（含 13 个 Luau 模块）和运行库导出。提示还需版本数据时，先连网运行 `victory.exe trainer-check --prepare`。两份配置均通过内容和长度校验后共 23 个文件，6 页、50 项。两条命令都不执行插件、启动游戏或导入旧偏好；如网络不可用，可暂时跳过修改器。`victory.exe trainer-check --licenses` 显示内置声明。自检不证明每个操作在游戏中生效。
- **维护者发布**：公开版用仓库外的 `trainer-v13` 输入运行 `pwsh -NoProfile -File scripts/build-portable.ps1 -PublicRelease`，结果为 `dist-public/victory.exe`。发布根目录默认是仓库同级的 `victory-data/portable`，可用 `VICTORY_PACKAGE_HOME` 指定。普通 Cargo 构建不含菜单，未加公开开关的本机包也不能上传。用发布标签对应的源码，配合已核验缓存中的 `licenses`、`plugins`、`scripts`（不含 `.data`）、`vise.ini` 和 `vise_core.dll`，可还原构建输入；不要复制版本数据、日志或个人偏好。公开版只读取锁定清单中的文件。详见[发布记录](journal/engineering/2026-12-14-night-drive-native.md#night-drive-007)。
- **还原公开版输入**：把 [v13 菜单源码](https://github.com/MrHuangJser/VIctory-4090/releases/download/0.0.7/victory-trainer-v13-source.zip) 解压到仓库外的发布根目录。只需再从 [VISE 0.4.0 Windows Runner](https://github.com/letilav0/VISE/releases/tag/v0.4.0) 取 `vise_core.dll` 和 `plugins/vise-luau.asi`，按原相对位置放入 `trainer-v13`。构建时会核对完整清单的 BLAKE3，内容不符就停止。

## 4 · 输入与 HUD

选择自动、键鼠、手柄或 DualSense，检查捕获鼠标和输入法选项。`F3` 切换 HUD。预览使用同一绘制函数和示例数据，不是实测。可调整停靠角、逻辑或物理核心以及监测模块。检查输入用 `victory.exe pads --seconds 15`。

## 5 · 组件与缓存

官方 NVIDIA 组件检查 8 个 DLL，包含帧生成插件和模型。第三方 MFG Unlocker 单独显示，既不是官方 MFG，也不是修改器。确认来源后才下载，核对固定版本和 SHA-256；安装后默认关闭。文件通过校验、允许加载、当前进程已加载和已生成帧是四件不同的事。FSR 不加载该兼容组件。不能在游戏运行时替换组件。命令行路径是 `get-dlss`、`get-mfg`、`get-fsr` 和 `get-d3d12`。

“清理缓存”会要求确认，仅针对生成的着色器和管线。预热已用或全部管线时，按当前图形配置构建，不启用修改器和第三方帧生成组件。

## 6 · 设置

维护游戏和数据位置、外观、跳过开场、已有内容偏好与高级配置。恢复启动偏好保留路径和独立的 INI 文件。高级变量仅用于明确的对照试验；避免覆盖启动器管理项。见[环境变量](env-switches.md)。

## 如何选起始配置

以下是对照起点，不代表保底帧率或所有硬件都支持该倍率。先核对运行库、输出与日志，再提高负载。

| 场景 | 起点 | 后续对照 |
|---|---|---|
| 4090 / 4090 D，4K | 质量档、硬件 DXR | 固定机位比较 DLAA，再单独测试 2× |
| 12–16 GB，1440p | 质量或平衡 | 先查显存余量，再开帧生成 |
| 支持多帧生成的设备 | 保持基础分辨率不变 | 从 2× 逐级提高并记录实际倍率 |
| 显存紧张或无 DLSS 帧生成 | Series S、1080p、关闭帧生成 | 分别测试超分或支持的 FSR 3 路径 |

预设和画质重载的适用条件见[设置说明](hidden-gfx-settings-research.md)。

## 预热、脚本与 Steam

用相同配置预热并启动。`--used` 只覆盖已有使用记录，`--all` 覆盖全部已知管线；两者互斥。首次启动还没有使用清单时不要把空结果当成预热完成。

```powershell
.\\target\\release\\victory.exe preload --config <profile.toml> --used
.\\target\\release\\victory.exe preload --config <profile.toml> --all
```

无界面启动使用 `launch --config`。在 Steam 中将目标设为同一份程序，把该参数填入启动选项；带空格的路径需要引号。遇到异常先查[故障排查](troubleshooting.md)。

实现位置：[`apps/victory/src/main.rs`](../apps/victory/src/main.rs) · [`crates/victory-core/src/launcher_config.rs`](../crates/victory-core/src/launcher_config.rs)
