# 32 GiB 主机：内存试验设计

[English](en/memory-optimization-test-plan.md) · [文档目录](README.md)

某次运行在接近 29.7 GB 提交量时出现抖动。这是该机器、当时后台负载和分页设置的观察值，不是通用触发线。先按[Windows 内存诊断](windows-memory.md)记录系统余量。

## 先拆分内存归属

按时间点记录进程提交、私有工作集、文件后备页、共享和本地显存。新建资源与延迟释放的旧资源可能同时存活。分别观察首次载入、持续驾驶、切换场景和返回后的平台值。

## M1–M5

1. **M1 文件后备**：只回收已确认无活跃引用的稀疏范围，检查别名与二次读取。
2. **M2 视图**：对照同步和后台卸载，检查反复映射是否抵消节省。
3. **M3 快照**：按块记录脏区，验证跨块写入、零填充和重叠区恢复。
4. **M4 分配器**：只回收栅栏已完成的空闲分配器，记录重建延迟。
5. **M5 水位**：同时看系统余量和进程压力，为回收设上、下两条线，避免临界点来回切换。

## 判断依据

如果较低的提交量伴随更差的 P95、纹理长时间缺失或换区崩溃，撤回对应策略。先检查[历史回退 J066](journal/memory/2026-12-07-commit.md#j066)，再查[水位实验 J077](journal/memory/2026-12-09-watermarks.md#j077)。验收步骤统一见[测试分层](testing-layout.md)。

<a id="evidence"></a>

<details>
<summary>历史依据 · 仅供追溯，旧指令与预估不代表当前行为</summary>

**32 GiB 内存预算、提交悬崖（Commit Cliff）优化与三级快筛测试方案**

本文档针对 32 GiB 物理内存（`31.6 GiB` 可用物理 RAM + `24 GB` 独显 VRAM）主机在 **2560x1440 + DLAA + HWRT ON** 实机测试中暴露的**后半程 360° 视角旋转帧率骤降（`37 FPS → 20.6~21.0 FPS`，`ft_max = 123.5 ms`）**问题，结合实测日志证据与代码级根因审计，给出 5 项内存架构优化方案（`M1`~`M5`）以及**无需启动游戏、5~15 秒内完成初筛的三级离线验证体系**。

> [!IMPORTANT]
> **核心诊断结论**：旋转后半程的掉帧并非单纯的渲染负载波动，而是进程 `PrivateUsage`（Commit 提交内存）攀升至 **`28.85 ~ 29.71 GB`**、叠加 `file_cpu` 稀疏文件缓存的 **`1.26+ GiB` 僵尸页滞留**与 **`1,536 MiB` 视图上限抖动**，撞上了 32 GiB 主机的物理内存天花板，把常规的微秒级内存拷贝与视图映射拖成了百毫秒级的内核页表/文件缓存换页停顿。

---

**一、实测证据与 32 GiB 内存悬崖解剖**

在连续巡逻与第 20 秒开始的 360° 视角旋转（`opt45b` / `opt46` 等同配置实机采样）中，`perf summary` 与 `residency` 呈现出高度一致的“悬崖前 vs 悬崖后”断层：

| 观测维度 | 巡逻稳态（`t = 5s ~ 18s`） | 360° 旋转悬崖期（`t = 25s ~ 45s`） | 异常放大倍数 / 根因指向 |
|---|---|---|---|
| 平均帧率 / 最大帧耗时 | `35.1 ~ 37.3 FPS` (`ft_max = 35~47 ms`) | **`20.6 ~ 21.0 FPS`** (`ft_max = 98~123.5 ms`) | 跌破 25 ms 目标线近一倍 |
| 进程已提交内存 (`committed`) | `27,200 ~ 28,100 MB` | **`28,850 ~ 29,707 MB`** | 加上 OS / DWM / 桌面进程已突破 `31.6 GiB` 物理 RAM |
| 独显显存 (`vram_mb / budget_mb`) | `16,527 / 21,833 MB` | **`17,643 / 21,144 MB`** | 逼近 DXGI 安全预算，伴随 `1.41 ~ 1.64 GB` Shared GPU RAM |
| `cpu_submit` p50 耗时 | `19.2 ~ 20.6 ms` | **`34.7 ~ 53.5 ms`** | 主提交线程被内核内存分配/映射直接卡住 |
| `refreshes` 脏页刷新耗时 | `7.9 ~ 9.6 ms` | **`20.1 ~ 34.1 ms`** | 物理页不足触发 Standby List 抢占与软缺页延迟暴增 |
| `file_cpu` 活跃量 vs 文件分配量 | `live_mb = 980 MB` | `live_mb = 1,195 ~ 1,463 MB`，但 **`assigned_mb = 2,456 MB`**（`10` 个 Arena，`2,560 MB`） | **`> 1.26 GiB` 已释放 Shadow 的僵尸文件页滞留在系统缓存中** |
| `file_cpu` 视图驱逐与映射停顿 | `evictions = 0`, `map+unmap < 5 ms` | `evictions = 22 ~ 2,640`，**`map_ms = 159~491 ms`**，**`unmap_ms = 88~390 ms`** | 触碰 `limit_mb = 1,536` 上限，在关键线程同步执行 `Map/UnmapViewOfFile` |

**32 GiB 物理内存账本（为何 `29.7 GB` Commit 必触发悬崖）**

```mermaid
flowchart LR
    subgraph HostRAM["主机 31.6 GiB 可用物理内存"]
        Title["标题统一内存堆\n(xmem 虚拟提交 + 活跃工作集)\n~19.5 - 21.5 GiB"]
        Runtime["victory 运行时私有提交\n(Shadow::before 快照池 / D3D12 驱动 &\nCommandAllocator / 着色器缓存)\n~5.5 - 6.5 GiB"]
        FileCache["file_cpu 稀疏文件缓存\n(活跃 1.2 GiB + 僵尸滞留 1.26 GiB)\n~2.46 GiB"]
        SharedGPU["DXGI Shared GPU 系统内存\n~1.4 - 1.6 GiB"]
        OS["Windows 内核 + DWM + 后台服务\n~3.0 - 4.0 GiB"]
    end
    HostRAM -->|"总需求 32.0 ~ 35.5 GiB > 31.6 GiB"| Cliff["内核 Memory Compression / Standby 抢占 /\n页面文件 I/O -> MapViewOfFile & memcpy 暴涨 10x"]
```

---

**二、代码级根因审计与五项内存优化方案（`M1` ~ `M5`）**

**`M1`：`file_cpu` 稀疏文件打洞回收（`FSCTL_SET_ZERO_DATA`）+ 区间空闲链表复用**

- **代码位置**：`crates/victory-gpu/src/shadow/file_cpu.rs`（`ArenaPool`、`Block`、`View::drop`）。
- **根因解剖**：
  1. 每个 `Arena` 是一个 `256 MiB` 的稀疏临时文件（`FSCTL_SET_SPARSE`），但 `Block` 采用**单向递增的 bump 指针（`next`）且永不复用旧区间**（注释明确写着 *"Within a live block an old extent is never reused"*）。
  2. 只要一个 `256 MiB` Arena 里还存活着**哪怕 1 个 `64 KiB` 的长生命周期小 Shadow**，`Arc<Arena>` 引用计数就不为 0，整个文件句柄无法关闭；此前在同一 Arena 中已 `drop` 的其余 **`255.9 MiB` 脏数据簇仍被 NTFS 视为有效文件数据**，持续霸占 Windows 系统文件缓存（System File Cache / Standby RAM）！
  3. 这直接解释了实测日志中 `live_mb = 1,195 MB` 却拥有 `arenas = 10`、`assigned_mb = 2,456 MB`——**整整 `1,261 MB` 的死数据滞留在物理内存缓存中无法释放**。
- **优化设计**：
  1. **打洞归零（Hole-Punching）**：当某个 `Shadow` 释放其 `file_cpu::View` 时，对底层文件句柄的 `[offset, offset + rounded)` 区间调用 `DeviceIoControl(..., FSCTL_SET_ZERO_DATA, ...)`。由于文件已开启 `FILE_ATTRIBUTE_SPARSE_FILE`：
     - NTFS 立即回收该区间对应的底层稀疏簇，Windows 内存管理器同步作废对应的 System File Cache 物理页；
     - 该区间在逻辑上重新变为**全零状态**，天然满足新 `Shadow`“初始全零”的不变式！
  2. **按块合并空闲链表（Coalescing Extent Freelist）**：在 `Block` 内维护按偏移排序并自动合并相邻区间的空闲表 `free: Vec<(u64, u64)>`（`64 KiB` 粒度对齐）。新分配优先从现有活跃 Arena 的 `free` 表做 Best-Fit / First-Fit 分配，仅当所有 Arena 均放不下时才新建 `256 MiB` Arena。
- **预期收益**：在 360° 连续流式旋转中将 `arenas` 从 `10+` 压回 `5~6` 个，直接释放 **`1.0 ~ 1.4 GiB`** 被死页霸占的物理内存缓存，消除随时间累积的 Arena 碎片膨胀。

---

**`M2`：取消 `1,536 MiB` 视图驱逐抖动 + 异步后台卸载线程（`victory-unmap`）**

- **代码位置**：`crates/victory-gpu/src/shadow/file_cpu.rs`（`view_limit_bytes`、`Mapping::drop`、`evict_until_under`）。
- **根因解剖**：
  1. `"auto"` 模式在 64 位进程中仍把虚拟地址映射上限设为 **`1,536 MiB`**（`AUTO_CAP`）。而 1440p + HWRT 旋转时活跃 `file_cpu` 工作集恰好达到 `1,350 ~ 1,550 MiB`，导致每帧在阈值边缘疯狂触发 LRU 驱逐（单轮 `2,640` 次驱逐）。
  2. 64 位 Windows 用户态拥有 **`128 TiB` 虚拟地址空间**；保留一个 `MapViewOfFile` 虚拟视图本身**只占虚拟地址（VA）和极小的内核 VAD 节点，不增加 `MEM_COMMIT` 提交内存**（物理页由 `M1` 的稀疏簇与 Working Set 决定）。
  3. 更致命的是，`Mapping::drop` 在释放最后一个租约的线程（往往正是 `victory-submit` 或 `victory-wide` 关键路径线程）上**同步调用 `UnmapViewOfFile`**，触发内核地址空间锁与跨核 TLB Shootdown，单窗口累计吃掉 **`88 ~ 390 ms`**。
- **优化设计**：
  1. **64 位默认免驱逐（`AUTO_CAP = 0` / 高水位 `8 GiB` VA 上限）**：配合 `M1` 的物理稀疏打洞后，将默认 VA 视图上限放宽至 `8,192 MiB`（或 `0` 不限，仅在 Shadow 销毁时 unmap），彻底消灭运行期 LRU 分片锁竞争与重复 `MapViewOfFile` 开销（`evictions = 0`）。
  2. **异步卸载与打洞收割线程（`victory-unmap`）**：新建低优先级非帧核心后台线程 `victory-unmap`（绑定 `keep_off_the_frames_cores`）。当 `View::drop` / `Mapping::drop` 触发时，仅通过无锁/微秒级队列把 `(ViewPtr, Arc<Arena>, offset, rounded)` 投递给 `victory-unmap`，由后台线程顺序执行 `UnmapViewOfFile` -> `FSCTL_SET_ZERO_DATA` -> 归还 `Block::free` 区间。
- **预期收益**：关键渲染与提交线程上的 `unmap_ms` 降至 **`0.0 ms`**，`map_ms` 稳态趋近 **`0.0 ms`**，彻底拔除旋转时 `490 ms + 390 ms` 的映射毛刺。

---

**`M3`：`Shadow::before` 稀疏分块快照（替代整块 Buffer 全量 `Vec<u8>` 提交）**

- **代码位置**：`crates/victory-gpu/src/shadow.rs`（`Shadow::before`、`Shadow::writing` 第 `5105-5108` 行、`POOLED`）。
- **根因解剖**：
  - 当前每当着色器声明对某个 `Shadow` 的任意子区间 `[from, to)` 进行 UAV / GPU 写入时，`Shadow::writing` 都会执行：
    ```rust
    let total = self.len as usize;
    let snapshot = before.get_or_insert_with(|| pooled(total));
    ```
  - 即便 GPU 只写一个 `64 MiB` Loose Window 或大 Buffer 中的 **`4 KiB ~ 64 KiB` 计数器/间接参数区间**，运行时也会一次性申请**整块 `64 MiB` 的私有堆内存（`Vec<u8>`，计入进程 `PrivateUsage` / `MEM_COMMIT`）**，并在完成后滞留在全局 `POOLED` 池中！
- **优化设计**：
  1. 将 `before: Mutex<Option<Vec<u8>>>` 替换为**按 `64 KiB` 页块索引的稀疏快照表 `SparseSnapshot`**（例如 `chunks: BTreeMap<u32, Box<[u8; 65536]>>` 或紧凑页目录 `Vec<Option<Chunk64K>>`），全局共享一个带上限（如 `64 MiB`）的 `Chunk64K` 空闲池。
  2. `Shadow::writing` 仅对实际落入 `[from, to)` 声明写区间的 `64 KiB` 块分配快照页并拷贝旧值；`copy_back_with` 与 `relay_merge` 按块读取比对；`copy_back_done` 将块归还至有界池，超出池上限的直接释放回 OS。
- **预期收益**：消除大窗口/大 Buffer 局部 GPU 写带来的整块 `MEM_COMMIT` 虚高，预计直接削减 **`400 MB ~ 1.2 GiB`** 进程私有提交内存（`committed`）。

---

**`M4`：`ID3D12CommandAllocator` 峰值膨胀回收与 `HostList` 池内存感知裁剪**

- **代码位置**：`crates/victory-gpu/src/host.rs`（`HostList::allocator` 第 `8922` 行、`IDLE` 池、`sweep`）与 `crates/victory-gpu/src/list/thin.rs`（`BACKS_CAP = 512`）。
- **根因解剖**：
  - 根据 Microsoft D3D12 规范与 NVIDIA `nvwgf2umx.dll` 实现，**`ID3D12CommandAllocator::Reset()` 只重置录制游标，永不收缩其内部已分配的峰值命令缓冲内存**。
  - 每帧约有 `200~240` 个命令列表并发流转，池中常驻数百个 `HostList`（`BACKS_CAP = 512`）。一旦某次大场景切换、BLAS 构建或重度 bundle 录制把某个 `CommandAllocator` 撑大到数 MB 乃至十余 MB，该列表中驻留的驱动私有 Commit 内存将在整个进程生命周期内永久保留；几百个曾经经历过峰值的 Allocator 累加起来可暗中吞噬 **`0.5 ~ 1.5 GiB`** `PrivateUsage`。
- **优化设计**：
  1. 在 `HostList` 上记录单轮重置周期内录制的命令数/估算字节水位 `peak_cmds`（复用现有的 `title_calls` + prelude/barrier 计数）。
  2. 当列表在 fence 退休归还至 `IDLE` 池时，若某列表的历史峰值超过高水位阈值（如单列表 `> 2,048` 条底层命令或池总驻留列表数在 `limited_host_ram()` 下超过 `256`），将其旧 `ID3D12CommandAllocator` 移交 `victory-sweep` 后台线程异步 Drop，并按需替换为干净的新建轻量 Allocator。
  3. 在 `limited_host_ram()`（`<= 32 GiB` 主机）下将 `thin.rs` 的 `BACKS_CAP` 从 `512` 收紧至 `192`（足以覆盖单帧并行度而无多余滞留）。
- **预期收益**：切断 D3D12 驱动层随游玩时长单调递增的“高水位棘轮效应”，回收 **`0.5 ~ 1.2 GiB`** 驱动私有 Commit。

---

**`M5`：多级平滑水位线主动回收（替代 `29.7 GB` 悬崖式被动抖动）**

- **代码位置**：`crates/victory-gpu/src/host.rs`（`ram_idle_for` 第 `605-624` 行、`sweep`）与 `crates/victory-gpu/src/shadow.rs`（`let_go_idle` 第 `4437` 行、`trim_exact_pool`）。
- **根因解剖**：
  - 当前 `ram_idle_for` 仅看 `avail_phys < 4 GiB / < 2 GiB` 把超时从 `10,000 ms` 切到 `5,000 ms / 2,000 ms`；且 `let_go_idle` 之前在提交线程上触发。当 360° 快速旋转在 2~3 秒内涌入大量新窗口时，`2,000 ms` 的旧窗口尚未到期，进程 `committed` 已经冲上 `29.7 GB` 触发 OS 硬换页悬崖。
- **优化设计**：
  1. **引入进程 Commit + 物理可用 RAM 双指标平滑水位线**（针对 `32 GiB` 主机）：
     - **绿区（`committed < 25.5 GiB` 且 `avail_phys >= 5 GiB`）**：`idle_ms = 8,000 ms`，最大化缓存命中率；
     - **黄区（`committed >= 25.5 GiB` 或 `avail_phys < 4 GiB`）**：线性插值 `idle_ms` 从 `5,000 ms → 1,200 ms`，主动收缩 `POOLED`、`BAR_HEAPS` 空闲块与超龄 `LOOSE` 窗口；
     - **红区（`committed >= 27.0 GiB` 或 `avail_phys < 2.5 GiB`）**：唤醒 `victory-sweep` 立即按 LRU 顺序渐进裁剪 `evictable(s)` 的冷 `LOOSE` 窗口（每次上限裁剪 `256 MiB`，避免一次性全清造成下一帧重建风暴），硬性把 `committed` 锁死在 **`27.5 GiB` 安全线以下**。
  2. **彻底解耦释放开销**：`let_go_idle` 收集出的 `gone: Vec<Arc<Shadow>>` 不在提交前同步析构，而是整批移交后台线程析构（连同 `ID3D12Resource` Release 与 `M2` 的 `victory-unmap`），确保回收动作本身对帧间隔的干扰为 **`0 µs`**。

---

**三、如何快速测试与初筛？（三级验证体系，最快 5~15 秒）**

内存优化最忌讳“每次改完都要进游戏跑满 45 秒甚至数分钟等内存涨满才能看结果”。遵守仓库 `docs/testing-layout.md` 规范（所有单元测试置于 `crates/victory-gpu/tests/unit/`，不在 `src/` 内写内联测试），我们建立以下**三级快筛漏斗**：

```mermaid
flowchart TD
    Code["完成某项内存优化 (M1 ~ M5)"] --> T1["Tier 1: 确定性白盒单元测试 (< 5 秒)\ncargo test -p victory-gpu --lib\n验证打洞归零、区间合并、稀疏快照字节一致性"]
    T1 -->|通过| T2["Tier 2: 无游戏 10 秒压力与悬崖复现基准 (< 15 秒)\n① file_cpu 旋转流式抖动微基准\n② CommandAllocator 峰值回落 Commit 探针\n③ 22 GiB 内存气球 (RAM Balloon) 32G 悬崖离线复现"]
    T2 -->|"驻留内存下降 >= 1 GiB 且热线程 p99 < 0.2 ms"| T3["Tier 3: 45 秒实机确定性巡逻+360°旋转终验\n对比 committed 峰值、evictions、map/unmap_ms 与后半程 FPS"]
```

**Tier 1：`< 5 秒` 白盒正确性与零泄漏单元测试（无游戏、无 GPU 依赖）**

在 `crates/victory-gpu/tests/unit/shadow/file_cpu.rs` 与 `crates/victory-gpu/tests/unit/shadow/` 下新增 3 组快速单测：
1. **`punches_holes_and_reuses_extents_within_single_arena`（验证 `M1`）**：
   - 在单个 `256 MiB` Arena 上循环执行 10 轮“分配 32 个 `4 MiB` 视图并写入非零魔数 -> 随机保留 1 个小视图、释放其余 31 个 -> 再次分配 31 个 `4 MiB` 视图”。
   - **断言**：① 全程 `stats().arenas == 1`（旧版会膨胀到 `6+` 个 Arena、`1.5 GiB`）；② 所有复用区间读出的初始字节 **100% 为 `0`**（证明 `FSCTL_SET_ZERO_DATA` 打洞生效）；③ 通过 `GetCompressedFileSizeW` 查询底层稀疏文件实际占用的磁盘/缓存簇大小不超过活跃视图总和（证明物理簇已真正退回 NTFS，零僵尸页）。
2. **`async_unmap_reaper_never_blocks_caller_and_drains_cleanly`（验证 `M2`）**：
   - 模拟 500 次视图创建、写入与立即 `drop`，测量调用线程上 `drop` 的总耗时，并在测试末尾调用 `flush_reaper_for_test()` 验证所有句柄与 Arena 干净归零。
3. **`sparse_before_snapshot_allocates_only_touched_chunks_and_merges_exact_dwords`（验证 `M3`）**：
   - 构造一个 `64 MiB` 模拟窗口，仅声明 `[4096, 8192)` 与 `[33_554_432, 33_558_528)` 两个 `4 KiB` 写区间，并发模拟标题 CPU 写相邻 dword 与 GPU 写目标 dword。
   - **断言**：快照分配的内存仅为 `2 × 64 KiB = 128 KiB`（而非 `64 MiB`，节省 `99.8%`），且 `copy_back_with` 写回标题内存的结果与全量快照逐字节完全一致。

**一键执行命令（约 2~4 秒）**：
```powershell
cargo test --locked -p victory-gpu --lib shadow::file_cpu
```

---

**Tier 2：`5 ~ 15 秒` 无游戏微基准与“32 GiB 悬崖模拟器”（离线定量初筛）**

编写 3 个 `#[ignore = "benchmark"]` 独立微基准（使用 `--release -- --ignored --nocapture` 运行，通过 Win32 `K32GetProcessMemoryInfo` 直接读取真实的 `PrivateUsage` 与 `WorkingSetSize`）：

**1. `bench_file_cpu_rotation_churn`（复现 `opt46` 的 `2,456 MB vs 1,195 MB` 旋转流式工作集，耗时 ~6 秒）**
- **模拟负载**：先建立 `800 MiB` 常驻长生命周期小视图（模拟常驻几何/材质头，散布在各个 Arena 中），随后以 12 个工作线程并发跑 20 波“新视角涌入 `+650 MiB` -> 触摸脏页 -> 旧视角退场 `-650 MiB`”的流式循环（精确复现 360° 视角旋转）。
- **初筛通过标准**：
  - `assigned_mb / live_mb` 碎片率从旧版的 **`> 2.05x`（`2,456 / 1,195`）降至 `<= 1.15x`**；
  - `evictions == 0`；
  - 工作线程上单波 `alloc + lease + drop` 的 `p99` 耗时 **`< 0.2 ms`**（旧版触发同步 `UnmapViewOfFile` 时高达数十至数百毫秒）。

**2. `bench_d3d12_allocator_spike_and_settle`（验证 `M4` 驱动 Commit 回收，耗时 ~5 秒）**
- **模拟负载**：初始化宿主 D3D12 设备（无需游戏资产），并发录制一波 256 个超重命令列表（每个列表录制 8,000 条 dummy root-constant / barrier / copy 命令以撑大 `ID3D12CommandAllocator`），等待 GPU fence 完成后切回 120 帧常规轻量列表并触发一次 `sweep()`。
- **初筛通过标准**：对比 `sweep()` 前后的 `PROCESS_MEMORY_COUNTERS_EX::PrivateUsage`，确认峰值撑大的数百万字节/列表驱动私有 Commit 成功回落 **`>= 70%`**，且轻量帧录制耗时无退化。

**3. `bench_under_synthetic_32gb_ram_balloon`（10 秒离线复现 32 GiB 物理内存悬崖！）**
- **为什么需要它**：单独跑单元测试时进程只占几百 MB，Windows 有 `20+ GiB` 空闲物理内存，掩盖了物理 RAM 耗尽时的内核换页悬崖。
- **实现原理**：在微基准进程启动时，先根据 `GlobalMemoryStatusEx` 的 `ullAvailPhys` 动态 `VirtualAlloc(..., MEM_COMMIT, PAGE_READWRITE)` 并按 `4 KiB` 步进写满一个“内存气球（RAM Balloon）”，人为将系统剩余可用物理内存精准压到 **`2.2 GiB`**（安全留底、不触发系统死机，但与游戏跑到 `29.5 GB` Commit 时的内核压力完全等价！），随后运行上述 `#1` 流式旋转基准，并在测试结束时立即 `VirtualFree` 释放气球。
- **初筛通过标准**：在剩余 `2.2 GiB` 物理内存高压下，`M1 + M2 + M5` 组合必须保持工作集平稳不突破气球边界，单波流式切换无百毫秒级 `MapViewOfFile` / 软缺页卡顿。

**一键执行命令（约 10~15 秒）**：
```powershell
cargo test --release --locked -p victory-gpu bench_file_cpu_rotation_churn -- --ignored --nocapture
```

---

**Tier 3：45 秒实机确定性路线终验与回归门禁**

只有通过 Tier 1 + Tier 2 初筛的改动，才进入 45 秒实机巡逻 + 360° 视角旋转测试（关闭非必要桌面 GPU/内存占用进程后运行）：

1. **关键日志验收指标（对比 `opt45b` / `opt46` 基线）**：
   - `residency` 行：`committed` 全程峰值从 `29,707 MB` 降至 **`<= 27,200 MB`**（留出 `>= 2.0 ~ 2.5 GiB` 物理内存安全缓冲垫）；
   - `file_cpu` 行：`evictions = 0`，`arenas <= 6`，`assigned_mb` 与 `live_mb` 差值 `< 250 MB`，提交/工作线程上的 `map_ms + unmap_ms` 稳态趋近 **`0 ms`**；
   - `perf summary` 行（第 20~45 秒旋转区间）：`cpu_submit` p50 维持在 **`<= 20 ms`**（消除 `34.7 ~ 53.5 ms` 暴涨），`refreshes` 维持在 **`<= 10 ms`**（消除 `20 ~ 34 ms` 暴涨），末尾窗口不再出现 `20.6 FPS` 塌陷。
2. **仓库静态与编译门禁**：
   ```powershell
   cargo clippy --workspace --all-targets --locked -- -D warnings
   cargo clippy --workspace --all-targets --all-features --locked -- -D warnings
   cargo test --workspace --locked
   cargo xtask policy
   ```

---

**四、推荐分步落地顺序（按“投入产出比 & 风险隔离”排序）**

| 阶段 | 优化项 | 预计改动范围 | 预期内存 / 帧耗时收益 | 快筛验证手段 |
|---|---|---|---|---|
| **Step 1（最高优先级）** | **`M1` + `M2`**：`file_cpu` `FSCTL_SET_ZERO_DATA` 打洞 + 空闲区间合并复用 + 放宽 VA 视图上限 + `victory-unmap` 异步后台卸载 | `crates/victory-gpu/src/shadow/file_cpu.rs` + `tests/unit/shadow/file_cpu.rs` | 立即消除 **`1.26 GiB`** 僵尸文件缓存页，彻底清零旋转期 **`880 ms`** (`map_ms + unmap_ms`) 同步映射停顿 | Tier 1 单测 (`3s`) + Tier 2 `bench_file_cpu_rotation_churn` (`6s`) |
| **Step 2（高收益削峰）** | **`M3`**：`Shadow::before` `64 KiB` 稀疏分块快照替代整块 `Vec<u8>` | `crates/victory-gpu/src/shadow.rs` + `tests/unit/shadow/` | 削减 **`0.4 ~ 1.2 GiB`** 进程私有 `MEM_COMMIT` | Tier 1 稀疏写回字节一致性单测 (`3s`) |
| **Step 3（防长时膨胀）** | **`M4`**：`ID3D12CommandAllocator` 高水位追踪与 `victory-sweep` 异步重建 + `32 GiB` 下 `BACKS_CAP` 限流 | `crates/victory-gpu/src/host.rs`、`crates/victory-gpu/src/list/thin.rs` | 削减 **`0.5 ~ 1.2 GiB`** 随游玩时间单调累积的驱动私有 Commit | Tier 2 `bench_d3d12_allocator_spike_and_settle` (`5s`) |
| **Step 4（稳态兜底）** | **`M5`**：双指标（`committed` + `avail_phys`）三级平滑水位线与全异步 Shadow 析构 | `crates/victory-gpu/src/host.rs`、`crates/victory-gpu/src/shadow.rs` | 将进程 `committed` 稳态锁在 **`<= 27.0 GiB`**，防止连续多次大范围转移撞上物理内存墙 | Tier 2 `22 GiB` 内存气球测试 (`10s`) + Tier 3 45s 实机旋转终验 |

</details>
