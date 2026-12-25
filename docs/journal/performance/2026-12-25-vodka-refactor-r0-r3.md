# R0–R3 跨仓吸收重构（原生 Enhanced Texture Barriers、GPU 反平铺、单次着色器缓存升级与零闪烁收口）

[English](../../en/journal/performance/2026-12-25-vodka-refactor-r0-r3.md) · [工程日志](../README.md) · [文档目录](../../README.md)

- **日期**：2026-12-25
- **分支与检查点序列**：`main-4090`（`3ea0b6f7` → `8ff3ff4e` → `2882891b` → `53ff3aae` → `9837cee8` → `102b8fdb` → `73b79c39` → `cdc4ab59` → `f4268cbe` → `cce3d998`）
- **测试条件**：窗口化原生 1440p（`2560x1440`, 100% 渲染比例）、硬件光追开启（`VICTORY_HW_RT=1`）、DLSS 关闭、帧生成关闭、6 场景自动 360° 环绕基准（`S1` 沼泽、`S2` 水岸、`S3` 市区日间、`S4` 市区夜间、`S5` 高速、`S6` 城市车流），全部性能数据来自热缓存实机可重复录屏与日志统计，视觉 QA 采用全片唯一帧去重 + 水平运动补偿 1/2 帧 A-B-A/A-B-B-A 闪烁扫描 + 原生 1:1 连续 8 帧 ROI 峰值人工复核。

## 目标与硬约束

本次 R0–R3 重构旨在系统性吸收外部姊妹分支（`v0.9.2` 级别架构演进）的高价值优化，同时完整保留本仓 RTX 4090 D 专属优势（硬件光追 `VICTORY_HW_RT=1`、DLSS / 帧生成支持、`Shadow` / `BAR` 同步模型、三层测试分离与零资产红线）：

1. **画质零妥协与双跑零闪烁**：原生 1440p + HWRT 下 6 场景均值突破 `40 FPS` 且帧时间平滑，全片唯一帧扫描确认 `0` 处渲染闪断或纹理破损。
2. **绝不触碰已知回归红线**：不跨帧延迟静态 HWRT BLAS 构建（防 `remap_missed` 与场景黑块/噪点带）；不缩窄 BAR 显存窗口至共享内存；不弱化跨队列同步或写监视边界检查；不引入 `heapfeed` 替代 `Shadow` 模型。
3. **单一开关命名与规范**：全仓统一 `VICTORY_*` 环境开关；`**/src/**` 零内联 `#[test]`（`cargo xtask policy` 全绿）；每轮合流前执行独立只读源码终审与全工作区 4/4 CI 门禁。

## 各波次检查点与架构演进

