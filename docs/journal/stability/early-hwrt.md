# 里程碑 1–5：资源复用、视图和提交

[English](../../en/journal/stability/early-hwrt.md) · [文档目录](../../README.md) · [日志目录](../README.md)

[按原顺序查找](../timeline.md) · [下一册: 换区崩溃：加速结构与描述符](device-removed.md)

以下为当时的判断。日期为 2026 年，记录编号按原顺序固定；同名 Wave 不一定是同一批次。点击“实验原文”可展开对应记录。

首批测量使用 RTX 4090 D、4K 输出、DLSS 性能档（内部 1080p）、硬件 DXR 和文件后备页。最初用 `scripts/compare-perf.ps1` 跳过冷启动前 60 秒；以各条目的实际配置为准。

<a id="j001"></a>

## J001 · M1 · 复用加速结构前先等栅栏

旧 TLAS 仍在引用时覆盖 BLAS，会触发页故障。改为按提交顺序发布映射、用独占租约约束复用；该轮活动结构占 461–513 MiB，待释放结构占 3–29 MiB。

M1 · [英文版](../../en/journal/stability/early-hwrt.md#j001) · [实验原文](../../en/journal/stability/early-hwrt.md#source-j001)

<a id="j002"></a>

## J002 · M2 · 拆分视图缓存锁

先拆开提交、回写与 GPU 时间，再对视图缓存分片。两个记录窗口的帧时间中位数从 97.4 降至 47.6 ms，不能把整段收益只算给一把锁。

M2 · [英文版](../../en/journal/stability/early-hwrt.md#j002) · [实验原文](../../en/journal/stability/early-hwrt.md#source-j002)

<a id="j003"></a>

## J003 · M3 · P1 的平均值和长尾

提交略快，P95 却从 68.9 升至 99.9 ms。撤回过多回写线程和当时的默认分离提交，另查衣物上的多边形阴影。

M3 · [英文版](../../en/journal/stability/early-hwrt.md#j003) · [实验原文](../../en/journal/stability/early-hwrt.md#source-j003)

<a id="j004"></a>

## J004 · M4 · 常量端口试验

GPU 与着色器端开关默认值不一致，稀疏文件后备也影响分散写入。修正试验条件后仍未把 VICTORY_PORT_CONSTANTS 设为默认。

M4 · [英文版](../../en/journal/stability/early-hwrt.md#j004) · [实验原文](../../en/journal/stability/early-hwrt.md#source-j004)

<a id="j005"></a>

## J005 · M5 · 显存优先模式的提交开销

合并 GPU 操作、扩大虚拟视图缓存，Shadow::take 按 1 MiB 批读。稳定段约 19.8 FPS，但换区低至 2.6–3.5 FPS，必须分开统计。

M5 · [英文版](../../en/journal/stability/early-hwrt.md#j005) · [实验原文](../../en/journal/stability/early-hwrt.md#source-j005)
