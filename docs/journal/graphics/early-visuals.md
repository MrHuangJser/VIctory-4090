# 室外闪烁、人物画质与启动器

[English](../../en/journal/graphics/early-visuals.md) · [文档目录](../../README.md) · [日志目录](../README.md)

[按原顺序查找](../timeline.md) · [上一册: 原生 1440p 基准与研究方法](../performance/first-baselines.md) · [下一册: CPU 10–12D：上传、提交与回写](../performance/cpu-10-12.md)

以下为当时的判断。日期为 2026 年，记录编号按原顺序固定；同名 Wave 不一定是同一批次。点击“实验原文”可展开对应记录。

<a id="j022"></a>

## J022 · M7 · 跨副本竞态与单侧闪烁

区分预上传与在途写入的三种重叠情况。a69b 一律拒绝预上传反使每帧等待从 1.43 增至 2.65，未采用。

12-04 · [英文版](../../en/journal/graphics/early-visuals.md#j022) · [实验原文](../../en/journal/graphics/early-visuals.md#source-j022)

<a id="j023"></a>

## J023 · M8 · 删除失效实验

按提交核对失效模块、环境开关和引用；该轮净减 16,704 行。静态检查后仍用码头与停车场画面检查回归。

12-04 · [英文版](../../en/journal/graphics/early-visuals.md#j023) · [实验原文](../../en/journal/graphics/early-visuals.md#source-j023)

<a id="j024"></a>

## J024 · M9 · 市区基准和失败试验

固定只读存档后比较冲突分段和回写。64 字节强制对齐放大了小范围 BAR 写入，已撤回；40 FPS 是目标。

12-04 · [英文版](../../en/journal/graphics/early-visuals.md#j024) · [实验原文](../../en/journal/graphics/early-visuals.md#source-j024)

<a id="j025"></a>

## J025 · 启动器 · 从脚本迁到原生窗口

精简着色器并迁移到 Win32 启动器。刷新控件可能同步重入窗口过程，因此不能跨调用持有可变借用。

12-04 · [英文版](../../en/journal/graphics/early-visuals.md#j025) · [实验原文](../../en/journal/graphics/early-visuals.md#source-j025)

<a id="j026"></a>

## J026 · 录制 · 直接采集交换链画面

把 GPU 录制与全片检查连起来，配合跨副本读写修正核对植被闪烁。快速浮点调整只覆盖已核实的情况。

12-05 · [英文版](../../en/journal/graphics/early-visuals.md#j026) · [实验原文](../../en/journal/graphics/early-visuals.md#source-j026)

<a id="j027"></a>

## J027 · 人物 · 发丝和肢体拖影

按画面对照拆分 FMAD 和倒数近似的影响。浮点白名单与 CPU 上传提速分开评估，不能用吞吐改善抵消渲染错误。

12-05 · [英文版](../../en/journal/graphics/early-visuals.md#j027) · [实验原文](../../en/journal/graphics/early-visuals.md#source-j027)

<a id="j028"></a>

## J028 · 码头 · 皮肤异常和纹理到达延迟

分开处理非有限颜色和码头纹理队列积压，另测 SM 6.0 比较路径。加载排空时间与步行帧率分别记录。

12-06 · [英文版](../../en/journal/graphics/early-visuals.md#j028) · [实验原文](../../en/journal/graphics/early-visuals.md#source-j028)
