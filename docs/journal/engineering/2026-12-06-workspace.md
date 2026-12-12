# CPU 13、编译缓存与测试布局

[English](../../en/journal/engineering/2026-12-06-workspace.md) · [文档目录](../../README.md) · [日志目录](../README.md)

[按原顺序查找](../timeline.md) · [上一册: CPU 12E–12H：调度与缓存](../performance/cpu-12-13.md) · [下一册: 室内闪光、光追状态与地板回归](../graphics/2026-12-06-interiors.md)

以下为当时的判断。日期为 2026 年，记录编号按原顺序固定；同名 Wave 不一定是同一批次。点击“实验原文”可展开对应记录。

<a id="j041"></a>

## J041 · GPU-6B · 循环边界与同步范围

仅在可证明边界时删除循环计数和 LDS 限幅。单独检查 HWRT 计算阶段的屏障范围，保留被排除的方案。

12-06 · [英文版](../../en/journal/engineering/2026-12-06-workspace.md#j041) · [实验原文](../../en/journal/engineering/2026-12-06-workspace.md#source-j041)

<a id="j042"></a>

## J042 · CPU-13A · 跨列表复用根视图

SharedRootSrvs、64 字节 ListView 和持久 cbv_made 减少重复构造。跨列表复用以描述符仍有效为前提。

12-06 · [英文版](../../en/journal/engineering/2026-12-06-workspace.md#j042) · [实验原文](../../en/journal/engineering/2026-12-06-workspace.md#source-j042)

<a id="j043"></a>

## J043 · CPU-13B · 隔离调度与合并别名

隔离双 CCD 上的任务优先级并合并跨条带别名。对照测试需要保持核心拓扑和线程策略一致。

12-06 · [英文版](../../en/journal/engineering/2026-12-06-workspace.md#j043) · [实验原文](../../en/journal/engineering/2026-12-06-workspace.md#source-j043)

<a id="j044"></a>

## J044 · GPU-6C · 撤回试验，修正帧生成

撤回 GPU-6C，将启动器实际传递的倍率与用户选择对齐。2× 的硬件验证只针对帧生成修正。

12-06 · [英文版](../../en/journal/engineering/2026-12-06-workspace.md#j044) · [实验原文](../../en/journal/engineering/2026-12-06-workspace.md#source-j044)

<a id="j045"></a>

## J045 · 测试迁出生产目录

将约 79,524 行内联测试迁到外部目录，并排除测试路径对构建指纹的影响。测试改动不应触发着色器重译。

12-06 · [英文版](../../en/journal/engineering/2026-12-06-workspace.md#j045) · [实验原文](../../en/journal/engineering/2026-12-06-workspace.md#source-j045)

<a id="j046"></a>

## J046 · 环境开关和缓存键

把生产默认值移回实现。影响 DXIL 的参数按解析后的语义进入缓存键，区分真正的变更和重复指定默认值。

12-06 · [英文版](../../en/journal/engineering/2026-12-06-workspace.md#j046) · [实验原文](../../en/journal/engineering/2026-12-06-workspace.md#source-j046)

<a id="j047"></a>

## J047 · 补齐采样掩码管线预热

同步 known.rs、pipeline.rs 与 warm.rs 对掩码变体的识别，避免主变体已热而首次掩码绘制仍需编译。

12-06 · [英文版](../../en/journal/engineering/2026-12-06-workspace.md#j047) · [实验原文](../../en/journal/engineering/2026-12-06-workspace.md#source-j047)

<a id="j048"></a>

## J048 · 三层测试规范

统一白盒单测、公开接口集成测试和需专用环境的实验。迁移后由 xtask 检查目录边界。

12-06 · [英文版](../../en/journal/engineering/2026-12-06-workspace.md#j048) · [实验原文](../../en/journal/engineering/2026-12-06-workspace.md#source-j048)
