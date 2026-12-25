# 夜间车灯横纹对照

[English](../../en/journal/graphics/2026-12-15-headlight-comparison.md) · [工程日志](../README.md)

## 2026-12-15-headlight-comparison · R1

[J113](2026-12-12-headlights.md#j113)：路牌横纹改善，非同场对照。git log 与 rg 静审：Victory c4f3e1fb 工作树默认开启 VICTORY_QUAD_HELPER（emit/mod.rs、structure_wide_host）。Vodka 8ae22b0 有 quad_read、quad_live 与 live_quad_sources，不能证明等价地扩展纯算术分支。[非活动源通道](https://learn.microsoft.com/en-us/windows/win32/direct3dhlsl/quadreadlaneat)读取结果未定义。

cargo test --locked -p victory-shader --lib quad_helper：2 项通过。未运行游戏，未改运行代码。先隔离缓存，同车、路牌、灯光和分辨率对照，再考虑开关移植。关闭开关回退，不恢复 C1。cargo xtask policy：无关的 frame_users.rs 告警（2022 位十六进制）。
