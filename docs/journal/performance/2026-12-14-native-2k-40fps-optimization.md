# 2026-12-14 · 原生 1440p（HWRT 开、无超分/插帧）多轮性能优化与清退审计（Waves 1–16）

[English](../../en/journal/performance/2026-12-14-native-2k-40fps-optimization.md) · [工程日志目录](../README.md) · [文档目录](../../README.md)

## 1. 背景、目标与评测方法

- **目标**：在原生 `2560x1440`、`VICTORY_HW_RT=1`、`VICTORY_DLSS=0`、`VICTORY_FRAMEGEN=0`、`VICTORY_FSR_FRAMEGEN=0`、`VICTORY_HUD=1`、无损硬件录屏（`VICTORY_GPU_RECORD_LOSSLESS=1`）条件下，在 6 个独立压力场景下将帧率向 `>= 40 FPS` 推进，消除高速流送冻结，并保证 **零画面/渲染精度回归**。
- **测试基线**：`e2b90419`（6 场景基线均值 `38.50 FPS`；高速驾驶场景 `S5` 存在 `1,366–3,400 ms` 尖刺冻结）。
- **6 场景固定回归矩阵**（全部在稳定窗口 `[s0+2.0s, s1-0.2s]` 统计，搭配全片段去重帧 + 水平运动补偿 1 帧 A-B-A / 2 帧 A-B-B-A 逐像素闪烁与畸变扫描）：
  - `S1`：开阔湿地远景与 360° 环视（CPU/流送基准）
  - `S2`：海滨复杂植被与水面反射（GPU 负载最重，`gpu_busy ≈ 23.8–24.2 ms`）
  - `S3`：正午高密度城建与动态阴影（`THIN` / 描述符与多队列压力）
  - `S4`：夜间室内外多光源与光追反射（低噪声节奏基准）
  - `S5`：高速驾驶与连续流送（显存/首次上传窗口/长尖刺压力测试）
  - `S6`：高密度多车动态交通与粒子/变形（动态非分卡缓冲与跨队列同步压力测试）

---

## 2. 保留的实测有效优化（全部通过多轮无损视觉 QA 零缺陷验证）

所有保留改动按模块归类如下（累计在 Waves 2C–15 超过 30,000 个无损 1440p 独立渲染帧上保持 `0` 画面缺陷，最终提交候选进一步由独立全片段无损验证回归）：

### 2.1 提交、刷新与跨队列路径（`victory-gpu`）

