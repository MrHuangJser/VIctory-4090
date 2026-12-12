# 高速流送与显存抖动

[English](../../en/journal/memory/2026-12-10-streaming.md) · [文档目录](../../README.md) · [日志目录](../README.md)

[按原顺序查找](../timeline.md) · [上一册: 绘制模块与图形设置合并](../engineering/2026-12-09-launcher.md) · [下一册: 帧节奏、植被与写监视](../performance/2026-12-11-pacing.md)

以下为当时的判断。日期为 2026 年，记录编号按原顺序固定；同名 Wave 不一定是同一批次。点击“实验原文”可展开对应记录。

<a id="j096"></a>

## J096 · 高速驾驶 · 第一轮

修正 R9G9B9E5 非有限值处理，同时追踪高速流送、重新载入和 1% 低帧。录制与帧生成的状态也要写入基线。

12-10 · [英文版](../../en/journal/memory/2026-12-10-streaming.md#j096) · [实验原文](../../en/journal/memory/2026-12-10-streaming.md#source-j096)

<a id="j097"></a>

## J097 · 高速驾驶 · 显存红区

第二轮追查纹理饥饿、显存抖动与 HWRT 约 1 GiB 限制。收紧预算时还要保护正在使用的工作集。

12-10 · [英文版](../../en/journal/memory/2026-12-10-streaming.md#j097) · [实验原文](../../en/journal/memory/2026-12-10-streaming.md#source-j097)

<a id="j098"></a>

## J098 · 回到干净画面逐项二分

以 b5510ecd 为视觉基准，逐项恢复变化。性能更高的构建若改变渲染结果，不可替代干净对照。

12-10 · [英文版](../../en/journal/memory/2026-12-10-streaming.md#j098) · [实验原文](../../en/journal/memory/2026-12-10-streaming.md#source-j098)
