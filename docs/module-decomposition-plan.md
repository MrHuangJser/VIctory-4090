# 大模块拆分：边界与验收

[English](en/module-decomposition-plan.md) · [文档目录](README.md)

文件行数只能提示阅读成本。应以所有权、同步边界和能独立验证的职责划分模块。旧计划中 2026-12-09 的文件规模是当时快照，不是当前清单。

## 分阶段推进

1. `host.rs`：把提交与在途工作、呈现、录制和缓冲放入已有子模块。设备与队列所有权应保留唯一来源。
2. `shadow.rs`、`watch.rs` 与描述符：区分 CPU 副本、脏页、回写与宿主视图翻译。不要复制全局注册表。
3. `hwrt.rs`、`draw.rs`、`list.rs`：按资源生命周期和命令录制职责拆分，保留公开入口与调用约定。
4. `victory-shader/src/emit/`：区分分析、指令生成与容器输出。源文件移动可能影响翻译指纹，不能用热缓存差异推断运行时收益。

## 审查清单

每次只搬一个职责。检查锁顺序、可见性、条件编译、外部测试路径和安全说明。不要把重构与策略变化放在同一条证据里。已完成的拆分见[模块日志](journal/engineering/2026-12-09-modules.md)和[绘制日志](journal/engineering/2026-12-09-launcher.md)。

[核对原始实验资料](en/module-decomposition-plan.md#evidence)（仅作历史依据，旧指令与预估不代表当前行为）。
