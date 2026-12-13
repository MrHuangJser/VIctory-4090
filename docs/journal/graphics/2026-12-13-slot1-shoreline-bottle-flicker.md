# 2026-12-13 · 岸边混合水线透明道具批次二值闪烁排查与 `replay/play.rs` 可转型纹理修复

[English](../../en/journal/graphics/2026-12-13-slot1-shoreline-bottle-flicker.md) · [工程日志](../README.md) · [画面与着色器](../README.md#画面与着色器)

- **日期与基线**：2026-12-13，基于提交 `7661ac9c`（`main-4090`），硬件环境 4K (`3840x2160`) 实测。
- **结论摘要**：
  1. 岸边静止视角下相邻瓶类道具及其接触阴影同步二值显隐闪烁，经全套 41+ 开关二分、4 帧无损 `VICTORY_RECORD` 离线回放与全 5 条 GPU→CPU 回读通道审计，**确认根因为游戏原生 CPU 工作线程在混合水线透明实例批次上的竞态分类（非 `victory` 缺陷）**。不应对 `Pass D (mode=2)` 做侵入式绕过，以免破坏真实水下透明物体裁剪。
  2. 同步修复了 `crates/victory-gpu/src/replay/play.rs` 离线回放 `make_resources` 缺少 `ID3D12Device10::CreateCommittedResource3` 可转型格式列表导致 `R32_TYPELESS`/`R32_UINT` UAV 纹理创建 `R9G9B9E5_SHAREDEXP` SRV 时触发 `0x887A0005`（`CREATESHADERRESOURCEVIEW_INVALIDFORMAT`）设备移除的问题。

---

## 1. 现象与复现条件

- **现象**：静止镜头下，河岸垃圾堆右侧两个相邻透明道具（深色玻璃瓶与浅色塑料瓶）及其接触阴影呈**严格同帧锁步二值显隐**（整网格与接触阴影同时消失/重现；非 VT mip 模糊、非 Z-fighting、非着色器 NaN、非阴影条纹）。
- **无损复现口径**：启用 `VICTORY_GPU_RECORD_LOSSLESS=1`（`hevc_nvenc -tune lossless -rc constqp -qp 0`）在固定晴天河岸机位录制静止 15–21.5 s，按像素级精确去重统计道具区域亮度二值翻转次数（`TOTAL_FLIPS`）及每渲染帧翻转率（`flips/frame`）。
- **基线表现（`S0-BASE`，4K DLSS Quality + HWRT ON + FG OFF，14 核）**：在 171 个精确去重渲染帧内发生 83 次翻转（**`0.485 flips/frame`**，`ON = 55.6%`），1–6 阶自相关 `[+0.011, -0.030, +0.107, -0.006, -0.034, -0.089]`，呈标准 50/50 独立同分布白噪声特征；显存占用 `79%`（排除显存压力假设）。

---

## 2. 受控二分矩阵（全部无损实测）

| 实验编号 | 变量与配置 | 有效帧率 | 翻转表现 | 结论 |
|---|---|---:|---|---|
| `S0-BASE` | 默认 4K DLSS Quality + HWRT ON + FG OFF | `35–36 FPS` | `113` 翻转 / 21.5 s（精确去重 `0.485/frame`, `autocorr=+0.011`） | 100% 无损复现；79% VRAM 排除显存压力 |
| `S1-SYNC` | 关闭 10 项同步/间接/屏障/回读优化（`INDIRECT_BATCH=0`, `NARROW_BARRIERS=0`, `QUIET_WAITS=0`, `RELAY=0`, `LATE_WAIT=0`, `CARD_STEPS=0`, `WC_NO_BACK=0`, `WC_BAR=0`, `LAZY_BACK=0`, `GPU_RO_SKIP=0`） | `5.1 FPS` | `15` 翻转 / `73 uf`（`0.205/uf`, `ON=40.0%`）；`VICTORY_INDIRECT_STATS=1` 确认 `0.00` 裁剪 | 排除全部 10 项 GPU 同步/间接/回读开关 |
| `S2-HWRT-DLSS` | `VICTORY_HW_RT=0`, `VICTORY_DLSS=0`, `FRAMEGEN=0` | `39.0 FPS` | `276` 翻转 / `~553` 渲染帧（`~0.499/frame`, `ON=47.7%`） | 排除 HWRT 与 DLSS（关闭 DLSS 时域平滑后暴露原始 50/50 翻转） |
| `S3A-GPU-ALL` | 在 `S2` 上再关其余 17 项 `victory-gpu` 屏障/间接窗口/薄列表/拷贝开关（含 `INDIRECT_WINDOW=0`, `ENHANCED_BARRIERS=0`, `PURE_ENHANCED=0`, `NO_EMPTY_GLOBAL_UAV=0`, `COPIES_IN_PLACE=0`, `THIN=0`, `ASYNC_SUBMIT=0` 等） | `11.3 FPS` | `48` 翻转 / `163 uf`（`0.294/uf`, `ON=23.3%`） | 排除全部剩余 17 项 `victory-gpu` 开关 |
| `S3B-OPT-FLOAT` | 独立缓存关闭 12 项着色器优化/精度开关（`FAST_FLOAT=0`, `SHADER_OPT=0`, `EARLY_DEPTH=0`, `NAN_SCRUB=0`, `HDR_CLAMP=0`, `HEAP_CBV_RAW=0`, `TBUF_BRANCHLESS=0`, `MESH_SINGLE_EMIT=0`, `SPINE_HANDLE_CACHE=0`, `QUAD_HELPER=0`, `MINMAX_NONZERO=0`, `MED3_CLAMP=0`） | `22.9 FPS` | `113` 翻转 / `208 uf`（`0.543/uf`, `ON=64.8%`），`0` 编译失败 PSO | 排除全部 12 项着色器精度/优化开关 |
| `S3D-BIND` | 关闭 8 项描述符/绑定缓存开关 | `27 FPS` | 场景全黑失效（无效对照） | 无效实验，直接转入 `VICTORY_RECORD` 抓帧 |
| `S4A-TEXBACK` | `S2` + `VICTORY_TEXTURE_BACK=0`（0 次 `texback` 回读） | `41.6 FPS` | `307` 翻转 / `~599` 渲染帧（`~0.513/frame`, `ON=46.6%`） | 排除 `texback` 海洋高度/线性 RT 回读通道 |
| `S4B-AFFINITY` | `S2` + `VICTORY_TITLE_AFFINITY=mask:0x3`（限制游戏线程在 2 个逻辑核） | `22.2–24.5 FPS` | 精确去重 `110 / 320` 渲染帧 = **`0.344/frame`（`-5.5σ`）**，**1 阶自相关从 `+0.011` 跃升至 `+0.290`（`+5.2σ`）**，最长连续段翻倍（`ON 17` / `OFF 14`） | **决定性统计证据**：仅压缩 CPU 并发即显著改变时域粘性，静止 GPU 确定性管线不可能产生此偏移 |

---

## 3. 4 帧 `VICTORY_RECORD` 离线回放定位

在 `diag` 构建（`--profile diag --features diagnostics`）下抓取连续 4 帧（`frame-0..2 = OFF`、`frame-3 = ON`），离线回放确认 **100% 确定性复现**（`F0/F1/F2` 恒 OFF，`F3` 恒 ON），证明翻转发生在**游戏 CPU 录制命令列表之前**：

1. **混合水线实例批次**：全屏 4K ON-vs-OFF 差分显示并非仅 2 个瓶子，而是**整组 13 个岸边玻璃/瓶类道具实例**（12 个 draw，3 组材质偏移 × 4 组 LOD/部件，每实例 16 dword）原子级同步翻转。13 个实例高度横跨 **`z = -0.835 m`（水洼水下）至 `z = +0.847 m`（干沙）**（中点 `z_mid = +0.006 m`，可见塑料瓶位于 `z = +0.694 m`）。
2. **CPU 通道分桶切换**：每帧存在 5 个透明通道：
   - `Pass A`（水下折射缓冲，仅叠在水洼水深像素上）
   - `Pre-pass`（所有 4 帧始终绘制全部 14 个瓶类 draw）
   - `Pass B`（水面以上透明，`mode = 3`）与 `Pass C`（与 `Pass B` 列表一致）
   - `Pass D`（水下遮罩透明，`mode = 2`）
   - **OFF 帧（`F0/F1/F2`）**：游戏 CPU 将该 12-draw 批次派发到 **`Pass A + Pass D (mode=2)`** 并从 `Pass B + Pass C` 省略。因机位在水面上方且水下遮罩全 0，像素着色器在 `mode=2` 下无条件丢弃全部干沙像素，导致所有干沙瓶同步消失。
   - **ON 帧（`F3`）**：游戏 CPU 将完全相同的 12 个 draw（变换、几何、间接参数、材质、CBV 均一致）派发到 **`Pass B (mode=3) + Pass C`**，全部干沙瓶同步显现。
3. **全 5 条 GPU→CPU 回读通道审计（全部排除）**：
   - `texback`（`VICTORY_TEXTURE_BACK`）：`S4A` 实测关闭后仍以 `~0.513/frame` 翻转。
   - UAV 写回缓冲（`Shadow::card_merge`/`land_card`/`copy_back`）：`S1-SYNC` 及逐提交排空 GPU 的 `VICTORY_RECORD` 均仍翻转；深度金字塔仅写 GPU 纹理。
   - 显式 `CopyTextureRegion` 回读：抓帧中仅存在 `5x1`/`1x1` 自动曝光测光。
   - `write32`/`write64` 与 `ResolveQueryData`：抓帧中 `0` 次遮挡查询（全部 711 次均为 `TIMESTAMP`）。
   - 缓冲间拷贝：经通道 2 或提交期 CPU 拷贝，已覆盖于 `S1-SYNC`。
4. **结论与取舍**：
   - 确认这是游戏引擎自身并行 CPU 工作线程对混合水线实例批次（横跨水下与干沙）的水上/水下分桶竞态，属于原生标题行为而非 `victory` 模拟缺陷。
   - **明确不做 `Pass D (mode=2)` 强行绕过**：真实水下透明物体依赖 `mode=2` 裁剪；强行放行会导致水下道具透出水面渲染错误。

---

## 4. 顺带修复：`replay/play.rs` 可转型 `R32` 纹理创建

- **问题**：在线运行时（`crates/victory-gpu/src/resource.rs`）通过 `ID3D12Device10::CreateCommittedResource3` 为 `R32_TYPELESS (39)` 与 `R32_UINT (42)` 非深度单采样 UAV 纹理附带 `R9G9B9E5_SHAREDEXP` 可转型格式列表；但离线回放 `crates/victory-gpu/src/replay/play.rs` (`make_resources`) 仅调用 `CreateCommittedResource`，导致 `make_descriptors` 创建 `R9G9B9E5_SHAREDEXP` SRV 时触发 D3D12 `STATE_CREATION ERROR #28: CREATESHADERRESOURCEVIEW_INVALIDFORMAT` 与 `0x887A0005` 设备移除。
- **修复**：在 `crates/victory-gpu/src/replay/play.rs` 的 `make_resources` 中，对满足相同条件的 `Place::Committed` 与 `Place::BackBuffer` 纹理优先尝试 `ID3D12Device10::CreateCommittedResource3`（`D3D12_BARRIER_LAYOUT_COMMON` + 对应 `pCastableFormats`），失败时回退至原有 `CreateCommittedResource`。
- **验证命令与结果**：
  - `cargo clippy -p victory-gpu --all-targets --features diagnostics --locked -- -D warnings`：0 警告通过。
  - `cargo test -p victory-gpu --lib --locked`：全部通过。
  - 实测使用修复后的 `diag` 构建对 4 帧无损抓帧执行离线 `victory replay`，成功完成全部 66,149 个资源与 655,750 组描述符重建及逐像素分析，不再触发 `0x887A0005`。

---

## 5. 后续建议

- 岸边混合水线道具闪烁已闭环归档，无需进一步代码改动。
- 如未来再次使用 `VICTORY_RECORD` 抓取依赖 `CreateCommittedResource3` 的帧并需要保留初始显存内容，可在 `crates/victory-gpu/src/replay/record.rs` 中将 `ID3D12Device10_Vtbl.CreateCommittedResource3` 从 `device_rest` 移出并正式挂钩。
