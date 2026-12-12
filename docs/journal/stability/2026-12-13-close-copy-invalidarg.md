# `Close()` 报 `0x80070057`：跨格式 `CopyTextureRegion` 与 `placed_twins` 防护（2026-12-13）

[English](../../en/journal/stability/2026-12-13-close-copy-invalidarg.md) · [工程日志目录](../README.md) · [上一篇稳定性记录](2026-12-12-freeze.md)

## 2026-12-13-copy-close-invalidarg · 2 小时 51 分钟长玩后命令列表 `Close()` 报 `E_INVALIDARG`

- **版本与运行**：`e8bd57f5` 构建（4K + DLSS Balanced + 2x FG + HWRT，RTX 4090 D），离线长玩日志 `victory-nvidia-20261212-134226-31952.log`（连续运行 `13:42:26Z` 至 `16:33:51Z`，共 **2 小时 51 分钟**）。
- **现象与长玩显存健康度**：
  - 崩溃前显存与帧率均保持健康：`DXGI card = 19,778 / 21,700 MB`，`hwrt live_mb = 898`（`blas_arenas = 112 (28/34/50)`，`arena_free_mb = 164`，累计 `evicted_mb = 34,585`），帧率约 `30–34 FPS`（DLSS FG 显示 `60+ FPS`），全程 `0` 冻结、`0` watchdog 告警。
  - `16:33:51.218Z` 一个图形命令列表（`is_compute=false, title_calls=5323, states=14, copies=78, texture_backs=0, has_twins=false`）在 `HostList::close()` 调用 `ID3D12GraphicsCommandList::Close()` 时返回 `0x80070057 (E_INVALIDARG)`。
  - `OpRing` 捕获到紧邻崩溃前的 16 条命令全部为递增 mip 链 `CopyTexReg`：`0x1db010746e0` 的 `dst_sub=2..8 <- src_sub=3..9` 与 `0x1db01073600` 的 `dst_sub=0..8 <- src_sub=1..9`。
  - 同次日志早期（`13:43:05Z`，第 23365 行）曾触发一次 `CopyTextureRegion skipped`（`5808x5808` `BC1_UNORM` 图集，`D3D12_BOX { left: 66, top: 0, right: 132, bottom: 66 }`），且因 `ONCE.call_once` 抑制了后续跳过的日志。
- **根因定位（代码审查 + D3D12 规范核对）**：
  1. **`placed_twins` 跨格式族直接 `CopyTextureRegion`（主因）**：`crates/victory-gpu/src/resource.rs` 的 `placed_twins()` 按块字节大小匹配同地址视图（故意包含如 `BC3` 11 级纹理与同地址 `BC7` 9 级视图）。`copy_resource` 曾检查 `family(a) == family(b)` 并注释“跨族交给区域复制”，但 PC D3D12 规范同样禁止不同 typeless 格式族之间直接 `CopyTextureRegion`（如 `BC3_UNORM -> BC7_UNORM` 直接令命令列表进入 `E_INVALIDARG` 状态）。原 `list.rs` 的 `placed_twins` 循环未校验格式族、未校验 `host_box == None` 时的源尺寸上限、也未写入 `OpRing`，导致崩溃前 `OpRing` 恰好停在主复制 `CopyTexReg(0x1db01073600, 0x800000009)`。
  2. **`copy_texture_region_valid` 与 `copy_resource_compatible` 校验缺口**：
     - 未校验源/目标格式族兼容及 MSAA（`SampleDesc.Count > 1`）；
     - BC 块压缩 `D3D12_BOX` 仅校验 `left`/`top` 4 像素对齐，漏掉了 `right`/`bottom`（当 `left=0, right=66` 时会漏网）；`is_bc_format` 漏掉了 `79 (BC4_TYPELESS)`；
     - `src.kind == FOOTPRINT` 未做 `pc_format` 转换、512B 偏移/256B `RowPitch`/BC 4 像素尺寸与格式族校验；
     - `read_back` 未校验源子资源越界、MSAA、box 对齐及 footprint 格式兼容；
     - `texture::card_writes` 未在 `GetCopyableFootprints` 返回 `0` 或 `u64::MAX` 时跳过；
     - 同一宿主 `ID3D12Resource` 的跨子资源复制会因全资源状态跟踪使源子资源被覆写为 `COPY_DEST`。
- **修复与文件符号**：
  - `crates/victory-gpu/src/list.rs`：新增 `plan_copy_texture_region`、`CopyTexPlan::{Direct, BridgeThroughBuffer, Invalid}`、`concrete_copy_format`、`copy_formats_same_family`、`copy_formats_bridgeable`、`copy_texture_region_via_between`；补齐 `copy_resource_compatible` 格式族检查与 `is_bc_format` 的 `BC4_TYPELESS`；在主路径和 `placed_twins` 路径统一使用 `plan_copy_texture_region`，对同块大小跨格式族（如 `BC3 <-> BC7`）及同资源跨子资源复制通过 `HostList::between`（复用 `uav_pool` 默认堆缓冲）做无损两段 GPU 中转，并加固 `read_back`；将跳过告警从 `ONCE` 改为限流输出（前 16 次 + 每 1024 次）。
  - `crates/victory-gpu/src/host/list_ops.rs`：新增 `OP_COPY_TWIN_TEX` (`CopyTwinTex`) `OpRing` 标签。
  - `crates/victory-gpu/src/resource.rs`：开放 `PlacedFootprint` 字段为 `pub(crate)` 供校验与格式归一化。
  - `crates/victory-gpu/src/texture.rs`：`card_writes` 增加 `bytes == 0 || bytes == u64::MAX` 保护。
  - `crates/victory-gpu/tests/unit/list.rs`：新增 `plan_copy_texture_region_*` 与真实宿主 D3D12 设备的 `d3d12_cross_family_bc3_to_bc7_mip_chain_bridges_cleanly_on_host_device`（覆盖 `BC3_UNORM -> BC7_UNORM` 与 `BC3_TYPELESS -> BC7_TYPELESS` 全 9 级 mip 含 `2x2`/`1x1` 尾级）。
