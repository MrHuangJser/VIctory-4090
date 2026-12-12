# 异步崩溃：提交时序与 DRED

[English](../../en/journal/stability/async-dred.md) · [文档目录](../../README.md) · [日志目录](../README.md)

[按原顺序查找](../timeline.md) · [上一册: 换区崩溃：加速结构与描述符](device-removed.md) · [下一册: 原生 1440p 基准与研究方法](../performance/first-baselines.md)

以下为当时的判断。日期为 2026 年，记录编号按原顺序固定；同名 Wave 不一定是同一批次。点击“实验原文”可展开对应记录。

<a id="j011"></a>

## J011 · M5.6 · 延迟槽与空视图

对照 213538 与 214900，修正 SLOT_STRIDES 发布顺序及有类型空 SRV 的替代视图。逐列表同步的低帧率仅反映诊断成本。

M5.6 · [英文版](../../en/journal/stability/async-dred.md#j011) · [实验原文](../../en/journal/stability/async-dred.md#source-j011)

<a id="j012"></a>

## J012 · M5.7 · 异步故障的报告延迟

六次故障中，Signal 失败的提交未必是最先出错的提交。将 WBI 记录前移并保留相邻提交，不再只看最后一条。

M5.7 · [英文版](../../en/journal/stability/async-dred.md#j012) · [实验原文](../../en/journal/stability/async-dred.md#source-j012)

<a id="j013"></a>

## J013 · M5.8 · 检查两次提交之间的空档

233049 把故障窗口缩小到直接队列空闲期。加入跨线程 STAGE_RING，区分 CPU 侧准备、异步工作和实际执行。

M5.8 · [英文版](../../en/journal/stability/async-dred.md#j013) · [实验原文](../../en/journal/stability/async-dred.md#source-j013)

<a id="j014"></a>

## J014 · M5.9 · 跨线程时间线

000826 的标记把约 4.42 ms 等待定位到 card_sync。给默认缓冲补充标签，让 DRED 地址能回到资源生命周期。

M5.9 · [英文版](../../en/journal/stability/async-dred.md#j014) · [实验原文](../../en/journal/stability/async-dred.md#source-j014)

<a id="j015"></a>

## J015 · M5.10 · 隔离探针成本

diag 继承发布优化。先区分 WBI 强制同步、调试层和日志刷新的成本，再评估拷贝队列抢占假说。

12-03 · [英文版](../../en/journal/stability/async-dred.md#j015) · [实验原文](../../en/journal/stability/async-dred.md#source-j015)

<a id="j016"></a>

## J016 · M5.11 · 分批引入稳定性与光追优化

先处理拷贝队列和资源生命周期，再改 HWRT 构建。增强屏障与旧屏障回退分别验证，避免只覆盖默认路径。

12-03 · [英文版](../../en/journal/stability/async-dred.md#j016) · [实验原文](../../en/journal/stability/async-dred.md#source-j016)
