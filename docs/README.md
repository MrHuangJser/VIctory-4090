# VIctory-4090 文档

[English](en/README.md) · [项目首页](../README.md)

首次使用先看[启动器](launcher-guide.md)，运行异常先看[故障排查](troubleshooting.md)，接续工程任务先看[日志目录](journal/README.md)。提交资料前必须阅读[资产政策](asset-policy.md)。

## 配置与排障

| 文档 | 适用场景 |
| --- | --- |
| [启动器：从首次配置到复现实验](launcher-guide.md) | 夜航启动台、画质、修改器、组件、HUD 和无界面启动 |
| [按症状排查](troubleshooting.md) | 按症状找起点，按 PID 查日志 |
| [Windows 内存与显存诊断](windows-memory.md) | 区分提交上限、物理内存和显存压力 |
| [环境变量：按源码查找](env-switches.md) | 分组查询开关及其源码引用 |
| [Linux 与 Proton：实验记录](linux-proton.md) | 仅供交叉构建与兼容层实验 |

## 运行时与画面

| 文档 | 适用场景 |
| --- | --- |
| [架构与数据流](architecture.md) | 原生执行、导入、着色器和显示 |
| [DLSS、FSR 与帧生成](dlss.md) | 区分超分求值和帧生成呈现 |
| [光追路径与加速结构生命周期](fork-ray-tracing.md) | 硬件与软件路径、结构的生命周期 |
| [图形设置：生效时机与验证结论](hidden-gfx-settings-research.md) | 生效时机、预设与已知回归 |
| [分散管线：识别和回退](loose-pipelines.md) | 计算和图形管线的不同回退 |
| [从 Wave64 到 32 通道宿主](wave64-folded.md) | 波宽差异、掩码与辅助像素 |

## 贡献与验证

| 文档 | 适用场景 |
| --- | --- |
| [资产政策：仓库只保存工程资料](asset-policy.md) | 规则一、白名单与仓库外数据 |
| [测试分层与验收](testing-layout.md) | 三层测试、CI 命令和通用验收条件 |
| [外部查证与画面验收](ai-research-guide.md) | 一手资料、检索脱敏和逐帧复核 |
| [超分与帧生成：统一验证手册](upscaler-validation.md) | 合并 SR、FG、生命周期和负例 |
| [着色器正确性与压力回收验证](shader-memory-validation.md) | 着色器语义及压力回收合成测试 |
| [单帧录制与离线回放](replay.md) | 录制一帧并定位绘制差异 |

## 性能分析与计划

| 文档 | 适用场景 |
| --- | --- |
| [CPU 串行间隙：如何做对照](cpu-serial-gap-plan.md) | S1–S5：提交、调度与锁 |
| [GPU 慢帧：定位、回放与验收](gpu-low-frame-replay-plan.md) | G1–G5：GPU 尖峰实验设计 |
| [32 GiB 主机：内存试验设计](memory-optimization-test-plan.md) | M1–M5：内存压力实验设计 |
| [统一内存审计：副本为什么还在](unified-memory-audit.md) | 地址别名、可见性和拷贝成本 |
| [资源释放与 Linux 内存回收](research/resource-retention.md) | 合成缓冲区与 Linux 回收 |
| [大模块拆分：边界与验收](module-decomposition-plan.md) | 模块边界与重构准则 |

## 日志与历史来源

| 文档 | 适用场景 |
| --- | --- |
| [工程日志](journal/README.md) | 按主题续写；最新结论优先 |
| [历史时间线](journal/timeline.md) | 按固定编号追溯拆分前的 113 条记录 |
| [历史调查：显存驻留与纹理准入](journal/stability/2026-11-residency.md) | 独立的 11 月记录 |
| [2026-12-12 · 文档清理与日志迁移](journal/engineering/2026-12-12-docs.md) | 清理决定、保留范围及验证 |
| [跨设备测量：如何读历史数据](findings.md) | 按设备、负载和修订号解释数据 |
| [历史崩溃位置索引](crash-addresses.md) | 历史位置只在相同构建内比较 |
| [提案归档：游戏内图形菜单](native-graphics-proposal.md) | 原型，不是当前功能说明 |
| [上游档案：foxhound](README-foxhound.md) | 基础分支的来源和差异 |
| [上游档案：fxceless](README-fxceless.md) | 另一分支的实现背景与署名 |

简体中文是主稿；点页首的 English 切换同一主题。旧入口：[内存与光追](memory-rt-journal.md)、[驻留调查](bug-journal.md)、[联合验证](vn03e-combined.md)。