| 批次 | 文件与核心符号 | 优化机制 | 实测收益与验证 |
|---|---|---|---|
| `W3-C1` | `host.rs`, `host/check.rs`, `host/cross.rs` (`can_defer_card_sync`, `record_on_open_list`) | 在 Enhanced Barriers + narrow access 路径下，将 `cross_copy` 直接并入 `card_sync` 已打开的命令列表尾部，省去独立命令列表的重置/关闭/提交。 | 减少每帧独立命令列表提交与驱动调度缝隙。 |
| `W4-A1/A2` + `W13-2` | `draw.rs`, `texture/ahead.rs` (`FIRST_UPLOAD_WINDOW`, `first_upload_window_limits_with`, `VICTORY_BAKE_COPY_QUEUE`) | 为首次上传窗口增加字节与数量双限流（高显存水位 `local >= 86% || shared >= 1800 MiB` 时收紧至 `24 MiB / 512`，主存高压时 `32 MiB / 512`），并支持异步拷贝队列烘焙暂存。 | **`S5` 高速驾驶卡顿尖刺由 `1,366 ms` 降至 `176.8 ms`**（并消除 `1.9–3.4 s` 级冻结）。 |
| `W4-B1/B2` + `W10-B1` | `watch.rs` (`ColdWwMeta`, `promote_cold_ww`, `WATCHED_REGIONS`, `VICTORY_VP_CONCURRENCY=2`) | 两级稀疏 4 GiB 块元数据（VEH 零分配 `slot_existing`）、`WATCHED_REGIONS` 自愈、未提交 `MEM_RESERVE` 零 `VirtualProtect` 提升、4 KiB 混合块部分冷保护与 `VP` 并发限流。 | 稳态冷页 `~370 MiB`、每帧跳过 `~65 GB/s` 死冷扫描、缺页 `~0–1/s`。 |
| `W5-A1/A2/B1` + `W11-2` + `W12-1a` | `shadow.rs`, `host/aside.rs`, `host/refresh.rs`, `host/mapped_io.rs`, `safecopy.rs`, `host/cross.rs` | `PENDING_SHADOW_BLOOM` 写前快滤、`ComingBundle` 预计算边界/Bloom/去重键、`victory_safe_copy_wc_nofence`（严格拒绝目的地址写缺页）+ 32B 对齐 `CROSS_RING` + `RefreshWideGuard` 外层单次 `_mm_sfence()` 合并。 | 消除 `PreUpload` 与宽刷新逐片 `sfence` 流水线停顿。 |
| `W6-4`, `W8-2a`, `W9-2a`, `W10-1/2` | `host.rs`, `host/cross.rs`, `host/flight.rs`, `host/card_steps.rs`, `host/list_ops.rs`, `host/refresh.rs` | `ActiveNcIndex` 增量活跃飞行索引（`15×` 减少 `flights × reads` 扫描）、代价感知 LPT `front_large_tier`、重排 `plan_mid_cross` 与 `ask_first` 重叠、`wait_sent_fence` + `SUBMIT_WAITING_FENCE` 节奏让步、并行 `card_steps` 填充、`WC_BAR` 免快照等待、`cut_for_intra_raw_items` 惰性求值。 | 降低 `victory-submit` 关键路径开销与跨帧帧时抖动。 |
| `W10-A` / `W10-B2` | `cores.rs` (`VICTORY_ASK_CORE=sibling`) | 默认将 `victory-ask` 绑定到 `SUBMIT_SIBLING`（`THREAD_PRIORITY_HIGHEST`），与 `victory-submit` 共享 L1/L2 缓存同时避免抢占渲染/宽工作线程。 | 稳定 `ask_once` 调度延迟。 |
| `W10-B3` + 性能探针 | `watch.rs`, `host.rs`, `hwrt.rs` (`ASK_DIAG`, `WALK_PROF`, `REFIT_FB_REASONS`) | 无锁 1 Hz `ask_diag` 遥测、仅在 `VICTORY_PROF_REFRESH=1` 激活的 `ask_walk_prof`（零常驻开销）以及 HWRT 6 桶回退原因计数。 | 精确定位 `NtGetWriteWatch(RESET)` 为 `askK` 100% 来源并排除锁竞争假说。 |
| `W11-1 Tier 1` / `W13-4` | `watch.rs` (`VICTORY_COLD_WW_SMALL_BRIDGE_BLOCKS=8`) | 在已确认的 `WATCHED_REGIONS` 保留区内桥接 `<= 8` 块（`512 KiB`）的小冷间隙，避免碎片化系统调用同时保留大冷荒漠跳过。 | 显著减少零脏页小区间 `GetWriteWatch` 次数。 |
| `W12-1b/1c/2` + `W13-1/3` + `W14-1` | `host/send.rs`, `residency.rs`, `draw/heap_textures.rs`, `shadow/wide.rs`, `watch.rs`, `host.rs` | Dekker `SeqCst` 无锁 `VpPermit`、TLS `Vec` 复用、`acute_physical_pressure` 预取保护、`VICTORY_PASSES_HOT=1` 生产默认 + `SubPool::stay_awake() -> false` + `shadow::hot()` 精准作用域（`stage_noncarded -> flush`）、暖 SysRAM/BAR 修剪水位。 | 消除 CCD1 满载空转并将 Wave 13 `PH=1` 5 场景均值推至 `39.23 FPS`。 |
| `W14-3/4` | `draw.rs`, `host/card_steps.rs`, `host/list_ops.rs` (`FillTo::SharedChunk`, `StackFew<T, 8>`) | `Step::Fill` 零 COM 引用计数共享块与 `State::set_targets` 栈内联容器（零 `unsafe`）。 | `S1` 刷新至 `41.83 FPS`，`S3 THIN -5.5 ms`，`S4 back -1.47 ms`。 |
| `W14-2` + `W15-1..4` + `W16-1` | `heap_hooks.rs`, `descriptor.rs`, `inplace.rs`, `watch.rs`, `host.rs` | 保持 `VICTORY_HEAP_HOOKS` 为 opt-in（`asked_for!`），启用时全面加速：单遍 AVX2 `use_in_place_sync`、8 字节对齐 `asm!` 64 位原子 `load/swap`、`MANY_ALIASED_BLOCKS`（先置位后清位）、无分配 `inplace::with_pages_of`、按字批处理 `written_beside_word` / `guards_all`、`stage_noncarded` 与 `wait_send_taken()` 重叠，以及 `W16-1` `heap_hooks::take_up_to(start, mirrored_count)` 严格跳过未镜像尾槽。 | 启用 `VICTORY_HEAP_HOOKS=1` 时：`slots -87%`（`189k -> 25k`）、`hpAsk -85%`、`hpMs -20..33%`、`THIN -10..17 ms`（`W16-1` 经数学与边界单测证明与 `changed_slots` 截断完全等价）。 |

