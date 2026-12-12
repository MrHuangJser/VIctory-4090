# 启动器：从首次配置到复现实验

[English](en/launcher-guide.md) · [文档目录](README.md)

先确认运行的是哪一份 `victory.exe`。同名程序可以来自不同构建；记录文件时间、版本和所用配置，不要只凭窗口标题判断。这里的四张图只展示开源启动器，路径均为示例。

## 第一次启动

在 Windows 上直接启动程序，或从仓库根目录执行下列第一条命令。先选界面语言，再指定程序、数据和缓存目录。保存配置，先确认基础画面，再逐一增加超分、光追和帧生成。

```powershell
.\\target\\release\\victory.exe gui
.\\target\\release\\victory.exe gui --config <profile.toml>
.\\target\\release\\victory.exe launch --config <profile.toml>
```

用仓库外的实际配置文件替换占位符。默认使用 `VICTORY_HOME` 下的 `victory-launcher.toml`。多份配置可以共用程序，做对照时请标记哪份是基线。

## 1 · 路径、主机和输入

![路径和设备](../examples/launcher-tab1-zh.png)

程序、存档、缓存和工作目录分别指定，全部放在仓库外。显存有限时先试 Series S，再比较 Series X。切换窗口和全屏时观察焦点；鼠标捕获与控制器映射是独立设置。`victory.exe pads --seconds 15` 可以检查实际输入。

清理着色器缓存前核对目标目录。`clear-shaders` 针对生成的着色器和管线，不需要删除存档。缺少组件时使用下载按钮或 `get-d3d12`、`get-dlss`、`get-fsr` 对应命令。

## 2 · 分辨率、超分和光追

![画面设置](../examples/launcher-tab2-zh.png)

输出分辨率决定显示尺寸，内部渲染尺寸决定主要负载。例如 4K 输出的质量档可能从 2560×1440 重建；以日志中的实际尺寸为准。DLAA 和原生渲染并不是同一条处理路径。

先看基础 FPS，再看实际显示倍率。按硬件支持选择 DLSS 或 FSR 3 帧生成；不要同时强制两个后端。硬件 DXR 与软件 BVH 是互斥路线。详见[超分与帧生成](dlss.md)和[光追路径](fork-ray-tracing.md)。

## 3 · 性能面板

![HUD 预览](../examples/launcher-tab3-zh.png)

选择位置、缩放、逻辑或物理核心视图及需要的模块。预览用于检查遮挡；运行时用 F3 切换。诊断时至少显示帧时间、功能状态、分辨率和内存，区分显存预算、共享内存与系统提交。

## 4 · 高级设置和覆盖

![高级选项](../examples/launcher-tab4-zh.png)

优先使用内置配置；仅在验证明确假设时加入单个 `VICTORY_*` 覆盖。比较启动器预览与日志首行，记录实际生效的值。多数开关首次读取后缓存，需要重启。参阅[环境开关](env-switches.md)。

## 如何选起始配置

以下是对照起点，不代表保底帧率或所有硬件都支持该倍率。先核对运行库、输出与日志，再提高负载。

| 场景 | 起点 | 后续对照 |
|---|---|---|
| 4090 / 4090 D，4K | 质量档、硬件 DXR | 固定机位比较 DLAA，再单独测试 2× |
| 12–16 GB，1440p | 质量或平衡 | 先查显存余量，再开帧生成 |
| 支持多帧生成的设备 | 保持基础分辨率不变 | 从 2× 逐级提高并记录实际倍率 |
| 显存紧张或无 DLSS 帧生成 | Series S、1080p、关闭帧生成 | 分别测试超分或支持的 FSR 3 路径 |

图形质量选项与四张旧版界面图的覆盖范围不同。预设和 F6 重载的适用条件见[设置说明](hidden-gfx-settings-research.md)。

## 预热、脚本与 Steam

用相同配置预热并启动。`--used` 只覆盖已有使用记录，`--all` 覆盖全部已知管线；两者互斥。首次启动还没有使用清单时不要把空结果当成预热完成。

```powershell
.\\target\\release\\victory.exe preload --config <profile.toml> --used
.\\target\\release\\victory.exe preload --config <profile.toml> --all
```

无界面启动使用 `launch --config`。在 Steam 中将目标设为同一份程序，把该参数填入启动选项；带空格的路径需要引号。遇到异常先查[故障排查](troubleshooting.md)。

实现位置：[`apps/victory/src/main.rs`](../apps/victory/src/main.rs) · [`crates/victory-core/src/launcher_config.rs`](../crates/victory-core/src/launcher_config.rs)
