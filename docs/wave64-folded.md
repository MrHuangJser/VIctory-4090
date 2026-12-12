# 从 Wave64 到 32 通道宿主

[English](en/wave64-folded.md) · [文档目录](README.md)

把一次 64 通道的投票拆成两次独立的 32 通道投票，结果通常不同。先确定程序依赖的是单通道、2×2 像素组、整个波还是工作组。

## 计算着色器的折叠

`fold.rs` 让一个宿主通道表示两个控制台通道，分别保留寄存器与活动条件。跨半波的读取、计数和选择需要在两个表示之间组合，不能只取本半波的结果。

若程序只用局部操作，可走直接路径；涉及共享 LDS、循环退出、掩码作为数据或跨通道索引时要检查折叠是否适用。历史上的局部波近似和拒绝翻译不能算作精确实现。

## 先看参与集合，再看结果

早期人物台阶阴影和胡须缺失表明，线程 0 没有工作并不意味着整个分块为空。覆盖空半波、只有高位活动、分支内屏障及首次活动通道。比较折叠前后的像素、寄存器压力和执行时间。

## 像素组不是整波

车灯实验属于像素路径，而不是上面的计算折叠。`VICTORY_QUAD_HELPER` 默认开启；`0` 用于对照。`e8bd57f5` 对选中的纯算术分支用 X/Y 方向的组内读取做归约，排除未统一外层中的候选。指令形状正确不代表某个车灯绘制实际命中。详见 [J113](journal/graphics/2026-12-12-headlights.md#j113)。

## 诊断

使用 `VICTORY_WAVE_WHY=1` 查看本次翻译选择；缓存命中可能不再产生诊断。`VICTORY_WAVE_FOLDED=0` 只作为隔离条件。所有中间结果留在仓库外。

实现位置：[`crates/victory-shader/src/fold.rs`](../crates/victory-shader/src/fold.rs) · [`crates/victory-shader/src/emit/lower/analysis.rs`](../crates/victory-shader/src/emit/lower/analysis.rs)
