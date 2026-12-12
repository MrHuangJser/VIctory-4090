# 光追路径与加速结构生命周期

[English](en/fork-ray-tracing.md) · [文档目录](README.md)

先确认使用的是硬件 DXR、软件 BVH，还是无光追时的环境光估算。三条路径的亮度与开销不可直接当作同一算法的性能数据。

## 硬件路径

`VICTORY_HW_RT=1` 请求硬件路径。`hwrt.rs` 在支持 DXR 1.1 的设备上构建宿主 BLAS/TLAS，把实例引用重映射到实际结构。着色器翻译器将可识别的追踪流程提升为 RayQuery。该选择影响缓存键，需要在进程启动前确定。

TLAS 可能仍在引用已经排队替换的 BLAS。按提交顺序发布，栅栏完成前保留旧分配和被引用资源。压缩、原地更新及回收各自需要检查引用关系；已分配不等于已驻留。

## 软件与估算路径

`VICTORY_BVH_BUILDER=1` 使用另一条构建路线，不应与硬件构建器并开。没有有效追踪时，环境光估算只能近似间接光，不能代替遮挡、反射或实际命中信息。

## 问题定位

对齐初始化、加速结构统计、重映射缺失和显存压力。比较相邻窗口而不是单次累计值。`remap_missed` 没增长不能证明光照算法正确；看到阴影异常也不能假定该光源使用 DXR。先确认出错的绘制或计算阶段。

见[换区故障](journal/stability/device-removed.md)、[显存压力](journal/memory/2026-12-11-pressure.md)和[车灯复查](journal/graphics/2026-12-12-headlights.md)。

实现位置：[`crates/victory-gpu/src/hwrt.rs`](../crates/victory-gpu/src/hwrt.rs) · [`crates/victory-shader/src/emit/rayquery.rs`](../crates/victory-shader/src/emit/rayquery.rs)
