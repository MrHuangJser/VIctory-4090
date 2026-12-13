# 2026-12-13 · HWRT `RayQuery` 负 `TMin` 钳制与纯整数次正规数区间排序加固

[English](../../en/journal/graphics/2026-12-13-rayquery-negative-tmin-subnormal-order.md) · [工程日志](../README.md) · [画面与着色器](../README.md#画面与着色器)

- **日期与基线**：2026-12-13，基于提交 `126c34ee`（分支 `rayquery-tmin-fix`），代码审查 + 合成 DXIL IR / `dxil.dll` 校验 + 宿主硬件 GPU 与 WARP 全 binary32 矩阵执行测试（本次在独立 `share` 工作区未运行游戏实机录屏，留待主干合流后统一复核）。
- **外部规范参考**：[Microsoft DirectX-Specs — DXR 1.1 Ray Extents](https://microsoft.github.io/DirectX-Specs/d3d/Raytracing.html#ray-extents)（要求 `0.0 <= TMin <= TMax`、两端点无 `NaN`，允许有序 `+Inf`，且自定义过程几何体在 `TMin == TMax` 时使用闭区间）。
- **结论摘要**：
  1. 定位并修复了 `crates/victory-shader/src/emit/rayquery.rs` 中 `Lower::sanitize_ray_desc` 的三类 DXR 1.1 边界缺陷：① 动态 `TMin < 0.0`（如光线起点偏移减法、浮点舍入或负哨兵值）被 `fcmp oge(tmin, 0.0)` 误判为非法光线丢弃，违背 Xbox RDNA2 `image_bvh[64]_intersect_ray` 无硬件 `tmin` 操作数、有效命中区间恒为 `[0.0, tmax)` 的原生语义；② 浮点比较 `OGE`/`OLE` 在 GPU 次正规数冲零（FTZ）下会把 `(-subnormal, >= 0)`、`(+0.0, -subnormal)`、`(+subnormal, +0.0)` 与 `(+sub_hi, +sub_lo)` 误放行，将负 `TMin` 或 `TMin > TMax` 传入 `TraceRayInline`（DXR 1.1 未定义行为）；③ `-0.0`（`0x8000_0000`）未规范化为 `+0.0`，且 `(+Inf, +Inf)` 被 `tv_fin` 误拒。
  2. 没有直接照搬社区补丁（其保留了在 `nnan`/驱动快数折叠下会把 `+qNaN` 放行进 `SLE` 的 `fcmp ord`，且未规范化 `TMax = -0.0`、缺少 `origin`/`dir` 有限性与非零方向检查），而是在 `emit_sanitize_ray_desc` 实现**零 `fcmp`、零 `FMax`、抗 FTZ 且抗 `VICTORY_FAST_FLOAT`（`0xbc` / `0x1ff`）的纯整数位级校验与规范化**，同时保留 `TMin::Zero` 快速路径（较基线少 1 条 ALU 指令并消除全部 `fcmp` 及冗余浮点位转换）。
  3. 新增 4 组纯外部化单元测试（`crates/victory-shader/tests/unit/emit/rayquery.rs`），覆盖 `TMin::Zero` 与 `TMin::Value` 的 0 `fcmp` / 0 `binary.f32` IR 断言与 `dxil.dll` 校验、`opt.rs` 常量折叠、50 组 IEEE-754 binary32 边界矩阵在硬件 GPU 与 WARP 上的实跑核对，以及 `VICTORY_FAST_FLOAT=0` / `0xbc` / `0x1ff` 位级与运行期一致性。

---

## 1. 现象、复现条件与 RDNA2 对照语义

- **触发条件**（代码审查与合成着色器复现）：开启 `VICTORY_HW_RT=1` 时，由 `rayquery.rs` 提升为 SM 6.6 `RayQuery` 的 BVH 遍历循环，其 `TMin`（`TMin::Zero` 或循环不变量寄存器 `TMin::Value(tv)`）或 `TMax` 落入负有限值、`±0.0`、`±subnormal`、`±Inf` 或 `±qNaN/±sNaN`。
- **Xbox RDNA2 原生语义核查**（`crates/victory-shader/src/bvh.rs:89-95, 206, 267`、`crates/victory-shader/src/emit/intersect.rs:566-569, 717-724`、`crates/victory-shader/src/emit/rayquery.rs:2908-2963`）：
  - RDNA2 硬件指令 `image_bvh_intersect_ray` / `image_bvh64_intersect_ray` **不含 `tmin` 操作数**：包围盒平板测试执行 `leave >= max(enter, 0.0) && enter < ray.extent`，三角形测试强制要求 `t = t_num / det >= 0.0`（否则返回 `MISS = [+Inf, 1.0, 0.0, 0.0]`），着色器随后在命中块比较 `t >= tmin && t < tmax`。
  - 因此在主机硬件上，任意非 `NaN` 的 `tmin <= 0.0`（含 `-finite`、`-0.0`、`-subnormal`、`-Inf`）配合 `tmax >= 0.0` 时，真实有效命中区间精确等于 `[0.0, tmax)`——将非 `NaN` 负 `TMin` 钳制到 `+0.0`（`0x0000_0000`）完全等价于 RDNA2 原生行为；而任意 `tmax < 0.0`（`-subnormal`、`-finite`、`-Inf`）或任一端点 `NaN` 均不可能命中，拒绝该光线同样精确等价。
- **假设与已排除方案**：
  - **排除 `FMax(tmin, 0.0)`**：部分驱动将 DXIL `FMax(0.0, -0.0)` 降级为保留源符号位的指令，可能传出 `-0.0`；且 `FMax(NaN, 0.0)` 按 IEEE `maxNum` 返回 `0.0`，若 `fcmp ord` 被快数折叠即会漏放 `NaN`。
  - **排除 `fcmp ord` + `fcmp ogt`/`ole`**：浮点比较受 GPU 次正规数 FTZ 影响（`OLE(+subnormal, +0.0)` 冲零后得 `true`，传出 `TMin > TMax`），且 `fcmp ord` 在 `VICTORY_FAST_FLOAT` 启用 `BINOP_FAST`（`nnan`）或驱动后端快数折叠时失效。
  - **排除将 `TMin == TMax` 视作空光线丢弃**：按 DXR 1.1 规范，`0.0 <= TMin <= TMax` 合法，未设置 `RAY_FLAG_SKIP_PROCEDURAL_PRIMITIVES` 的查询对过程 AABB 采用闭区间 `[TMin, TMax]`，故保留无符号闭区间比较 `IULE`。

---

## 2. 文件、符号与纯整数实现

- **`crates/victory-shader/src/emit/rayquery.rs`**：
  - 新增纯辅助函数 `emit_sanitize_ray_desc`，并由 `Lower::sanitize_ray_desc` 委托调用；`Lower::emit_ray_query` 移除进入 `sanitize_ray_desc` 前对 `tmax_i32` 和 `TMin::Value(v)` 的冗余 `self.as_float(...)` 位转换。
  - **端点处理逻辑（0 `fcmp`、0 `FMax`）**：
    - `TMax`：`max_key = select(tmax_i32 == 0x8000_0000, 0, tmax_i32)` 将 `-0.0` 规范化为 `+0.0`；随后单条无符号比较 `max_ok = IULE(max_key, 0x7F80_0000)` 精确放行 `{+0.0, 规范化后的 -0.0, +subnormal, +normal, +Inf}`，同时拒绝全部 `±sNaN/±qNaN`、`-subnormal`、`-normal` 与 `-Inf`。
    - `TMin::Zero`（`tmin_i32 = None`）快速路径：`safe_tmin` 直接取常量 `+0.0`（5 条整数 ALU + 1 条 `bitcast`，较基线少 1 条 ALU 且 0 `fcmp`）。
    - `TMin::Value(tv)`（`tmin_i32 = Some(tv)`）：`min_not_nan = IULE(tv & 0x7FFF_FFFF, 0x7F80_0000)` 排除全部 `±sNaN/±qNaN`；`clamped_tmin_i32 = select(IULE(tv, 0x7F80_0000), tv, 0)` 将 `-finite`、`-0.0`、`-subnormal`、`-Inf` 统一钳制为 `+0.0` 并原样保留 `+subnormal`、`+normal` 与 `+Inf`；因 `clamped_tmin_i32` 与合法 `max_key` 均落在 `0x0000_0000..=0x7F80_0000`，无符号整数序与 IEEE-754 实数序（含全部次正规数与 `+Inf`）严格一致，`in_order = IULE(clamped_tmin_i32, max_key)` 精确判定区间有序性。
    - 保留 `origin`/`dir` 的整数 `finite`（`(bits & 0x7FFF_FFFF) < 0x7F80_0000`）与非零方向 `dir_nz` 检查；非法光线在 `!can_skip_invalid` 路径仍退化为安全哑光线（`mask = 0, origin = (0,0,0), dir = (0,0,1), tmin = tmax = +0.0`），且未命中时 `CommittedRayT` 继续通过 `done_blk` `select`（`L7544`）与 `ray_merge_blk` PHI（`L7641`）保留原始 `tmax_i32`。
  - **`opt.rs` 与缓存指纹核查**：`crates/victory-shader/src/emit/bitcode/opt.rs`（`f32_abs_of` `L2718-2746`、`Op::Cmp` `L3247-3289`）仅在跨全部 `2^32` 位模式静态证明 `F_NONNEG | F_FINITE` 时折叠无符号比较，编译期常量自动折叠而动态 `NaN`/次正规数守卫绝不被消除；源码变更自动更新 `VICTORY_SHADER_SOURCE_HASH` 与 `VICTORY_TRANSLATOR`。
- **`crates/victory-shader/src/emit/bitcode.rs`**：
  - 新增 `#[cfg(test)] pub(super) fn has_float_cmp(&self) -> bool` 测试探针，供白盒单测直接校验可达块内 0 `fcmp`。
- **`crates/victory-shader/tests/unit/emit/rayquery.rs`**：
  - `sanitize_ray_desc_emits_zero_fcmp_zero_fmax_and_validates_for_both_tmin_paths`
  - `sanitize_ray_desc_constant_folds_cleanly_in_opt`
  - `sanitize_ray_desc_binary32_matrix_on_gpu_and_warp`
  - `sanitize_ray_desc_fast_float_prod_and_all_parity`

---

## 3. 命令与实际结果

- `cargo clippy -p victory-shader --all-targets --locked -- -D warnings`：**0 warnings**。
- `cargo test --locked -p victory-shader --lib -- rayquery`：**全部通过**（含 `dxil.dll` 校验、硬件 GPU + WARP 上 `TMin::Zero` / `TMin::Value` × 50 组 binary32 边界矩阵及 `VICTORY_FAST_FLOAT=0` / `0xbc` / `0x1ff` 一致性核对）。
- `cargo xtask policy --staged`：**0 violations**。

---

## 4. 回归与撤回、尚未解决的问题与下一步

- **回归与撤回**：无撤回。`TMin::Zero` 路径净省 1 条 ALU 指令并移除 `fcmp`；修改 `victory-shader` 源码会按预期触发一次常规着色器缓存重译。
- **尚未解决的问题与下一步**：待主干合流其他并行修复分支后，在实机 HWRT 场景下统一完成热缓存回归验证。
