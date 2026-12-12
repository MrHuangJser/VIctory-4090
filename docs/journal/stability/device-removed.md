# 换区崩溃：加速结构与描述符

[English](../../en/journal/stability/device-removed.md) · [文档目录](../../README.md) · [日志目录](../README.md)

[按原顺序查找](../timeline.md) · [上一册: 里程碑 1–5：资源复用、视图和提交](early-hwrt.md) · [下一册: 异步崩溃：提交时序与 DRED](async-dred.md)

以下为当时的判断。日期为 2026 年，记录编号按原顺序固定；同名 Wave 不一定是同一批次。点击“实验原文”可展开对应记录。

<a id="j006"></a>

## J006 · M5.1 · 换区时设备移除

155308 和 163323 在切换区域时先卡顿再报 0x887A0005。修正 HWRT 缓存复用；两种端口设置都出现故障，不能归咎于单个开关。

M5.1 · [英文版](../../en/journal/stability/device-removed.md#j006) · [实验原文](../../en/journal/stability/device-removed.md#source-j006)

<a id="j007"></a>

## J007 · M5.2 · DRED 与引用生命周期

视图缓存命中率达到 99.7% 后仍能复现崩溃。沿 DRED 线索核对 TLAS 对 BLAS 的持有时间，区分缓存收益与稳定性。

M5.2 · [英文版](../../en/journal/stability/device-removed.md#j007) · [实验原文](../../en/journal/stability/device-removed.md#source-j007)

<a id="j008"></a>

## J008 · M5.3 · 修正 RayQuery 翻译

纠正 DXIL 操作码映射并保护尚无已提交命中的读取。010236 驾驶记录持续 8 分 19 秒，未报崩溃或管线失败；后续换区故障另案追踪。

M5.3 · [英文版](../../en/journal/stability/device-removed.md#j008) · [实验原文](../../en/journal/stability/device-removed.md#source-j008)

<a id="j009"></a>

## J009 · M5.4 · 驻留与队列顺序

检查光线参数有效性、默认缓冲区驻留时序和初始化队列。资源已分配不代表页表已就绪，发布映射前要等待驻留。

M5.4 · [英文版](../../en/journal/stability/device-removed.md#j009) · [实验原文](../../en/journal/stability/device-removed.md#source-j009)

<a id="j010"></a>

## J010 · M5.5 · 定位到描述符类型

从故障列表 L701109 追到无绑定 CBV 与空槽的类型冲突。用 VIEW_CONSTANT 显式标记槽位，再用合成测试检查硬件与 WARP 路径。

M5.5 · [英文版](../../en/journal/stability/device-removed.md#j010) · [实验原文](../../en/journal/stability/device-removed.md#source-j010)
