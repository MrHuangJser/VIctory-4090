# 32 GiB 水位、CPU 和着色器开销

[English](../../en/journal/memory/2026-12-09-watermarks.md) · [文档目录](../../README.md) · [日志目录](../README.md)

[按原顺序查找](../timeline.md) · [上一册: 关闭列表、界面、回读与页保护](../stability/2026-12-08-runtime.md) · [下一册: 屏障、传送、映射锁和 GPU 空档](../performance/2026-12-09-transfer.md)

以下为当时的判断。日期为 2026 年，记录编号按原顺序固定；同名 Wave 不一定是同一批次。点击“实验原文”可展开对应记录。

<a id="j074"></a>

## J074 · Wave 4C-1 · 布尔表达式

把 BoolExpr 压成共享有向无环图，在已知条件下消除冗余，避免表达式重复展开拖慢翻译。

12-09 · [英文版](../../en/journal/memory/2026-12-09-watermarks.md#j074) · [实验原文](../../en/journal/memory/2026-12-09-watermarks.md#source-j074)

<a id="j075"></a>

## J075 · CPU Cut 1 · 批量改页保护

在锁外批量执行 VirtualProtect，缩短持锁周期。先用合成负载筛查，再核对实机等待。

12-09 · [英文版](../../en/journal/memory/2026-12-09-watermarks.md#j075) · [实验原文](../../en/journal/memory/2026-12-09-watermarks.md#source-j075)

<a id="j076"></a>

## J076 · CPU Cut 2 · 合并和窃取小任务

按权重合并小型直接列表，让 ReadyPool 优先处理队首重任务。检查合并是否让后续工作过早排队。

12-09 · [英文版](../../en/journal/memory/2026-12-09-watermarks.md#j076) · [实验原文](../../en/journal/memory/2026-12-09-watermarks.md#source-j076)

<a id="j077"></a>

## J077 · M1–M5 · 32 GiB 内存边界

分离文件后备竞争、稀疏快照、命令分配器回收与压力水位。按进程提交和实际内存共同判断，而非只盯一个峰值。

12-09 · [英文版](../../en/journal/memory/2026-12-09-watermarks.md#j077) · [实验原文](../../en/journal/memory/2026-12-09-watermarks.md#source-j077)

<a id="j078"></a>

## J078 · Wave 4C-2 · 校准内存水位

联合检查着色器改动、M5 水位和 9 GiB BAR 池上限。opt54 记录 34.24 FPS、P95 47.10 ms，不能拆成单项收益。

12-09 · [英文版](../../en/journal/memory/2026-12-09-watermarks.md#j078) · [实验原文](../../en/journal/memory/2026-12-09-watermarks.md#source-j078)
