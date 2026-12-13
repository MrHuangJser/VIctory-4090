# 2026-12-13 · 地形虚拟纹理（VT）边缘辅助通道 `quad_active_mask` 修复

[English](../../en/journal/graphics/2026-12-13-terrain-vt-helper-lane-quad-mask.md) · [工程日志](../README.md) · [画面与着色器](../README.md#画面与着色器)

- **日期与基线**：2026-12-13，基于提交 `7963ba07`（`main-4090`），硬件环境 4K (`3840x2160`) DLSS Quality + HWRT ON + FG OFF 实测。
- **结论摘要**：
  1. 定位并根治了静止及平移视角下画面左侧地形虚拟纹理（VT）矩形瓦片塌陷为低 mip 模糊泥色块及清晰↔模糊反复跳变的问题：原 `crates/victory-shader/src/emit/lower.rs` 中 `quad_read_guarded` 在含内存读写的像素分叉分支内使用 SM 6.6 `WaveActiveBallot(true)`，而 DXIL 规范规定 `WaveActiveBallot` 恒将像素辅助通道（helper lane）置 0，导致所有边缘 2×2 四元组 `ddx/ddy` 被清零为 `0`、`mip` 被压至 `0`，将远景地平线大量伪造 `mip 0` 请求灌满每帧 25 瓦片的物理图集烘焙器，挤占并驱逐近处清晰地形瓦片。
  2. 在 `crates/victory-shader/src/emit/lower/analysis.rs` 与 `crates/victory-shader/src/emit/lower.rs` 实现符合 SM 6.0 规范的顶层四元组一致 4-bit 活跃掩码（`quad_active_mask`，`M(d) == 0b1111`），结合 `res.waterfall.compares` 死边静态求值与 O(1) 欧拉序支配树查询，将全部 12/12 个地形 VT 采样与反馈块中的 `waveActiveBallot` 降至 0，远景伪造 `mip 0` 请求由 `63 -> 0`（100% 消除），全屏唯一 VT 瓦片请求由 `126 -> 26`（5× 降低）。
  3. 实机双轮连续热缓存全速无损验证（`cq=0`，Run 2 + Run 3 合计 **`2,145`** 个热缓存唯一渲染帧；含 Run 1 合计 `2,570` 帧）确认左侧地形 100% 锐利、0 次 VT 塌陷、0 非 Streamline 报错，且帧率净提升 **`+1.5` 至 `+2.3 FPS` / GPU 降耗 `-2.5 ms`**（Run 2 `35.2–37.3 FPS` / `gpu_busy 24.0–25.4 ms`，Run 3 `36.6–37.9 FPS` / `gpu_busy 23.6–24.5 ms` vs 基线 `34.7–35.6 FPS` / `26.2–27.0 ms`）。

---

## 1. 现象与复现条件

- **现象**：4K DLSS Quality + HWRT ON + FG OFF 无损实测（`VICTORY_GPU_RECORD_LOSSLESS=1`）下，河岸机位画面左侧出现轴对齐矩形地形 VT 瓦片塌陷，地面瞬间退化为平坦模糊泥色低 mip，而覆盖其上的 3D 草簇保持锐利：
  - `FAR_LEFT`（`4K x=0..600, y=1040..1500`，`x≈560` 处可见锐利矩形接缝）：整段 21.5 s 持续塌陷，Sobel 锐度仅 `19–20`。
  - `T7_4`（`4K x=650..1100, y=660..1120`）：呈现 4 段反复跳变（`SHARP 10.78 s [sob 28–31]` → 单帧塌陷 `BLUR 2.32 s [sob 15–17, ×1.94]` → 短暂回弹 `SHARP 9f` → 再次塌陷 `BLUR 8.25 s`）。
- **已排除项**：在既有 8 组覆盖 41+ 开关的无损对照（`S1-SYNC`、`S2-HWRT-DLSS`、`S3A-GPU-ALL`、`S3B-OPT-FLOAT`、`S4A-TEXBACK`、`S4B-AFFINITY`、逐提交排空 GPU 的 `VICTORY_RECORD`）上，所有运行均完整复现 `FAR_LEFT` 与 `T7_4` 左侧 VT 塌陷，直接排除 GPU 同步/屏障、DLSS、HWRT、着色器优化开关、回读与线程亲和性。

---

## 2. 离线 2 帧抓帧根因铁证

使用 `diag` 构建抓取包含同帧“左侧塌陷 (`300,1200`) vs 邻近清晰 (`500,1920`)”接缝的 2 帧无损 `VICTORY_RECORD`，离线逐通道剖析地形 VT 管线：

1. **VT 反馈与图集管线**：1/16 屏反馈 UAV（`240×135 R32_UINT`）经散射与压缩后每帧向 3 张 `5808×5808 BC1_UNORM` 物理图集（484 个物理槽位）烘焙最多 25 块瓦片，并更新 `256×256 R16_UINT 6-mip` 间接表。
2. **`quad_read_guarded` 辅助通道被 `WaveActiveBallot` 清零**：
   - 全部 6 个地形 G-Buffer 像素着色器均在按像素分支内（含纹理/缓冲读写）计算 VT mip，既用于间接表采样也用于写入反馈 UAV。
   - 因分支体含内存访问，`pixel_quad_host_branches`（仅扩宽纯 ALU 分支）拒绝扩宽；`quad_read_guarded`（`crates/victory-shader/src/emit/lower.rs`）回退到 `dx.op.waveActiveBallot(true)` 检查源通道活跃性。
   - 按 Microsoft DirectX SM 6.6 规范，`WaveActiveBallot` 恒将辅助通道对应位清 0（即使四元组内全部 4 个通道——覆盖 + 辅助——同步进入该分支），导致任何含辅助通道的 2×2 四元组（三角形边缘、3D 草深度裁切孔洞、远处小三角形）被误判为源通道不活跃而回退为自身值，使 `du/dx = 0, du/dy = 0 -> log2(0) = -inf -> mip = 0`。
3. **二进制实证（`240×135 R32_UINT` 反馈纹理原始转储）**：
   - 远景地平线（`y < 60`，实际应请求 `mip 3..5`）竟产生 **`63`–`64` 个唯一 `mip 0` 瓦片请求**（仅分布于 `115`–`117` 个离散边缘像素，平均 `1.8 px/tile`），占全屏 `mip 0` 请求的 **`84.2%`**！
   - 反馈采样点每帧在 `16×16` 块内抖动，每帧命中一批新的远景伪造 `mip 0` 瓦片，即便静止视角下也持续塞满每帧 25 瓦片烘焙预算，导致近处地形瓦片被持续驱逐（间接表 `mip 0` 仅剩 `6` 块映射瓦片）。

---

## 3. 修复方案与代码审查

### 核心改动

- **`crates/victory-shader/src/emit/lower/analysis.rs`**：
  - 新增 `QuadMaskSource`（`All` / `Branch { branch, taken }` / `Fallback`）、`QuadMaskPlan` 与 `pixel_quad_mask_plan(p, st, res, order, rpo)`。
  - **SM 6.0 规范严格收敛**：仅对**顶层四元组一致分支**（`source[d] == QuadMaskSource::All`，即 `M(d) == 0b1111`）生成 `QuadReadLaneAt` 4-bit 掩码，确保每次 `QuadReadLaneAt` 均在全 4 通道活跃下执行；嵌套分叉臂、多臂合流（`a || b`）与分叉循环均安全回退至 `waveActiveBallot`；顶层分支内的收敛合流点自动恢复顶层掩码。
  - **瀑布死边静态求值**：传入 `res: &crate::resource::Resources`，收集 `res.waterfall.compares` 强制置 `true` 的 `Atom::Lane` 值，经记忆化 `eval_const_bool` 在构建区域后继表 `succ` 时剔除非宽常量分支的静态不可达死边（解锁全部 6/6 个含 bindless 瀑布自环的地形 VT 采样块），同时保留受上限保护的真实循环回边。
  - **O(1) 支配查询**：预计算支配树欧拉序区间 `(tin, tout)`，避免块×分支循环内的线性 `idom` 向上遍历。
- **`crates/victory-shader/src/emit/lower.rs`**：
  - 在 `Lower::run`（`self.s.pixel && super::quad_helper_on()`，受既有 `VICTORY_QUAD_HELPER` 与 `VICTORY_TRANSLATOR` 自动源码哈希指纹覆盖）调用 `pixel_quad_mask_plan`。
  - 在 `lower_exit` 的 `Term::CondBr(cond, t, f)` 前通过 `emit_quad_branch_masks(b, cond, taken != orig_taken)`（正确处理否定原子分支交换）为所需顶层分支发射 4 次 `quadReadLaneAt.i32` 打包为 4-bit `m_t` 与 `m_f = m_t ^ 0b1111`。
  - 在 `quad_read_guarded` 中对常量目标通道采用 2 指令快速路径 `(mask & (1 << k)) != 0`（零 `waveGetLaneIndex`、零 `waveActiveBallot`），对变化通道采用 `(mask >> pick) & 1 != 0`。
- **单元测试（`crates/victory-shader/tests/unit/emit/mod.rs`）**：
  - 新增 `quad_active_mask_replaces_wave_ballot_in_non_pure_divergent_branch_and_validates`（覆盖含副作用指令的非纯分叉分支、`dxil.dll` 校验、0 `waveActiveBallot` 与 `VICTORY_QUAD_HELPER=0` 回退）。
  - 新增 `quad_active_mask_nested_if_restores_outer_mask_and_falls_back_on_loops`（覆盖嵌套分叉回退、外层收敛合流点恢复、真实分叉循环回退，以及静态死边 `Bool::TRUE` 自环不误判为循环）。

### 独立审查（`codex exec -m gpt-6.3-astra`）

- 首轮审查检出嵌套分支下非活跃通道 `QuadReadLaneAt` 潜在污染与 O(N³) 支配查询 2 项问题；按审查意见收紧为仅顶层 `QuadMaskSource::All` 分支发射 `QuadReadLaneAt` 并改用 O(1) 欧拉序支配区间后，终审结论 **0 P0 / 0 P1**（瀑布常量折叠与顶层一致掩码发射均确认健全）。

---

## 4. 离线与实机验证结果

### 单元与静态门禁

- `cargo test --locked -p victory-shader --lib -- quad_`：**10 passed, 0 failed**。
- `cargo clippy -p victory-shader --all-targets --locked -- -D warnings`：**0 warnings**。

### 离线 2 帧回放验证

- 重译全部 `1337/1337` 个着色器，`1141/1152` 管线创建 **0 拒绝**。
- 全部 6 个地形 G-Buffer 像素着色器中 **12/12 个地形 VT 块**（6 个采样块 + 6 个反馈块）均降至 **`0` `waveActiveBallot`** 与 **`0` `waveGetLaneIndex`**。
- 反馈纹理远景（`y < 60`）伪造 `mip 0` 请求由 **`63` 块（`115` px）→ `0`（100.0% 消除）**，远景 `mip 1` 由 `21` → `1` 块（`y=59` 脊线边界），全屏唯一 VT 瓦片请求由 **`126` → `26`（5× 降低）**，单帧即可完成烘焙，近景 `7` 块实体 `mip 0` 瓦片完整保留。

### 实机全速无损验证（4K DLSS Quality + HWRT ON + FG OFF + `VICTORY_GPU_RECORD_LOSSLESS=1`，25s 静止 + 10s 左右平移）

| 轮次 | 缓存状态 | 唯一渲染帧 | `FAR_LEFT` Sobel | `T7_4` Sobel | 左侧 208 块塌陷数 | 稳态 FPS / `gpu_busy` | 非 Streamline 报错 |
|---|---|---:|---|---|---:|---|---:|
| 基线（`7661ac9c`） | 热缓存 | `1,290` 视频帧 | `19–20`（全程塌陷） | `15–31`（4 段塌陷跳变） | 持续塌陷 | `34.7–35.6` / `26.2–27.0 ms` | `0` |
| Run 1 | 首次冷译后热稳态 | `399+` 静止唯一帧 | `mean 111.0`（×5.5） | `mean 97.9`（×4.0） | **`0`** | `35.5–35.9`（峰值 `37.4`） / `22.2–25.3 ms` | `0` |
| Run 2 | 100% 热缓存 | `1,182`（800 静止 + 382 平移） | `mean 110.8` (`mj=1`) | `mean 98.3` (`mj=1`) | **`0 / 208`** | `35.2–37.3` / `24.0–25.4 ms` | `0` |
| Run 3 | 100% 热缓存 | `963`（603 静止 + 360 平移） | `mean 114.4` (`mj=1`，×5.7) | `mean 99.3` (`mj=1`) | **`0 / 208`** | **`36.6–37.9`** / **`23.6–24.5 ms`** | `0` |

- **双轮连续热缓存签收汇总（Run 2 + Run 3）**：合计 **`2,145`** 个唯一渲染帧（`1,182 + 963`），**0 次 VT 瓦片塌陷、0 画面瑕疵、0 非 Streamline 报错**；所有 6 个目标地形 VT 瓦片（`FAR_LEFT_300/200`、`T7_4`、`T8_4`、`T9_1`、`T10_2`）均锁定 `max_1f_jump = 1`，平移段左半屏平均 Sobel `99.8–100.9`。

---

## 5. 尚未解决的问题与下一步

- 地形 VT 边缘辅助通道伪造 `mip 0` 洪泛与左侧塌陷已彻底闭环，且净提升渲染性能（`+1.5` 至 `+2.3 FPS` / `-2.5 ms` `gpu_busy`，减少每帧冗余物理图集烘焙与 `waveActiveBallot` 开销）。
- 本次改动已通过单元测试、Clippy、Codex 终审、资产政策与双轮热缓存无损签收，本地提交落地。
