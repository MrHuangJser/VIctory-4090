# 草地地形虚拟纹理瓦片模糊↔清晰闪烁与 bindless UAV 增强屏障修复（2026-12-13）

[English](../../en/journal/graphics/2026-12-13-terrain-vt-barrier-flicker.md) · [工程日志目录](../README.md) · [上一篇画面记录](2026-12-12-daylight-flicker.md)

## 2026-12-13-terrain-vt-uav-barriers · 地形虚拟纹理瓦片单帧闪清与转镜模糊

- **版本与运行**：`9a926c0f` 构建（4K + DLSS Quality + 2x FG + HWRT，RTX 4090 D），离线日志 `victory-nvidia-20261212-174020-31608.log`（`17:40:20Z` 至 `17:47:13Z`），配套 13.53 秒 4K 60fps 手动录屏（812 帧，365 去重帧，对应末尾 `17:46:54Z–17:47:08Z`）。
- **现象与逐帧复核（录屏观察 + 像素差分定位）**：
  - 全屏 16×9 像素差分矩阵与 4K 局部前后帧对照（`f=411→412`、`f=473→474`、`f=603→605→607`）确认：**人物右前方地面存在边界规整的世界空间正方形地形虚拟纹理（VT）瓦片在低清模糊（粗 mip）与高清锐利（细 mip）之间高频反复切换**（`f=411→412` 时船后方第二块瓦片同步切换）。
  - 视角完全静止的末尾 3.5 秒（`f=600..811`，110 个渲染帧）中，全屏其余区域跳变为 `0`，唯独该瓦片出现 `37` 次显著清晰度跳变：共 `82` 帧模糊、`28` 帧清晰，且 `24/26` 次清晰脉冲仅持续整整 `1` 个渲染帧（`S1`），紧接着立刻退回模糊（`B1..B14`）。
  - 视觉复核子代理审阅完整录屏及 4 组俯视草地 4K 连续帧还指出：快速俯仰转动视角时，静止主角保持锐利而背景草叶/地面出现明显方向性模糊拖影。
  - 离线对照此前日志 `victory-nvidia-20261212-165205-22912.log` 可见：即便玩家长时间静止，程序仍以每帧约 `75` 次 `CopyTextureRegion`（`25` 块 `66×66` `R32G32_UINT` 块 → 3 张 `5808×5808 BC1_UNORM` 地形 VT 图集，约 `2,150` 次/秒）持续覆写全图集。
- **已排除项**：
  - `CopyTextureRegion skipped`、`placed_twins` 跳过与 `CopyResource skipped` 在本轮 `174020` 日志中均为 `0`。
  - `draw::heap_textures` 队列在录屏时段（`17:46:34–17:47:10`）显存有余（`0 held back for room`、`0 evicted`）。
  - `texback` 仅回读 4 种海浪高度/位移格式；`list::read_back` 仅回读 `5×1`/`1×1` 浮标纹理。
  - `victory-shader` 的 `IMAGE_GET_LOD`（`lower.rs:14328`）经对照 AMD RDNA2/GFX10 ISA 手册确认通道 0=clamped、通道 1=unclamped，与规范一致；`f0c1e949` 驻留区间逻辑复审无缺口。
