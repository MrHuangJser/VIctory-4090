# 图形设置：生效时机与验证结论

[English](en/hidden-gfx-settings-research.md) · [文档目录](README.md)

原计划把实机测试列为待办；2026-12-09 已有分类验证记录。`399b7bcf` 合并的工作覆盖 88 个设置项。这里区分“可以解析”“已经应用”和“画面已核对”。

## 配置如何生效

`victory-game/src/settings.rs` 定义字段、类型、范围和应用时机。启动器负责显示与保存。对照实验先保留默认值，按类别增加覆盖。原始自定义值不能简单地截到预设最大档。

- `Now`：可以通过 F6 热重载的字段，验证数值与画面都变化。
- `Reset`：可能重建目标和资源池。默认延后，`VICTORY_GFX_LIVE_RESET=1` 仅用于已知条件的试验。
- 其他需重启的字段：保存后重新启动，以启动日志校验。

`VICTORY_GFX_SETTINGS` 可显式指定仓库外的设置文件，`VICTORY_GFX_PRESET` 接受 `default`、`performance`、`high`、`ultra`。从 `victory-game/src/settings/runtime.rs` 核对当前选择；不要把计划阶段的快捷键当成最终实现。

## 三个回归案例

1. `volumetrics_raymarch_resolution_unclamped` 打开时曾出现拉伸几何和人物发黑。Ultra 预设将其关闭。
2. `global_illumination_quality=ultra` 曾造成水面异常和短暂黑屏；该轮将其限制在 high。
3. `vrs_enabled` 曾触发三帧植被缺失。宿主有空实现不等于开关对上游渲染无影响。

## 复核方式

先测一项，再恢复默认，最后看组合。F6 的历史对照包含 1,347 个不同帧，另有 800 帧的重置试验，重建时仍可停顿约 2–3 秒。见 [J094](journal/engineering/2026-12-09-launcher.md#j094)。不要与[原生菜单提案](native-graphics-proposal.md)混淆。

[核对原始实验资料](en/hidden-gfx-settings-research.md#evidence)（仅作历史依据，旧指令与预估不代表当前行为）。

实现位置：[`crates/victory-game/src/settings.rs`](../crates/victory-game/src/settings.rs) · [`crates/victory-game/src/settings/runtime.rs`](../crates/victory-game/src/settings/runtime.rs)
