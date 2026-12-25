# 工程日志

[English](../en/journal/README.md) · [文档目录](../README.md) · [项目首页](../../README.md)

先按症状找分册。需要复原一次调查的先后顺序时，查 [历史时间线](timeline.md)。旧日志 113 条均有固定编号，正文用中文重写，原始记录收在英文对应条目的折叠区。

## 从这里继续

- **R0–R3 跨仓吸收重构（原生 1440p HWRT 突破 40 FPS 与双跑实测收口）**：[2026-12-25 R0–R3 重构实测与审校记录](performance/2026-12-25-vodka-refactor-r0-r3.md)（原生 Enhanced Texture Barriers、独立 `COMPUTE` 队列 GPU 反平铺、`VSH5` 单次缓存升级、`hoist_vertex_stores` 保留与跨 `BarrierX` 合批；`cce3d998` Run 1 `40.36 FPS` / Run 2 `36.20 FPS`（双跑均值 `38.28 FPS`）、合计 `12,204` 唯一帧仅 Run 2 残余 `2` 处低频 1 帧树冠剔除，0 躯干/路面/纹理破损）。
- [镜面 TAA 权重](graphics/2026-12-16-mirror-taa.md)：R14 空权重保护，R15 合并 0.7.6 和 PSO 预热，R16 推送 fork、构建与原位更新。[R17 加载期线程实测](performance/2026-12-16-vodka-pso.md)。
- [镜中人物暗部](graphics/2026-12-16-mirror-dark.md)：R1–R11 包括分阶段采集与当前帧直通对照。
- [Vodka 对照与迁移取舍](engineering/2026-12-15-vodka-review.md)：下一步对照首启。
- [夜航启动器 · 0.0.7 公开版](engineering/2026-12-14-night-drive-native.md#night-drive-007)：单程序发布、首次准备、版本校验和回退；同册保留 N1、N2 的实现记录。
- [侧栏启动台 R3](engineering/2026-12-14-launcher-design.md#launcher-mfg-r3)：评审 MFG 下载、校验和加载状态；同册保留 R2 的 88 项高级画质与倍率。
- [GPU 单测进程整数除零](stability/2026-12-14-gpu-ci-divide.md)：WARP 执行空 TLAS 时崩溃。硬件光追入口按实际适配器判定，软件与硬件分开验收。
- **原生 1440p（HWRT 开、无超分/插帧）多轮性能优化与清退审计（Waves 1–16）**：[2026-12-14 原生 1440p 性能优化与清退记录](performance/2026-12-14-native-2k-40fps-optimization.md)（保留 Waves 1–15 + `W16-1` 实测有效优化与 `W7` 着色器优化，清退 4 项死 opt-in 及存在 1 帧脏读风险的 `W16-2`/`W16-3`）。
- [PR #2 合并核对](memory/2026-12-14-pr2-wc-merge.md) · [释放保留区与复用写合并内存](memory/2026-12-13-wc-release.md)。后续核对流送开销和读回。
- **HWRT `RayQuery` 负 `TMin` 与次正规数区间排序**：[2026-12-13 纯整数 `emit_sanitize_ray_desc` 加固](graphics/2026-12-13-rayquery-negative-tmin-subnormal-order.md)（0 `fcmp` / 0 `FMax`、`-0.0` 规范化与次正规数位序比较，通过 `dxil.dll`、硬件 GPU + WARP 50 组 binary32 矩阵及 `VICTORY_FAST_FLOAT` 对照验证）。
- **逐着色器核查**：[合流缺值反例与离线三组对照](graphics/2026-12-13-shader-audit.md)。下一步记录实际采用的回退路径。
- **地形 VT 辅助通道塌陷**：[2026-12-13 `quad_active_mask` 修复](graphics/2026-12-13-terrain-vt-helper-lane-quad-mask.md)（12/12 地形 VT 块 `0` `waveActiveBallot`，远景伪造 `mip 0` `63 -> 0`，全速无损双轮热缓存零塌陷、净提速）。
- **岸边混合水线道具闪烁**：[2026-12-13 岸边混合水线透明批次二值闪烁排查与 `replay/play.rs` 可转型纹理修复](graphics/2026-12-13-slot1-shoreline-bottle-flicker.md)（实锤为原生 CPU 工作线程混合水线分桶竞态，非 `victory` 缺陷；已修复离线回放 `CreateCommittedResource3`）。
- **草地地形 VT 闪烁**：[2026-12-13 bindless UAV 增强屏障、RDNA2 `d16` 整数图像与 HWRT 屏障修复](graphics/2026-12-13-terrain-vt-barrier-flicker.md)（双轮无损 4,200 帧零闪烁签收，零 FPS 回归）。
- [夜间车灯横纹对照](graphics/2026-12-15-headlight-comparison.md) ：下一步同场验证。
- **车灯条纹**：[J113 最近证据](graphics/2026-12-12-headlights.md#j113)。C1 已移除；C2 对路牌场景有改善，后续四像素归约尚无同场开关对照。
- **长时间冻结**：[2026-12-13 撕裂回读直队抢救与字节粒度合并加固](stability/2026-12-13-relay-torn-fetch-and-merge-hardening.md) · [2026-12-13 `texback::TICKETS` ↔ `xmem::PHYSICAL` 静默死锁修复与 `hang_watch` 看门狗](stability/2026-12-13-texback-physical-deadlock-and-hang-watch.md)（另见 [J112 锁顺序、驻留与看门狗](stability/2026-12-12-freeze.md#j112)）。
- **长玩 `Close()` 0x80070057**：[2026-12-13 跨格式 `CopyTextureRegion` 与 `placed_twins` 中转防护](stability/2026-12-13-close-copy-invalidarg.md)。
- **文档维护**：[本次清理、迁移和验证](engineering/2026-12-12-docs.md)；[新增记录规则](../../AGENTS.md#journal-rules)。

## 稳定性与故障

- [12-14 · GPU 单测进程整数除零与 WARP 对照](stability/2026-12-14-gpu-ci-divide.md)
- [2026-11 · 早期显存驻留调查](stability/2026-11-residency.md)
- [J001–J005 · 里程碑 1–5：资源复用、视图和提交](stability/early-hwrt.md)
- [J006–J010 · 换区崩溃：加速结构与描述符](stability/device-removed.md)
- [J011–J016 · 异步崩溃：提交时序与 DRED](stability/async-dred.md)
- [J068–J073 · 关闭列表、界面、回读与页保护](stability/2026-12-08-runtime.md)
- [J110–J112 · 长时间冻结、显存与 D16 误判](stability/2026-12-12-freeze.md)
- [12-13 · 长玩 `Close()` 0x80070057：跨格式 `CopyTextureRegion` 与 `placed_twins` 中转防护](stability/2026-12-13-close-copy-invalidarg.md)
- [12-13 · `texback::TICKETS` ↔ `xmem::PHYSICAL` 静默死锁修复、`victory-send` 预录制自锁防护与 `hang_watch` 看门狗](stability/2026-12-13-texback-physical-deadlock-and-hang-watch.md)
- [12-13 · 异步拷贝撕裂回读直队抢救、`victory_safe_merge` 字节粒度部分字合并与 `beside`/重映射防写穿加固](stability/2026-12-13-relay-torn-fetch-and-merge-hardening.md)
- [12-14 · 独立审计六项加固（Seqlock 重映射裁剪、`wait_fence_checked`、`mid_cross` 写源特化屏障与 HWRT 精确代际校验）](stability/2026-12-14-codex-six-fixes-hardening.md)

## 画面与着色器

- [12-16 · 镜面 TAA：暗部截断与常量绑定](graphics/2026-12-16-mirror-taa.md)
- [12-16 · 镜中人物暗部：两条渲染路径对照](graphics/2026-12-16-mirror-dark.md)
- [12-13 · HWRT `RayQuery` 负 `TMin` 钳制与纯整数次正规数区间排序加固](graphics/2026-12-13-rayquery-negative-tmin-subnormal-order.md)
- [12-13 · 地形虚拟纹理（VT）边缘辅助通道 `quad_active_mask` 修复](graphics/2026-12-13-terrain-vt-helper-lane-quad-mask.md)
- [12-13 · `GPU_RESIDENT_MAP` 归属隔离与首次刷新保护、`mid_cross` 拷贝屏障与 HWRT 静态压缩抖动消除](graphics/2026-12-13-resident-map-cross-splice-and-hwrt-churn.md)
- [12-13 · 岸边混合水线透明道具批次二值闪烁排查与 `replay/play.rs` 可转型纹理修复](graphics/2026-12-13-slot1-shoreline-bottle-flicker.md)
- [12-13 · 草地地形 VT 瓦片模糊↔清晰闪烁：bindless UAV 增强屏障与 DLSS 裁面修复](graphics/2026-12-13-terrain-vt-barrier-flicker.md)
- [12-13 · 逐着色器核查：默认翻译会漏报合流缺值](graphics/2026-12-13-shader-audit.md)
- [12-12 · 日照投影与人物闪黑（已修正缓冲归属，画面关联未证实）](graphics/2026-12-12-daylight-flicker.md)
- [J022–J028 · 室外闪烁、人物画质与启动器](graphics/early-visuals.md)
- [J049–J055 · 室内闪光、光追状态与地板回归](graphics/2026-12-06-interiors.md)
- [J113 · 车灯条纹：C1 撤回与 C2 证据](graphics/2026-12-12-headlights.md)

## 内存与显存

- 2026-12-14 · [PR #2：保留写合并内存加固，核对合并历史](memory/2026-12-14-pr2-wc-merge.md)
- 2026-12-13 · [释放保留区与复用写合并内存](memory/2026-12-13-wc-release.md)

- [J063–J067 · 长时间内存增长、分级控制与撤回](memory/2026-12-07-commit.md)
- [J074–J078 · 32 GiB 水位、CPU 和着色器开销](memory/2026-12-09-watermarks.md)
- [J096–J098 · 高速流送与显存抖动](memory/2026-12-10-streaming.md)
- [J105–J109 · 低显存、驻留与长时间回归](memory/2026-12-11-pressure.md)

## 性能与调度

- [J017–J021 · 原生 1440p 基准与研究方法](performance/first-baselines.md)
- [J029–J034 · CPU 10–12D：上传、提交与回写](performance/cpu-10-12.md)
- [2026-12-16 · VODKA 管线回放](performance/2026-12-16-vodka-pso.md)
- [J035–J040 · CPU 12E–12H：调度与缓存](performance/cpu-12-13.md)
- [J056–J062 · 道路负载与双 CCD 调度](performance/2026-12-07-road.md)
- [J079–J084 · 屏障、传送、映射锁和 GPU 空档](performance/2026-12-09-transfer.md)
- [J099–J104 · 帧节奏、植被与写监视](performance/2026-12-11-pacing.md)
- [12-14 · 原生 1440p（HWRT 开、无超分/插帧）多轮性能优化与清退审计（Waves 1–16）](performance/2026-12-14-native-2k-40fps-optimization.md)
- [12-25 · R0–R3 跨仓吸收重构（原生 Enhanced Texture Barriers、GPU 反平铺、单次着色器缓存升级与零闪烁收口）](performance/2026-12-25-vodka-refactor-r0-r3.md)

## 工程与工具

- [J041–J048 · CPU 13、编译缓存与测试布局](engineering/2026-12-06-workspace.md)
- [J085–J090 · 模块拆分、录制与管线库](engineering/2026-12-09-modules.md)
- [J091–J095 · 绘制模块与图形设置合并](engineering/2026-12-09-launcher.md)
- [12-13 · 原生 GUI 通用外部脚本运行时开关](engineering/2026-12-13-script-runtime-gui.md)
- [12-14 · 启动器评审稿：夜航、内置修改器、完整图形设置与 MFG 组件](engineering/2026-12-14-launcher-design.md)
- [12-14 · 夜航启动器原生实现](engineering/2026-12-14-night-drive-native.md)