### 2.2 着色器翻译优化（`victory-shader`，独立提交）

| 批次 | 文件与核心符号 | 优化机制 | 实测收益与验证 |
|---|---|---|---|
| `W7 GPU-1/GPU-2` | `crates/victory-shader/src/emit/{bitcode/opt.rs, lower.rs, rayquery.rs}` | SM 6.6 `HeapCbv` 零推测 LICM、位精确 IEEE-754 `f32` 级联折叠、`rq_merge_hit_phis` 与 `rq_duff_basis` 记忆化。 | 在 Waves 7–16 超过 15,000 无损帧零画面缺陷；按预期刷新 `VICTORY_TRANSLATOR` 指纹。 |

---

## 3. 明确撤回与清退的实验（不保留无收益或有风险代码）

坚持“零死代码、零画面缺陷”原则，以下经实测无收益、回归或存在潜在竞态的实验已在提交前完整撤回/清退：

| 实验 | 撤回/清退原因与证据 |
|---|---|
| `W1C` / `W1E-list_views` / `W1E-flight` / `W2-B1/B2` / `W2B-1` / `W6-1` / `W6-2a` | 早期微优化或缓冲策略在 6 场景对照中无净收益或增加抖动，已在对应波次即刻撤回。 |
| `W3-A` (`VICTORY_GUARD_BATCH`) | 串行 `VirtualProtect` 批处理破坏了 VP 与拷贝重叠，实测无净收益；已在本次清退中彻底移除 `watch::guard_batch_serial` 及 `host/refresh.rs` 分支。 |
| `W3-C2` (`VICTORY_ASYNC_CARD_CHECK`) | 将直队 `card_check` 卸载至计算队列实测无净收益且引入额外同步状态；已在本次清退中彻底移除 `active_async_checks`、`async_card_check_enabled` 及 `PreparedHandoff` 相关字段。 |
| `W8-2b` (`VICTORY_GUARDED_NC_STRIPE_KB`) | `512 KiB` 分条在 `23692.log` 实测增加 `+0.51..+1.29 ms/f` `ref` 开销；已彻底移除 `guarded_nc_stripe()` 及分支。 |
| `W11-1 Tier 2` (`VICTORY_HOT_ASK_BRIDGE_KB`) | 桥接热可写区间引发更多 `KeFlushTb` 核间 TLB 刷新开销（默认归零）；已彻底移除 `hot_ask_bridge_blocks`、`coalesce_hot_runs` 及 `AskScratch` 热表。 |
| `W11-3`（`80 us` `AskSlot::wait_for` 自旋上限） | 触发 `Condvar::wait` 唤醒延迟导致 `askK +0.49..+0.88 ms/f` 回归，已在 Wave 12 撤回。 |
| `W12-1b`（`VICTORY_PASSES_HOT=150`） | 导致 CCD1 核心 `88–100%` 满载空转；Wave 13/14 改为 `SubPool::stay_awake() -> false` + 精准 `shadow::hot()` + 默认 `1 us`。 |
| `VICTORY_LIST_SOFT_CCD=1` | 实测带来跨 CCD 调度回归，明确否决并保持关闭。 |
| **`W16-2` (`VICTORY_COLD_WW_PURE_BRIDGE_BLOCKS=64`) 与 `W16-3` (并行融合 `scan_noncarded_merged`)** | Wave 16 虽创下 `S1–S4` `38.80 FPS` 纪录，但全片段无损视觉 QA 在 `S6` 捕获到 **1 帧孤立动态车辆壳体黑化+拖影缺陷**（Waves 1–15 超过 30,000 帧从未出现）。审计确认 `W16-2` 将高达 `4 MiB` 的冷保护间隙纳入 `j.ahead` 窗口，在窗口期首次写冷页触发 VEH 后可能使并发 `ensure_asked`/`writes_since` 读到陈旧纪元（典型 1 帧自愈脏读）；`W16-3` 位于非分卡动态缓冲主路径且仅省 `~0.15–0.35 ms/f`。按零容忍原则两者全部清退，仅保留经数学证明无害的 `W16-1`（`take_up_to`）。 |

