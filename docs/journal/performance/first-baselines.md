# 原生 1440p 基准与研究方法

[English](../../en/journal/performance/first-baselines.md) · [文档目录](../../README.md) · [日志目录](../README.md)

[按原顺序查找](../timeline.md) · [上一册: 异步崩溃：提交时序与 DRED](../stability/async-dred.md) · [下一册: 室外闪烁、人物画质与启动器](../graphics/early-visuals.md)

以下为当时的判断。日期为 2026 年，记录编号按原顺序固定；同名 Wave 不一定是同一批次。点击“实验原文”可展开对应记录。

<a id="j017"></a>

## J017 · P3 · 下一阶段先查提交线程

当时 GPU 用时约 27.7–30.5 ms，先查串行提交和回写重叠。30–60 FPS 是方向，不是已达到的结果。

12-03 · [英文版](../../en/journal/performance/first-baselines.md#j017) · [实验原文](../../en/journal/performance/first-baselines.md#source-j017)

<a id="j018"></a>

## J018 · 研究规范 · 记录证据来源

把未知 API 行为、反复失败和性能停滞列为查证触发条件。检索只用公开接口和症状，记录规范条款及本地验证。

12-03 · [英文版](../../en/journal/performance/first-baselines.md#j018) · [实验原文](../../en/journal/performance/first-baselines.md#source-j018)

<a id="j019"></a>

## J019 · M6 · 固定 1440p 对照

在同一台双 CCD 主机上固定原生分辨率与 HWRT，分轮比较 0–12A。将首次加载和稳定段分开，继续追踪提交与回写。

12-03 · [英文版](../../en/journal/performance/first-baselines.md#j019) · [实验原文](../../en/journal/performance/first-baselines.md#source-j019)

<a id="j020"></a>

## J020 · 视频验收 · 不漏掉瞬态错误

录制放在仓库外。结束运行后去重、补偿运动、找短时异常；连续帧与日志互证，不能靠稀疏截图宣告通过。

12-03 · [英文版](../../en/journal/performance/first-baselines.md#j020) · [实验原文](../../en/journal/performance/first-baselines.md#source-j020)

<a id="j021"></a>

## J021 · 早期 Wave 1–5A · 内存与画质

先修窗外植被闪烁，再并行处理延迟摘要和视图。A33 组合约 28.46 FPS，需同时看提交峰值与画面。

12-03 · [英文版](../../en/journal/performance/first-baselines.md#j021) · [实验原文](../../en/journal/performance/first-baselines.md#source-j021)
