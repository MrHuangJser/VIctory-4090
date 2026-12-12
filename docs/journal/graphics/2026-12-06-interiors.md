# 室内闪光、光追状态与地板回归

[English](../../en/journal/graphics/2026-12-06-interiors.md) · [文档目录](../../README.md) · [日志目录](../README.md)

[按原顺序查找](../timeline.md) · [上一册: CPU 13、编译缓存与测试布局](../engineering/2026-12-06-workspace.md) · [下一册: 道路负载与双 CCD 调度](../performance/2026-12-07-road.md)

以下为当时的判断。日期为 2026 年，记录编号按原顺序固定；同名 Wave 不一定是同一批次。点击“实验原文”可展开对应记录。

<a id="j049"></a>

## J049 · 室内闪光 · 建立复现路径

用多速环视、步行和输入回放定位短时闪光。a163a 提示需要区分硬件光追是否实际可用，而非只看配置。

12-06 · [英文版](../../en/journal/graphics/2026-12-06-interiors.md#j049) · [实验原文](../../en/journal/graphics/2026-12-06-interiors.md#source-j049)

<a id="j050"></a>

## J050 · 室内照明 · 传播实际光追状态

将 hwrt::active() 接入环境光、天空未命中和镜面路径，避免已启用光追时还使用错误的替代光照。

12-06 · [英文版](../../en/journal/graphics/2026-12-06-interiors.md#j050) · [实验原文](../../en/journal/graphics/2026-12-06-interiors.md#source-j050)

<a id="j051"></a>

## J051 · BLAS · 子分配场

在 a165a 和 a165b 比较 16 MiB 场内子分配。除了活动结构大小，还要统计可复用空间和空洞。

12-06 · [英文版](../../en/journal/graphics/2026-12-06-interiors.md#j051) · [实验原文](../../en/journal/graphics/2026-12-06-interiors.md#source-j051)

<a id="j052"></a>

## J052 · F3 性能面板

加入运行时显示开关。关闭面板和停止采样不是一回事，比较时记录可见状态。

12-06 · [英文版](../../en/journal/graphics/2026-12-06-interiors.md#j052) · [实验原文](../../en/journal/graphics/2026-12-06-interiors.md#source-j052)

<a id="j053"></a>

## J053 · 刷新条带初次拆分

将巨大的 refresh_front 范围拆成 4 MiB 工作块，比较 a167a 与 a167b 的尾部等待。后续参数见 J071。

12-06 · [英文版](../../en/journal/graphics/2026-12-06-interiors.md#j053) · [实验原文](../../en/journal/graphics/2026-12-06-interiors.md#source-j053)

<a id="j054"></a>

## J054 · 地板闪光 · 二分定位

b01–b124 检查只持续 1–7 帧的室内亮闪。离线审核 CARD_BUFFERS，区分数据错误与单纯曝光变化。

12-07 · [英文版](../../en/journal/graphics/2026-12-06-interiors.md#j054) · [实验原文](../../en/journal/graphics/2026-12-06-interiors.md#source-j054)

<a id="j055"></a>

## J055 · 地板闪光 · 资源继承

b125–b138 将问题收敛到 code_join、carried 和同步次序。复核复用资源时哪些字节应继承、哪些必须刷新。

12-07 · [英文版](../../en/journal/graphics/2026-12-06-interiors.md#j055) · [实验原文](../../en/journal/graphics/2026-12-06-interiors.md#source-j055)