- **根因定位（代码审查 + D3D12 规范核对）**：
  1. **`VICTORY_NARROW_TEX` 在 bindless UAV 纹理上提前切态并丢失 `UAV → SRV` 转换（主因）**：地形 VT 页表（`256×256 R16_UINT`，6 级 mip，由计算着色器经 bindless UAV 写入、像素着色器经 bindless SRV 读取；见 `crates/victory-gpu/src/resource.rs`）不经固定管线 `ensure_state` 登记到 `HostList::states`。当列表先执行 bindless UAV 写入、随后收到 `D3D12_TEXTURE_BARRIER(UAV → SRV/COPY_SOURCE)` 时：
     - `emit_narrow_barrier_groups`（`kind == 3`）直接调用 `list.transition(tex, SRV)`；因 `states` 为 `Vacant`，记录 `(first = SRV, last = SRV)` 并返回 `None`。结果 `plan_prelude()` 在 bindless 计算着色器**执行之前**就把纹理切到了 `SRV` 态，写入后仅发一条 legacy `UAV` 屏障——按 NVIDIA D3D12 架构与 [DirectX 12 Enhanced Barriers 规范](https://microsoft.github.io/DirectX-Specs/d3d/D3D12EnhancedBarriers.html)，对非 UAV 态资源的 legacy UAV 屏障不会使 TMU 纹理 L1 缓存失效，导致像素着色器读到陈旧页表。
     - `TextureBarrierKind::UavOnly`（`kind == 1`，`UAV → UAV`）未调用 `list.transition(tex, UAV)`，令 `list.states` 与跨列表 `copy.state` 始终停留在 `SRV`。
  2. **`D3D12_BARRIER_SYNC_NONE (0)` 获取/释放屏障被静默丢弃**：`classify_texture_barrier`、`buffer_barrier_needs_host` 与 `global_barrier_needs_host` 一刀切跳过 `sync_before == 0 || sync_after == 0`（本轮日志每帧跳过 `20.0` 组增强屏障），导致 `NONE/NO_ACCESS → COMPUTE/UAV` 前置状态切入无法登记 `list.states`，且 `COMPUTE/UAV → NONE/NO_ACCESS` 列表尾写回刷新（含 UAV 缓冲与纹理）被丢弃；同时 `kind == 3` 未参考 `TitleTextureBarrier::layout_after`。
  3. **DLSS 超分路径漏调 `camera.planes_in_order()`（转镜模糊伴随缺陷）**：`streamline.rs::evaluate()` 直接把反深度次序（`near=10000.0, far=0.15`，日志第 21832 行）传给 `slSetConstants`，致使 `plan::projection` 触发 `far <= near` 退化为 `near = 10000.0`；而帧生成路径 `present_begins()` 已正确调用 `planes_in_order()`（`near=0.15, far=10000.0`）。
- **修复与文件符号**：
  - `crates/victory-gpu/src/host/list_ops.rs`：新增 `HostList::transition_from_implicit`，在列表已有工作且资源尚未登记 `states` 时以 `first = UAV, last = wanted` 入表并返回 `Some((tex, UAV))`，使 prelude 先切至 `UAV`、写入后在位发出精确单纹理 `TRANSITION(UAV → wanted)`。
  - `crates/victory-gpu/src/list.rs`：
    - `emit_narrow_barrier_groups` 的 `kind == 1`（`UavOnly`）同步登记 `list.transition(res, UAV)`；`kind == 3` 在 `UAV → non-UAV` 且列表已有工作时改用 `transition_from_implicit`，在 `None` 回退分支对 `UAV → non-UAV` 发出阶段与访问窄化的 `D3D12_GLOBAL_BARRIER`（确保 TMU L1 失效），且对 `sync_before == 0` 获取屏障绝不升级为全局屏障。
    - `pack_barrier_groups`、`classify_texture_barrier`、`buffer_barrier_needs_host`、`global_barrier_needs_host`、`sanitize_barrier_sync_access` 与 `coalesce_global_barrier` 保留非空纹理的 `SyncBefore == NONE` 单纹理切态（支持 `texture_layout_to_access(layout_after)`）及合法的 `SyncBefore != NONE, SyncAfter == NONE, AccessAfter == NO_ACCESS` 写回释放屏障。
  - `crates/victory-gpu/src/streamline.rs`：`evaluate()` 改用 `up.camera.planes_in_order()`。
  - `crates/victory-gpu/tests/unit/list.rs`：新增 `enhanced_barrier_sync_none_acquire_release_and_layout_fallback`、真机 RTX 4090 D3D12 测试 `d3d12_release_enhanced_barriers_and_implicit_uav_transition_close_cleanly`（覆盖 `256×256 R16_UINT` 6 级 mip UAV 纹理与 `SYNC_NONE` 释放屏障 `Close()`），以及 `--release` 微基准 `bench_pack_barrier_groups_acquire_release`。
- **验证与实测数据**：
  - 单测：`cargo test --locked -p victory-gpu --lib -- list::tests streamline` **85 passed, 0 failed**（含真机 RTX 4090 D3D12 `Close()` 校验）。
  - 静态检查：`cargo clippy --locked -p victory-gpu --all-targets -- -D warnings` 与 `--all-features` 变体均 **0 警告**。
  - 性能微基准（`--release`）：`cargo test --release --locked -p victory-gpu --lib -- list::tests::bench_pack_barrier_groups_acquire_release --ignored --nocapture`（500,000 次）：`acquire = 52.1 ns`、`uav_to_srv = 60.7 ns`、`release_buf = 72.9 ns`（850 次/帧合计 `51.61 µs`，对 30 ms 帧率零回归）。
  - **限制与下一步**：以上为合成测试、真机 D3D12 `Close()` 校验与微基准实测，尚未在实机草地存档中重新录屏复测；下一步用新构建在同场景做双轮 ~45s 实机录屏，确认地形 VT 瓦片清晰度跳变归零且帧率无回归。

## 2026-12-13-release-barrier-common-invalidarg · 修复释放屏障 `AccessBefore = COMMON` 触发 `Close() 0x80070057` 闪退

- **现象与复现**：上述工作区未提交的释放屏障改动首次打包入 `victory.exe` 并在实机启动（`victory-nvidia-20261212-184428-26088.log`，`frame=2737`）约 34 秒后触发 `HostList::close()` 返回 `0x80070057 (E_INVALIDARG)` 闪退。
- **根因（RTX 4090 + D3D12 Debug Layer 实证复现）**：
  - D3D12 Enhanced Barriers 规则（`ID3D12CommandList::Barrier`）硬性要求：**当 `D3D12_GLOBAL_BARRIER` 的 `AccessBefore` 为 `D3D12_BARRIER_ACCESS_COMMON (0)` 时，`AccessAfter` 必须同为 `COMMON (0)`（不得为 `NO_ACCESS`），且 `AccessAfter == COMMON` 时 `SyncAfter` 不得为 `NONE (0)`**。
  - 原 `sanitize_barrier_sync_access` 的释放屏障早退分支（`raw_sa == 0 && raw_aa == NO_ACCESS`）绕过了 `safe_access_pair`；一旦 `AccessBefore` 为 `0`、包含布局相关访问位（如 `RTV`/`DSV`）或经 `coalesce_global_barrier` / `clamp_compute_sync_access` / `exact_acc=false` 退化为 `COMMON (0)`，就会发出 `(SyncAfter = NONE, AccessBefore = COMMON, AccessAfter = NO_ACCESS)` 或合并回退为 `(SyncAfter = NONE, AccessAfter = COMMON)`，直接令零售版 `D3D12Core.dll` 在 `Close()` 报 `E_INVALIDARG`。
- **修复与验证**：
  - `crates/victory-gpu/src/list.rs`：在 `sanitize_barrier_sync_access`、`coalesce_global_barrier`、`clamp_compute_sync_access`、`merge_or_widen_buffer_barrier_bits` 及 `emit_narrow_barrier_groups`（`kind == 2`）中统一收敛：保留非 `COMMON` 写入（如 `UAV (0x10) → NO_ACCESS`）的零停顿释放屏障；凡 `AccessBefore` 退化或拓宽为 `COMMON (0)` 时，同步将 `after` 提升为 `(SYNC_ALL (1), COMMON (0))`。
  - `crates/victory-gpu/tests/unit/list.rs`：新增 `coalesce_release_global_barriers_keeps_no_access_and_closes_cleanly_on_d3d12`，在真实 RTX 4090 + D3D12 Debug Layer 上验证 4 组释放屏障（窄 `UAV` 释放、与 `COMMON` 合并、同同步不兼容写入合并、`exact_acc=false` 释放）均返回 `Close() == S_OK` 且 `ID3D12InfoQueue` 为 `0` 条错误。
  - 定向单测：`cargo test --locked -p victory-gpu --lib -- list::tests::coalesce_release_global_barriers list::tests::narrow_barrier_classification list::tests::sanitize_barrier_sync_access list::tests::merge_buffer_barrier` **3 passed, 0 failed**；`cargo clippy -p victory-gpu -p victory --all-targets --locked -- -D warnings` **0 警告**。
- **限制与下一步**：已通过真卡 D3D12 Debug Layer 回归测试并重新编译替换 `--release` 主程序，待用户实机重启复测确认启动与游玩稳定。

## 2026-12-13-d16-int-vt-and-hwrt-blas-fix · RDNA2 `d16` 整数图像位保留、`hasG16` 解耦、`SCOPED_BLAS_BARRIER` 溢出与 4K 录屏 B 帧修复

- **版本与运行**：基线 `f5133b3f`（4K `3840×2160` + DLSS Quality + 2x FG + HWRT ON + HUD ON，RTX 4090 D），在户外草地/沙滩河岸复现点使用无损直录（`VICTORY_GPU_RECORD_LOSSLESS=1`，`hevc_nvenc -tune lossless -rc constqp -qp 0`）执行“9 秒主动巡逻走动触发 VT 实时流送 → 12 秒俯视河岸静止 → 18 秒俯视 360° 匀速环绕”真机对照。
- **现象与复现（无损逐帧扫描 + 独立视觉双验）**：
  - **前期排查与编码器伪影定位（撤回误判）**：早期采用 `VICTORY_GPU_RECORD_CQ=20` 的 4K 60fps 录屏因 `crates/victory-gpu/src/host/recorder.rs` 默认 `-maxrate 16M` 与 `bf=3`（15 Hz P 帧占 `81–118 KB`，中间 B 帧被压至 `0.7–6 KB`），制造了与真实渲染无关的全画幅 15 Hz 周期性模糊呼吸；一度误导排查 `VICTORY_WC_NO_BACK`（`3600 KiB` 物理页别名复制试验 `Case A` 带来 `+12.25 ms` `cpu_submit` 开销且未消除伪影，已完整撤回）。通过 `ffprobe` 逐帧核对 `pict_type/pkt_size` 定位该测量伪影并切至 `VICTORY_GPU_RECORD_LOSSLESS=1` 后，真实画面的基线噪声彻底归零。
  - **旧版 `f5133b3f` 无损实机复现（`PID 24136`，`60.73s`）**：在主动走动与俯视河岸急停静止场景中稳定抓获两类真实单帧渲染缺陷：
    1. **走动期远岸植被单帧整片消失**：`t=25.43s`（`jump=7.28 [40.1→30.1→37.4]`）远岸整片红树林树线整帧消失露出裸水岸，次帧恢复。
    2. **静止期沙滩/草地矩形 VT 瓦片单帧跌落粗 mip**：`t=32.70s`（全屏 16×9 A-B-A `score=6.51`）船体与树根下方地面在单帧内突变为平滑糊泥色低清粗 mip，次帧恢复清晰沙砾细节（与原手录 `f=603→605` 症状完全一致）。
- **根因定位**：
  1. **RDNA2/GFX10.3 `d16` 整数纹理读写错误经过半精度浮点转换**：`crates/victory-gpu/src/descriptor/host.rs` 未为整数纹理视图（如 `256×256 R16_UINT` VT 页表及模板整数 SRV `22`/`47`）在 `SLOT_STRIDES` 中写入 `VIEW_INTEGER`/`VIEW_SIGNED` 标志；`crates/victory-shader/src/emit/lower.rs` 对全部 `d16=1` 的 `image_load`/`image_gather`/`image_store` 一律执行 `legacyF32ToF16`/`legacyF16ToF32`，在实机 `438` 个着色器中把 16 位整数位模式按半精度浮点折算或冲零。
  2. **GFX10.3 `image_sample_d` / `_cl` 将 `hasG16` 与 `a16` 混淆**：`crates/victory-shader/src/gfx10/fields.rs` 与 `emit/lower.rs` 在普通 `image_sample_d`/`image_sample_d_cl` 带 `a16=1` 时误按 16 位解包梯度；按 RDNA2 ISA 规范仅 `*_g16` 操作码使用 16 位梯度，非 `_g16` 带 `a16=1` 时梯度仍为 32 位 `f32`、仅坐标/clamp 为 16 位。
  3. **`SCOPED_BLAS_BARRIER` 输入追踪上限与批次上限失配**：`crates/victory-gpu/src/hwrt.rs` 中 `execute_blas_batch` 仅记录前 `16` 个 BLAS / `48` 个输入缓冲，而 `SCOPED_BLAS_MAX_BATCH = 32` / `SCOPED_BLAS_MAX_BUFS = 96`，导致 `17..32` 批或 `>48` 缓冲的 BLAS 构建静默丢失 VB/IB UAV 屏障。
  4. **附属修复**：`crates/victory-gpu/src/texback.rs` 为 typeless 纹理（`R16_TYPELESS (53) → R16_UINT (57)`、`R32_TYPELESS (39) → R32_UINT (42)`、`R8_TYPELESS (60) → R8_UINT (62)`）映射合法的 placed-footprint 具体格式；`crates/victory-gpu/src/host/recorder.rs` 为非无损 `hevc_nvenc`/`h264_nvenc` 关闭 B 帧（`-bf 0`）并提高码率上限（`48M/96M` 与 `40M/80M`），消除 4K QA 录屏的 B 帧饥饿假闪烁。
- **文件与符号**：
  - `crates/victory-gpu/src/descriptor/host.rs`（`integer_format_kind`、`view_stride_and_kind`，改用 `resource::texture_format` 覆盖 1D/2D/3D 整数纹理并纳入模板格式 `22`/`47`）及 `crates/victory-gpu/tests/unit/descriptor/host.rs`
  - `crates/victory-shader/src/emit/lower.rs`、`crates/victory-shader/src/gfx10/fields.rs` 及 `crates/victory-shader/tests/unit/gfx10/mod.rs`
  - `crates/victory-gpu/src/hwrt.rs`（`execute_blas_batch` 上限对齐 `SCOPED_BLAS_MAX_BATCH` / `SCOPED_BLAS_MAX_BUFS` 与 `inputs_overflowed` 全局回退）及 `crates/victory-gpu/tests/unit/hwrt.rs`
  - `crates/victory-gpu/src/texback.rs`（`record_texture` typeless footprint 映射）
  - `crates/victory-gpu/src/host/recorder.rs`（`ffmpeg_args_nvenc`）及 `crates/victory-gpu/tests/unit/host/recorder.rs`
- **命令、单测与独立审校**：
  - `cargo clippy --locked -p victory-shader -p victory-gpu -p victory --all-targets -- -D warnings`：**0 警告**。
  - `cargo test --locked -p victory-shader --lib -- gfx10::tests image_sample_d d16`：**12 passed, 0 failed**。
  - `cargo test --locked -p victory-gpu --lib -- descriptor::host::tests hwrt::tests texback::tests host::recorder::tests`：**121 passed, 0 failed**。
  - 独立 Codex (`gpt-6.3-astra`) diff 审查发现 3 项 P2（`texback.rs` `R16_TYPELESS` 码值 `53` 误写为 `54`、`descriptor/host.rs` 补全模板整数 `22`/`47` 及改用 `texture_format()`），已全部采纳修复并复跑测试与编译通过；另提 `lower.rs` 非 `Loaded` 动态源（`Phi`/`Select`）的 `slot_word` 限制留作后续增强。
  - `cargo xtask policy --staged`：**0 违规**（全量 `cargo xtask policy` 存在无关既有告警 `crates/victory-loader/src/heap_sites/frame_users.rs`，未修改亦未扩大白名单）。
- **连续两轮全速真无损终验（可重复实测，100% 默认基线 + `VICTORY_GPU_RECORD_LOSSLESS=1`，0 调试开关）**：
  - **基线参照（`f5133b3f`）**：4K DLSS Quality + 2x FG + HWRT ON 中位数 `32.7 FPS`（均值 `32.6`）；无损巡逻对照（`PID 24136`）复现 1 次远岸树线单帧消失 + 1 次河岸 VT 瓦片单帧糊化。
  - **终验第 1 轮（`PID 25676`，`62.63s`，2,100 扫描帧）**：`fps_med = 32.7` / `fps_avg = 32.67`（HUD `33.4–34.4 base / 67–69 2X FG`），`0` 非 Streamline 错误；静止/走动/俯视 360° 环绕全阶段经像素扫描与独立视觉双验确认 **`0` 处 VT 粗 mip 跳变、`0` 处树线/几何掉落、`0` 处阴影条纹**（走动峰值 `5.70` 实为飞鸟扇翅）。
  - **终验第 2 轮（`PID 20372`，`60.77s`，2,100 扫描帧）**：`fps_med = 33.0` / `fps_avg = 33.13`（HUD `34.5 base / 69 2X FG`），`0` 非 Streamline 错误；静止全屏 16×9 最大 A-B-A 仅 `2.44`、走动最大 `3.42`、俯视 360° 环绕最大 `2.52`，独立视觉双验确认 **`0` 处渲染异常**。
  - **两轮合计**：**4,200 帧真无损连续验证，`0` 确认缺陷，`0.0%` FPS 回归（实测 `+0.0` 至 `+0.5 FPS`）**。
- **尚未解决与下一步**：`lower.rs::integer_view` 仍沿用 `slot_word(src, true)`（覆盖绝大多数 `Loaded` 描述符，尚未展开 `Phi`/`Select` 整数纹理源）；如后续在其他场景遇到动态选择整数纹理的 `d16` 异常，可扩展 `slot_word` 覆盖 `Phi`/`Select`。