- **验证与实测数据**：
  - 定向单测：`cargo test --locked -p victory-gpu --lib -- list::tests::copy_texture_region list::tests::plan_copy_texture_region list::tests::d3d12_cross_family` **3 passed, 0 failed**（含真实 RTX 4090 D3D12 设备上 `BC3_UNORM -> BC7_UNORM` 与 `BC3_TYPELESS -> BC7_TYPELESS` 全 9 级 mip 链中转）。
  - 性能微基准（`--release`）：`cargo test --release --locked -p victory-gpu --lib -- list::tests::bench_copy_texture_region_plan_and_bridge --ignored --nocapture`：
    - 热路径 CPU 校验（1,000,000 次）：`tex2tex = 13.35 ns/call`（500 次/帧 = `6.677 µs`），`footprint = 15.58 ns/call`（500 次/帧 = `7.789 µs`），`cross_family = 19.53 ns/call`，无额外 GPU 命令或分配。
    - 真实 D3D12 9 级 mip 链（20 轮 = 180 级）：同族直传 `direct_rec = 0.63 µs/mip`（`close = 3.8 µs`）；跨族中转 `bridged_rec = 5.80 µs/mip`（单条 9 级链 `52.2 µs`，`close = 44.6 µs`）。
  - 静态检查：`cargo clippy -p victory-gpu --lib --tests --locked -- -D warnings` 0 警告，`cargo xtask policy --staged` 通过。
  - **限制与下一步**：以上为合成测试与微基准实测，尚未在 3 小时实机长玩中复测，长玩回归待下一轮游玩确认。

## 2026-12-13-bc-uncompressed-direct · 回归撤回修正：恢复未压缩 ↔ BC 同位宽直接复制

- **回归与现象**：提交 `fbd7da02` 后在实机运行 `victory-nvidia-20261212-165205-22912.log`（4K + DLSS Quality + 1x FG + HWRT，Grassrivers 湿地）中，`CopyTextureRegion skipped` 累计触发 **1,522,689 次**；两段 4K 录屏（`v1_5468`、`v2_5668`）均出现草丛/水面/人物正常而**地面呈现大面积轴对齐方形纯黑地形瓦片（带对角网格线）棋盘格**的严重渲染异常。
- **根因**：
  1. `fbd7da02` 的 `plan_copy_texture_region` 仅允许同 typeless 格式族或同 `(element_bytes, block_side)` 桥接，漏掉了 D3D12 规范原生支持的 **64-bit / 128-bit 未压缩 ↔ BC 块压缩直接复制**（`src_fmt=17 R32G32_UINT -> dst_fmt=71 BC1_UNORM` 的 `5808×5808` 地形虚拟纹理图集瓦片，以及 `src_fmt=3 R32G32B32A32_UINT -> dst_fmt=78 BC3_UNORM_SRGB` 的 `2048×2048` 12 级烘焙纹理）。
  2. 此外自 `625a19aa` 起，`copy_texture_region_valid` 错误地按 `dst_bc` 对 `src_box` 施加 4 像素对齐校验；而按 D3D12 规范，`src_box` 处于**源纹理坐标系**，当源是非压缩格式（`R32G32_UINT`）时 `left=66, right=132` 等非 4 倍数矩形完全合法，仅目标坐标 `(x, y)` 需 4 像素对齐且写入范围按 `4×` 换算（`66×66` 源块 = `264×264` BC1 像素）。
- **修复与验证**：
  - `crates/victory-gpu/src/list.rs`：新增 `copy_formats_bc_uncompressed_direct`（64-bit `BC1/BC4 <-> R32G32/R16G16B16A16`，128-bit `BC2/BC3/BC5/BC6H/BC7 <-> R32G32B32A32`），在 `plan_copy_texture_region` 中归为 `CopyTexPlan::Direct`（零额外中转开销），并将 `src_box` 4 像素对齐改为仅按 `src_bc` 检查、目标写入范围按 `dst_bc != src_bc` 自动 `×4` / `div_ceil(4)` 换算；`copy_resource_compatible` 同步放行 `4×` 比例的未压缩 ↔ BC 资源复制。
  - `crates/victory-gpu/tests/unit/list.rs`：在真实 RTX 4090 D3D12 设备单测 `d3d12_cross_family_bc3_to_bc7_mip_chain_bridges_cleanly_on_host_device` 中新增完整复现用例（`528×528 R32G32_UINT box={66,264,132,330} -> 5808×5808 BC1_UNORM` 与 `512×512 + 1×1 R32G32B32A32_UINT -> 2048×2048 BC3_UNORM_SRGB` 全 12 级 mip），`cargo test --locked -p victory-gpu --lib -- list::tests::copy_texture_region list::tests::plan_copy_texture_region list::tests::d3d12_cross_family` **3 passed, 0 failed**。
  - **下一步**：已离线备份本次 Grassrivers 现场存档快照（坐标、世界时间），待用户用新构建在同场景复测确认地形瓦片完全恢复正常且 `CopyTextureRegion skipped` 归零。