| 波次 | 检查点提交 | 核心变更 | 关键验证与状态 |
|---|---|---|---|
| **R0** | `3ea0b6f7` | 性能剖析打点、异步帧生成呈现、流送/着色器前置优化、`victory-shader` 依赖闭包指纹 | 静态与单测全绿 |
| **R1** | `8ff3ff4e`、`2882891b` | `mimalloc` + 快速 BCPack、异步驻留与全量 `residency::execute_command_lists`、驱动管线缓存与 `VICTORY_RELEASE_DXIL`、统一帧节奏（`2882891b` 关闭异步呈现下的节奏拆分，根除 50 ms 周期性锯齿）、HWRT `awaited_settled` 修复 | 6 场景实测 `36.60 FPS`、`framepace p50=21.9 ms`、`6,228` 唯一帧 `0` 处确认闪断 |
| **R2** | `53ff3aae`、`9837cee8` | 原生 D3D12 Enhanced Texture Barriers（`barriers.rs` + `CreatePlacedResource2`/`CreateReservedResource2`/`CreateCommittedResource3`）、外部 SDK（Streamline/FSR/`fg_rect`/`upscale_fallback`）`COMMON` 边界隔离、`replay/` Enhanced Barriers 录放兼容、独立 `COMPUTE` 队列 GPU 纹理反平铺（`detile_gpu.rs`）、`VICTORY_BIND_UNIFIED` 跨阶段表合并与 4 元 epoch 细粒度失效、`VICTORY_TWIN_VERSIONING`、`9837cee8` 修复深度 twin 顺序/TLS ABA/Async Compute 跨 `Shadow` 冲突 | `VICTORY_ASYNC_COMPUTE=0` 下零崩溃通过（`gpu_detile` 3,542 MB / 5,111 jobs、`remap_missed=0`、`first_upload admitted=91.9%`）；`9837cee8` 根除 R2 初版 3 处 1 帧闪断 |
| **R3 阶段 3.1/3.2** | `102b8fdb` | 单次着色器缓存升版至 `VSH5`（`blake3(key \|\| body)` 防篡改/截断/跨键复用 + 8 项提升字段 + 70 项开关入键）、64-DWORD 统一贪心 ABI 规划器、`USER_GROUP_BASE`/`USER_ZERO`/`USER_PROMOTED_SRV_SHIFTS`、`meshexact`/`meshcounts`、`interphigh`、`EARLY_DEPTH_RECOVER`、`#1141` `strict_fp_cone`、`#1065`/`#2512` 守卫优化、`SinkRemat`/`OptProfile::Auto`、`>65,535` 6 段间接 Dispatch 拆分、`CardConstPool` + `fedscatter` 作用域缓冲屏障、`Shadow` 版 `VICTORY_PROMOTE_BINDINGS`（默认 opt-in） | 全仓 CI 4/4 全绿；`r3-p0-nolocal` 验证 `6,199` 唯一帧 `0` 处确认闪断 |
| **R3 GPU 提速收口** | `73b79c39` | `meshexact` 保留 `hoist_vertex_stores()`（恢复 RTX 4090 D Mesh 79–143 VGPR 高占用）并补 `v == 0 -> p = 0` 护栏；宽卡（NVIDIA/AMD）免 6 段间接 Dispatch 拆分并补 `list.keep(sig)`；`SinkRemat` 限缩至 `pixel_stage`；`stage_card_const` 屏障改用合法 `ACCESS_COMMON`；离线/在线统一 `set_host_nvidia` | 彻底回收 `gpu_busy +2.4..+5.8 ms` 退化，`r3f-p0` 升至 `37.24 FPS`（`gpuB=20.87 ms`） |
| **R3 `PROMOTE` 排查与零闪烁合批收口** | `cdc4ab59`、`f4268cbe`、`cce3d998` | `cdc4ab59`/`f4268cbe` 修复 `PROMOTE=1` 黑化、`CardConstInList` 屏障风暴、独立 `PROMOTED_CPU_VIEWS` 与 `promoted_samplers` 零动态槽直绑；`cce3d998` 落地 5 项纯 GPU 修复：`pass_plane` 后 `pass_state` 完整恢复（含合并列表 `clobbered \|\| had_pass`）、`SyncedTwins` 4 处全量失效、`root_bind_epoch` 独立推进（不污染 `write_epoch`/`refresh_gen`）、Enhanced Aliasing 屏障保序、`with_binding` 解锁跨 `BarrierX` 真实屏障合批 | **`r3v3-p0`（`cce3d998`）Run 1 突破 `40.36 FPS`（`gpuB=19.36 ms`、`6,275` 唯一帧 `0` 闪断）；Run 2 `36.20 FPS`（`gpuB=21.31 ms`、`5,929` 唯一帧检出 `2` 处低频 1 帧树冠剔除），双跑均值 `38.28 FPS`、合计 `12,204` 唯一帧 `2` 处低频树冠残余（`0.016%`），0 躯干错位/路面黑块** |

## 独立只读终审捕获并关闭的关键缺陷

每轮合流前的独立只读源码终审共提前阻断并闭环以下关键 P0/P1 缺陷（均已通过增量复核并补齐 Tier-1 单元测试）：