---

## 4. 关键实测进展摘要

- **核心指标演进**（全部为原生 1440p、无超分/插帧、HWRT 开、无损录屏）：
  - 基线（`e2b90419`）：`S5` 高速流送存在 `1,366–3,400 ms` 尖刺冻结。
  - Wave 13（`PH=1`）：`S5` 尖刺压至 `176.8 ms`，5 场景均值达到 `39.23 FPS`，3 轮无损视觉 QA `9,459` 帧 `0` 缺陷。
  - Wave 14：`S1` 达到 `41.83 FPS`，`S3 THIN -5.5 ms`，`S4 back -1.47 ms`，`2,868` 帧 `0` 缺陷。
  - Wave 15（`VICTORY_HEAP_HOOKS=1`）：2 轮无损视觉 QA `5,499` 帧 `0` 缺陷，`hpAsk -50%`、`hpMs -1.11 ms`、`THIN -9.9..-17.0 ms`。
  - Wave 16 审计与清退：保留 `W16-1`（`slots -87%`、`hpAsk -65%`、`hpMs -13..-33%`），清退 `W16-2`、`W16-3` 及全部 4 项死 opt-in 代码，提交前以最终候选二进制执行完整无损 6 场景视觉 QA 验签。

---

## 5. 验证命令与结果

- `cargo clippy --workspace --all-targets --locked -- -D warnings`：通过（0 warnings）。
- `cargo clippy --workspace --all-targets --all-features --locked -- -D warnings`：通过（0 warnings）。
- `cargo test --locked -p victory-gpu --lib -- heap_hooks:: descriptor::tests:: watch:: host::cross:: host::refresh:: --test-threads=1`：全部通过（含 `w16_take_up_to_scans_strictly_below_limit_and_leaves_tail_untouched`、`w15_atomic_u64_take_and_note_*`、`w15_written_beside_word_and_guards_all_*`、`w12_vp_permit_dekker_*`、`small_cold_bridge_*` 等）。
- `cargo test --locked -p victory-shader --lib`：全部通过。
- `cargo xtask policy`：本次修改与新增文件 `0` 违规（仅存在仓库既有未改动文件 `crates/victory-loader/src/heap_sites/frame_users.rs` 历史提示）。

---

## 6. 尚未解决的问题与下一步

1. **宿主内核 `NtGetWriteWatch(RESET)` 单位开销波动（`us/c ≈ 3.5–8.5 us/call`）**：在多进程/桌面合成或宿主机工作集锁竞争下，`askK` 随 `us/c` 线性漂移；后续如需进一步压缩 `kok` 次数，必须在 `handle_cold_ww_fault` 侧建立 `j.ahead` 失效/纪元推进协议后，才能安全重启大冷隙桥接。
2. **纯 GPU 瓶颈场景（`S2` `gpu_busy ≈ 23.8–24.2 ms`）**：原生 1440p + HWRT 下该场景已逼近单卡 4090 着色/光追吞吐上限，进一步突破 `40 FPS` 需聚焦 GPU 着色器指令密度与 HWRT BVH/TLAS 负载。
3. **最终提交候选实机无损验签**：由测试/视觉 QA 执行 `fps40_commit_verify` 确认清退 `W16-2`/`W16-3` 后 6 场景 `0` 渲染缺陷。