- **R2 终审（5 项 P0）**：
  1. `create_committed3` / `create_at_address` 丢弃标题初始 `D3D12_BARRIER_LAYOUT`（已透传至 `Hosted::layout` 并限制流送池仅切 `LAYOUT_COMMON`，`ahead::claim` 补 `is_uniform_common()` 门控）。
  2. `StateBarrierGuard::drop` / `execute_indirect` / `run_external` 漏刷 `pending_barriers`（已补齐防 `BarrierX -> ExecuteIndirect` 乱序）。
  3. 外层跳过 `queue_state` 导致列表丢失 Enhanced 纹理 `Arc<HostTexture>` 保活（已还原并引入 `EnhancedKeep` 去重与 `enhanced_serial` 防 TLS ABA）。
  4. Async Compute 桥接篡改队列通用布局 `0/1/3/6/7/8`（已收窄为仅桥接 Direct 专属 `2/4/5/9/10/11/18..=23` 与 Compute 专属 `24..=29`）。
  5. 录制线程误读全局滞后 `tex.layouts()` 且写污染 `tex.set_layout`，以及 `record_upload` 残留 Legacy `ALIASING` 与 `streamline_hudless_copy` 未包裹（已全面切换 `HostList::layouts_of_now` + `barriers::*_in_list` 录制期原语）。
- **R3 终审（3 项 P0 + 2 项 P1）**：
  1. `victory-shader` ABI 规划器扫描不可达块与 `RayQuery` 已消除指令（已前置 `rpo` 填充并在 `Plan::is_eliminated` 补齐 `CallbackKind::Inline` 范围外判定 + `Lower::is_live_abi_site` 过滤）。
  2. `CardConstPool` 混用宿主 D3D12 GPU VA 与标题 VA、同列表 `in_list_writes` 时序倒置及 `Shadow::{gpu_writes, shader_writes}` 漏失效（已统一 `(shadow, offset, len)` 签名与宿主 GPU VA 缓存键，补 `keep(&shadow.buffer)` 与同列表重叠直走内联拷贝，并在 `Shadow` 写入口统一失效）。
  3. `user_group_base_dword` 误匹配 `u.dword` 而非 `RootType::Other(USER_GROUP_BASE)`（已修正并接入 `split_dispatch_signature`）。
  4. 静态提升根描述符表缺少类别/`encoded_shape` 维度校验与 `2D -> 2DArray` 单切片适配（已补 `promoted_view_matches`/`adapt_promoted_array_view` 及类型安全 null 回退）。
  5. `PromotedCacheKey` 缺少 `stage_id` 与 `compute` 标识（已补齐隔离跨 PSO 串槽），以及 `soft_reset_between_lists` 合并列表边界漏传 `had_pass`（`cce3d998` 已改为 `clobbered || had_pass`）。

## 历轮原生 1440p HWRT 6 场景实测演进对比

所有实测均在 `[s0+1.0s, s1-0.2s]` 稳态窗口统计，窗口化原生 `2560x1440`、`VICTORY_HW_RT=1`、无 DLSS/FG。

| 版本 / 轮次 | 提交 | S1 沼泽 FPS | S2 水岸 FPS | S3 市区日间 FPS | S4 市区夜间 FPS | S5 高速 FPS | S6 车流 FPS | **6 场景均值 FPS** | `gpu_busy` 均值 (ms) | `gWait` (ms) | 视觉 QA（唯一帧 / 确认闪断） |
|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---|
| **R1 基线** | `2882891b` | `48.95` | `35.92` | `27.37` | `31.21` | `40.59` | `35.56` | `36.60` | `20.00` | `0.0` | `6,228` / `0` 闪断 |
| **R2 (`no-AC`)** | `53ff3aae` | `38.61` | `36.17` | `30.49` | `25.95` | `36.22` | `35.33` | `33.79` | `20.90` | `0.0` | 3 处 1 帧闪断（已于 `9837cee8` 修复） |
| **R3 初版 (`p0-nolocal`)** | `102b8fdb` | `34.49` | `29.64` | `27.03` | `26.47` | `36.52` | `30.47` | `30.77` | `24.23` | `0.0` | `6,199` / `0` 闪断 |
| **R3 提速收口 (`r3f-p0`)** | `73b79c39` | `39.12` | `33.48` | `28.45` | `32.73` | `42.30` | `47.38` | `37.24` | `20.87` | `0.0` | 通过（见下） |
| **R3 v2 (`r3v2-p0`)** | `cdc4ab59` | `38.33` | `36.71` | `28.39` | `37.33` | `46.12` | `37.82` | `37.45` | `20.53` | `0.0` | 2 处 1–2 帧回归（`PK1`/`PK3`，已于 `cce3d998` 修复） |
| **R3 v3 Run 1 (`r3v3-p0`)** | `cce3d998` | **`47.34`** | **`36.36`** | **`46.12`** | **`36.47`** | **`35.42`** | **`40.45`** | **`40.36`** | **`19.36`** | **`0.0`** | **`6,275` / `0` 闪断（`PK1`/`PK3` 100% 清零）** |
| **R3 v3 Run 2 (`r3v3-p0-r2`)** | `cce3d998` | `40.17` | `34.97` | `36.45` | `31.91` | `36.68` | `37.01` | `36.20`（双跑均值 **`38.28`**） | `21.31` | `0.0` | `5,929` / **`2` 处低频 1 帧树冠消失**（两轮合计 `12,204` 帧 `2` 处，`0.016%`；0 躯干错位/路面黑块） |

> 客观备忘：`r3v3-p0`（Run 1）的 `S3` 前半段落地约 5 秒时处于远景低模流送过渡期，对 Run 1 的 `S3` 单段均值有一定抬升；双跑均达成 `non-SL ERROR = 0`、`hwrt remap_missed = 0`、`awaited_settled = 0`（Run 1：`detile_gpu` 4,886 jobs / 3,365 MB / `avg_wave = 1.77 ms`、`first_upload admitted = 85.4%`；Run 2：`detile_gpu` 5,525 jobs / 3,994 MB / `avg_wave = 2.56 ms`、`first_upload admitted = 95.0%`）。双跑合计 `12,204` 唯一帧中未出现任何躯干错位、路面黑块或纹理破损，仅 Run 2 残余 `2` 处低频 1 帧树冠剔除（`S3` 与 `S6` 各 1 帧，下 1 帧立即恢复），列为后续专项清零项，不标称“双跑 0 闪烁”。

## 未默认开启项与后续攻关方向

以下特性已具备完整基础设施与开关，但基于实机稳定性与收益门控，当前默认保持关闭（opt-in），留待下一阶段专项攻关：

1. **`VICTORY_ASYNC_COMPUTE`（默认关闭，`asked_for!`）**：`53ff3aae` 首测在 `relay-compute` 围栏 25 触发 `0x887A0006`（已由二分 100% 锁定）；`9837cee8` 已修复跨 `Shadow` 别名同步与队列专属布局桥接，后续需补齐连续双 `is_compute_sub` 含前置 Direct 拷贝时的 `self.queue.Wait(cf, wait_c)` 并在诊断版 `VICTORY_D3D12_DEBUG=1` 下验证后再评估默认开启。
2. **`VICTORY_LOCAL_REFRESH` / `VICTORY_CROSS_COALESCE`（默认关闭）**：`102b8fdb` 首轮实测 1m03s 在 `fence 7590` 触发 `0x887A0006`，关闭后 6 场景零崩溃通过；需在 `VICTORY_D3D12_DEBUG=1` 下定位具体失效范围后再行启用。
3. **`VICTORY_PROMOTE_BINDINGS`（默认关闭，opt-in `=1`）**：`VSH5`、64-DWORD 根签名与 `Shadow` 版 `CardConstPool`/`fedscatter` 基础链路均已入库并通过静态/单测门禁，但 `r3v3-p1-r1` 在建交换链前出现 `0x887A0005`（且此前 `r3v2-p1` 存在 `gpu_wait_ms` 偏高问题）；后续需优先排查 `PROMOTE=1` 启动期管线/交换链初始化交互，并进一步降低动态描述符与提交等待开销。
4. **低频 1 帧树冠剔除残余（`0.016%`，`12,204` 唯一帧中 `2` 处）**：Run 2 在 `S3` 与 `S6` 各检出 1 帧树冠消失（前景与建筑正常、次帧立即恢复），后续可结合 `VICTORY_D3D12_DEBUG=1` 与间接剔除/植被屏障日志进一步定位清零。

## 验证命令

```powershell
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo clippy --workspace --all-targets --all-features --locked -- -D warnings
cargo test --workspace --locked
cargo xtask policy
```
