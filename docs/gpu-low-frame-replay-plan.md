# GPU 慢帧：定位、回放与验收

[English](en/gpu-low-frame-replay-plan.md) · [文档目录](README.md)

先问帧是“卡在显卡上”还是“显卡在等工作”。只在 GPU 持续忙且重现稳定时用单帧回放评估 GPU 优化。

## 选取同一事件

从日志定位转向或流送窗口，对齐 GPU 时间、提交时间和空闲。只用帧号跨进程匹配会受加载速度影响；优先用相对时刻和固定动作，在仓库外通过 `go` 标记触发。录制语义见[单帧回放](replay.md)。

## 五条试验线

- **G1**：在逐位等价前提下比较翻译后的寄存器压力和资源索引循环。
- **G2**：检查合并屏障前后的同步域、访问类型和布局，不能只看屏障数。
- **G3**：单独量化同步、比较和间接参数限幅；跳过工作只估算理论上限。
- **G4**：按每帧重复读取字节数筛选显存晋升对象，记录预算不足时的回退。
- **G5**：批处理 BLAS/TLAS 构建屏障，必须保持实例引用和提交次序。

## 对照和退出条件

固定同一捕获，交替两个翻译输出，保留 `--compare` 的首个差异。历史目标是把旋转峰值从约 23 ms 降到 18 ms 以内，不是实测承诺。最后按[研究指南](ai-research-guide.md)复查全速画面和帧时间。

<a id="evidence"></a>

<details>
<summary>历史依据 · 仅供追溯，旧指令与预估不代表当前行为</summary>

**基于日志定位旋转 Low 帧的 GPU 帧间隔深度优化与秒级离线测试方案**

**1. 核心思路：从“3~5 分钟盲跑整局游戏”切换到“日志精确定位 + 15 秒离线 A/B 闭环”**

在 `2560x1440` 原生 DLAA + 硬件光追（HWRT）基准测试中，完整跑一轮“启动 → 菜单 → 站定 → 跳走 → 360° 顺/逆时针旋转 → 录屏分析”需要 `3 ~ 5 分钟`（若修改了 `victory-shader` 并全量运行 `victory preload` 预编译 2.5 万个着色器与 5,200+ 条管线，则单轮验证长达 `10 ~ 15 分钟`）。

仓库内置的帧录制与离线重放系统（`crates/victory-gpu/src/replay`、`apps/victory/src/replay.rs`、`docs/replay.md`）配合确定性输入回放日志，可以将 **GPU 帧间隔（`gpu_busy_ms`）的瓶颈摸底、着色器编译器迭代、屏障归并验证** 全部压缩到 **10 ~ 20 秒的免启动游戏闭环** 中：

```mermaid
flowchart LR
    A["1. 解析既有跑测日志\n区分真 GPU Low 帧 vs 纯 CPU 卡顿"] --> B["2. 计算相对触发时刻 Δt_gpu_peak\n用 diag 构建 + go 触发器精准抓帧"]
    B --> C["3. 1 分钟离线天花板摸底\nreplay --merge-barriers / --skip-hash-passes\n/ --buffers vram / --timing detailed"]
    C --> D["4. 针对高收益项改代码\n(victory-shader / list / host / hwrt)"]
    D --> E["5. 15 秒离线交替 A/B 测速与像素比对\nreplay --retranslate + --compare --shaders-b"]
    E -->|"降幅 < 0.3 ms 或像素不一致"| D
    E -->|"确认稳赚 ≥ 0.5 ms 且图像一致"| F["6. 全量 preload + 真机 45s 终验\n+ 双跑测闪烁/视觉 QA 双签"]
```

---

**2. 第一阶段：通过日志精准锁定 360° 旋转 GPU Low 帧并抓帧**

**2.1 区分“真 GPU 重负载 Low 帧”与“CPU 流式阻塞假象”**

在 360° 旋转阶段，每秒输出的 `perf summary` 与 `cardmeter` 会同时出现两类掉帧，**抓帧前必须在日志里严格区分，绝不能抓错目标**：

| 掉帧类型 | 日志典型特征（`perf summary` + `cardmeter`） | 是否适合作为 GPU 优化抓帧目标 |
| :--- | :--- | :---: |
| **CPU 流式卡顿帧** | `fps=22~24`，`cpu_submit_ms=26~35 ms`，`refreshes_ms=14~22 ms`，但 **`gpu_busy_ms=15~19 ms`**，`gpu_util_pct=40~55%`，`bottleneck="cpu_submit"` | **否**（此时显卡大量时间处于空转等 CPU 状态，抓下来 GPU 负载反而偏轻） |
| **真 GPU 旋转峰值帧** | 镜头扫过开阔主干道、远景多层建筑/植被与密集车流光追交汇视角时：**`gpu_busy_ms=24.5 ~ 27.8 ms`**（Wave 4C-1 后约 `22.5 ~ 24.5 ms`），`cardmeter` 中 `title lists + card_sync + card_compare` 总和处于全局最高峰 | **是（唯一正确目标）** —— 把这一帧的 `gpu_busy_ms` 压进 `≤ 18~19 ms`，全路线 GPU 就不再有任何低于 45~50 FPS 的死角 |

**2.2 为什么必须用“相对游戏起点秒数 + `go` 文件触发”，而不能直接抄旧日志的 `f<帧号>`**

这是一个极易踩坑的关键细节（参见 `docs/replay.md` 第 21~39 行）：
1. **开启 `VICTORY_RECORD` 后单帧会变慢 `3 ~ 10 ms`**：因为录制器从 `D3D12CreateDevice` 起就要拦截并追踪资源创建、描述符槽位状态与纹理状态转换。
2. **输入回放（`VICTORY_INPUT_REPLAY`）是按真实墙钟时间（Wall-Clock Seconds）推进视角角度的**：
   - 假设正常跑测（~33 FPS）在旋转第 `17.5 秒`（累计第 `f13200` 帧）扫到最重街口视角；
   - 开启 `VICTORY_RECORD` 后帧率降到 ~25 FPS，第 `17.5 秒` 时累计帧号只有约 `f12850`！如果设置 `VICTORY_RECORD_AT=f13200`，触发时角色早已转完一圈停在原地，**完全错失最重旋转视角**。
3. **精准对齐公式（墙钟锚点法）**：
   从任意一份干净基线日志（如 `opt24` 或 `opt42`）与对应的 `spawn_utc.txt`（角色落地进入实时操控的 UTC 时间戳 $T_{\text{spawn}}$）计算：
   $$\Delta t_{\text{trigger}} = (T_{\text{gpu\_peak}} - T_{\text{spawn}}) - 0.35\text{ s}$$
   - 其中 $T_{\text{gpu\_peak}}$ 是日志中 **`gpu_busy_ms` 最高且 `cardmeter` 最大的那一秒** 的日志时间戳；
   - 减去 `0.35 s` 提前量：因为录制器被触发后，需要先武装（arm）录制接下来几个完整帧的命令列表，随后才正式捕获下一帧（`docs/replay.md:21-24`）。

**2.3 自动化精准抓帧步骤与日志提取脚本**

1. **从既有日志自动算出最佳触发秒数 $\Delta t_{\text{trigger}}$**（只读解析脚本模板）：
   ```python
   import datetime, pathlib, re, sys

   log_path = pathlib.Path(sys.argv[1])
   spawn_ts = datetime.datetime.fromisoformat(
       pathlib.Path(sys.argv[2]).read_text().strip().replace("Z", "+00:00")
   )
   peaks = []
   for line in log_path.read_text(encoding="utf-8", errors="ignore").splitlines():
       if "perf summary" not in line:
           continue
       ts_m = re.match(r"^(\S+)\s+INFO", line)
       gm = re.search(r"fps=([\d.]+).*cpu_submit_ms=([\d.]+).*gpu_busy_ms=([\d.]+)", line)
       if ts_m and gm:
           ts = datetime.datetime.fromisoformat(ts_m.group(1).replace("Z", "+00:00"))
           dt = (ts - spawn_ts).total_seconds()
           if dt >= 12.0:  # 12s 以后进入路边 360° 旋转区间
               fps, sub, gpu = map(float, gm.groups())
               peaks.append((gpu, dt, fps, sub, ts_m.group(1)))
   peaks.sort(reverse=True)
   for gpu, dt, fps, sub, raw_ts in peaks[:5]:
       print(f"gpu_busy={gpu:.2f}ms | dt_from_spawn={dt:.2f}s (trigger={dt-0.35:.2f}s) | fps={fps:.1f} sub={sub:.1f} | {raw_ts}")
   ```

2. **编译 `diag` 版本并执行单次精准抓帧**（捕获目录严格放在仓库外 `<off-repo-capture-root>`）：
   ```powershell
   cargo build --locked --profile diag -p victory --features diagnostics
   ```
   - 运行环境变量：
     - `VICTORY_RECORD=<off-repo-capture-root>\rot-peak`
     - `VICTORY_RECORD_FRAMES=1`（**32 GB 物理内存机器建议设为 `1`**：单帧捕获约占 9 GB 磁盘与 1 GB+ 回读暂存内存，`=1` 最稳妥不触发系统分页；若需覆盖前后帧可分两次微调 $\pm 0.3\text{ s}$ 抓取）
     - 不设 `VICTORY_RECORD_AT`（保持默认 `Trigger` 模式）
   - 启动脚本在写入 `spawn_utc` 后精确 `Start-Sleep -Milliseconds ($dt_trigger * 1000)`，立即创建触发文件：
     ```powershell
     New-Item -ItemType File -Path "<off-repo-capture-root>\rot-peak\go" -Force | Out-Null
     ```
   - 等待日志打印 `frame recorder: the frame is captured` 且目录内生成 `capture-0\frame.bin` 后正常退出进程。

3. **抓帧质量必检三项**：
   - 检查 `capture-0\notes.txt`：确认没有 Direct 渲染列表显示“未录制”（若极个别跨帧复用列表未录到，加 `VICTORY_RECORD_ALWAYS=1` 重抓一次）；
   - 跑一次基准重放生成 `replay.png`：确认画面视角确实正对旋转最复杂的街口/远景车流，且与原画面一致；
   - 记录基准 GPU 帧耗时（锁频模式 `--awake`）。

---

**3. 第二阶段：不改一行代码，1 分钟摸清 GPU 各分项提速天花板**

拿到 `<capture-dir>` 后，先确保桌面无其他重负载 GPU 进程（`nvidia-smi` 空载占用率 `0%`），用 `--awake`（锁定显卡高频，防止帧间降频噪声）跑完以下 **6 组正交探针实验**（每组约 10 秒）：

| 探针编号 | 离线重放命令（均不启动游戏） | 直接测出的物理天花板 | 立项阈值 |
| :---: | :--- | :--- | :--- |
| **P0** | `target\diag\victory.exe replay <capture-dir> --awake --loops 15 --timing detailed --top 35` | 拿到该旋转重帧的 **精确 GPU 总毫秒数、每条列表耗时、以及 Top-35 最贵管线（含 blake3 哈希）** | 建立基准 |
| **P1** | `target\diag\victory.exe replay <capture-dir> --awake --loops 20 --compare --merge-barriers` | **相邻无工作屏障合并** 可立省的真实 GPU 毫秒数 | 省 `≥ 0.25 ms` 即落地 G2.1 |
| **P2** | `target\diag\victory.exe replay <capture-dir> --awake --loops 20 --compare --no-barriers` | 全帧 **UAV / Enhanced Barrier 排空 L1→L2 与停顿 SM 的总税额上限**（上限高说明细化屏障作用域极有价值） | 上限 `≥ 1.0 ms` 即深挖 G2.2 |
| **P3** | `target\diag\victory.exe replay <capture-dir> --awake --loops 20 --compare --skip-hash-passes` | 宿主 `CARD_COMPARE` / `card_sync` **哈希回比计算列表的总 GPU 开销** | 省 `≥ 0.40 ms` 即落地 G3.1 |
| **P4** | `target\diag\victory.exe replay <capture-dir> --awake --loops 20 --compare --batch-clamps`（及 `--skip-clamps`） | **间接绘制参数 Clamp 计算与附属屏障** 的总 GPU 开销 | 省 `≥ 0.30 ms` 即落地 G3.2 |
| **P5** | `target\diag\victory.exe replay <capture-dir> --awake --loops 20 --compare --buffers vram --only-buffers seen=Combined` | 被放在 ReBAR (`GPU_UPLOAD`) / 系统内存中的缓冲因 **PCIe 带宽（25 GB/s vs 显存 1008 GB/s）拖慢重度 Shader 读取的损失** | 省 `≥ 0.40 ms` 即落地 G4 |

> [!TIP]
> 如果 24 GB 显存在同时驻留抓帧原始缓冲与循环恢复副本时吃紧，可在纯测速探针中附加 `--no-restore`（不做每轮写回恢复，仅测吞吐）；做图像正确性比对（`replay.png`）时去掉 `--no-restore`。

---

**4. 第三阶段：五大 GPU 帧间隔优化方案（目标将旋转峰值从 `~23 ms` 压至 `≤ 18 ms`）**

**4.1 方向 G1：`victory-shader` 全局无损（Bit-Exact）降寄存器压与消瀑布循环**

`p02-gpu-prof` 已证实全帧 GPU 耗时分散在 `1,715` 条管线长尾中（Top-35 仅占约 `28%`，其余 `72%` 分布在 1,680+ 条着色器中）。因此全局编译器后端优化收益远高于单修某一条 Shader。

> [!WARNING]
> **严守两条已知红线**：
> 1. **禁止引入 `mesh_alloc_counts` 动态分支**（`opt02` 已实测在 Ada 架构上给 2,000+ 个 Mesh Shader 增加发散分支会导致 `+0.71 ms` 负优化）；
> 2. **禁止放宽 `VICTORY_FAST_FLOAT` 超过生产默认值 `188`**（避免毛发/肢体涂抹或高光黑斑退化）。

1. **G1.1 `mul_hi` 原生 32 位双输出指令替换（消除伪 `INT64` 寄存器翻倍）**
   - **目标位置**：`crates/victory-shader/src/emit/lower.rs`（`Lower::mul_hi`，处理 `v_mul_hi_u32` / `v_mul_hi_i32` / `v_mul_hi_*24`）。
   - **现状问题**：当前先 `ZExt`/`SExt` 到 `i64`，做 64 位乘法后 `LShr 32` 再 `Trunc` 回 `i32`，并强制打上 `flags::INT64`。在 NVIDIA 驱动编译中，64 位整数运算会拆成多条 IADD3/IMAD 指令并增加寄存器生命周期压力。
   - **改造方案**：直接发射 DXIL `dx.op.binaryWithTwoOutputs.i32`（`UMul` opcode `37` / `IMul` opcode `38`，返回 `dx.types.twoi32 { i32 hi, i32 lo }`），用 `ExtractValue(..., 0)` 提取高 32 位 `hi`，**不置位 `flags::INT64`**。
2. **G1.2 增强 `createHandleFromHeap` 波内一致性（Wave-Uniformity）传播，拆掉 NVIDIA Waterfall 循环**
   - **目标位置**：`crates/victory-shader/src/emit/bitcode/opt.rs`（波一致性分析 pass）与 `crates/victory-shader/src/emit/shader.rs`。
   - **现状问题**：只要动态描述符索引没被静态证明为波内一致（wave-uniform），`createHandleFromHeap` 的 `nonUniform` 参数就保持 `true`。在 NVIDIA Ada 上，`nonUniform=true` 会迫使后端围绕纹理采样/缓冲加载生成 `VOTE.ANY + SHFL + ISETP + BRA` 瀑布循环（当波内所有线程其实读同一个 SGPR 材质槽但经过了 `phi`、常量表加载或 `readFirstLane` / 位移掩码组合时白白多跑一圈循环）。
   - **改造方案**：在 `opt.rs` 的一致性数据流不动点迭代中，将 `readFirstLane` 输出、仅依赖波一致输入的 `select`/`phi`、标量常量缓冲加载（`cbufferLoadLegacy`）及全部二元算术/位运算纳入 `Uniform` 集合，最大化将安全句柄降级为 `nonUniform = false`。
3. **G1.3 GFX10 软件 IEEE 浮点除法宏无损折叠与常量移位漏斗精简**
   - **目标位置**：`crates/victory-shader/src/emit/lower.rs`（`v_div_scale_f32` / `v_rcp_f32` / `v_div_fmas_f32` / `v_div_fixup_f32` 与 `v_alignbit_b32` / `v_alignbyte_b32`）。
   - **改造方案**：
     - 对 `v_alignbit_b32` / `v_alignbyte_b32` 当移位量为编译期非零常量 `1..=31` 时，省去 `sh == 0` 的动态 `icmp + select` 防溢出分支，直接发射 2 条移位 + 1 条 `Or`；
     - 在 IR/Lowering 层匹配标准 RDNA2 4 指令 IEEE 除法宏序列，确认中间 `v_div_scale` / `v_rcp` 无外部旁路读取时，折叠为单条严格 IEEE `Bin::SDiv`（无 `ALLOW_RECIPROCAL` 快数学标志，并在 `0.0 / 0.0` 等边界保持规范 qNaN，必须 100% 通过 `valu_div_f32_sequence_executes_on_gpu` 真机测试）。
4. **G1.4 Top-10 热点计算/光追着色器定向剖析（`--dump` 反查）**
   - 对 **P0** 跑出的旋转帧 Top-10 管线（如 `48426bae580a080c`、`be6ce5d849d51127`、`8bbcbda6008eaa37`、以及 Top Mesh+Pixel 组合），使用 `victory replay <capture-dir> --dump <hash>` 导出优化前后 DXIL：
   - 重点检查是否存在：① 可进一步窄化为 `GroupMemoryBarrier`（`1 | 8`）的保守 `UAVFenceGlobal`（`MEMBAR.GL` 在 Ada 上每次排空耗时 200~400 周期）；② `emit/rayquery.rs` 遍历循环内可外提的循环不变量或冗余 `RayQuery` 状态查询。

**4.2 方向 G2：D3D12 Enhanced Barrier 延迟合并与同步域精准窄化**

- **目标位置**：`crates/victory-gpu/src/list.rs`、`crates/victory-gpu/src/host.rs`（依据探针 **P1 / P2** 实测收益推进）
- **改造方案**：
  1. **G2.1 命令列表内相邻屏障延迟归并（Lazy Barrier Coalescing）**：
     - 在 `HostList`（或录制状态）维护一个小容量 `pending_buffer_barriers` / `pending_global_barriers` 缓冲；连续多次 `ResourceBarrier` / `Barrier` 调用若中间没有任何 GPU 执行操作（`Draw*`、`Dispatch*`、`ExecuteIndirect`、`Copy*`、`Clear*`、`BuildRaytracingAccelerationStructure`、`Resolve*`），不立即下发 `list7.Barrier`，而是去重合并 `SyncBefore`/`SyncAfter` 与 `AccessBefore`/`AccessAfter` 后在下一条执行指令前一次性调用 `list7.Barrier`。
  2. **G2.2 缩小超上限退化时的 `Sync` 作用域**：
     - 检查 `replay_narrow_barrier_groups` 与提交间屏障：在纯 Compute 阶段（当前及相邻阶段无光栅化目标活动）退化为全局屏障时，使用精准的 `COMPUTE_SHADING` / `RAYTRACING` / `EXECUTE_INDIRECT` 同步位替代 `D3D12_BARRIER_SYNC_ALL`，避免无故阻塞并发的图形前端或 Copy 单元。

**4.3 方向 G3：宿主辅助 GPU 列表瘦身（`card_sync` / `card_compare` / `Indirect Clamp`）**

- **目标位置**：`crates/victory-gpu/src/host.rs`、`crates/victory-gpu/src/host/send.rs`、`crates/victory-gpu/src/draw.rs`（依据探针 **P3 / P4** 实测收益推进）
- **改造方案**：
  1. **G3.1 合并 `card_sync` 与 `card_compare` 列表与末尾屏障**：
     - 实测 `cardmeter` 显示每帧宿主生成的 `20~30` 个 `card_sync` 列表与 `15~19` 个 `card_compare` 列表合计占用 **`1.5 ~ 1.8 ms` GPU 时间**。
     - 将同一提交批次内多个分片的 `CARD_COMPARE_MULTI_SM6` 派发与 `post_hash_eb` 屏障进一步打包进更少的命令列表，并跳过本帧未被任何写入型管线（UAV）声明修改的只读 carded 区域的冗余 rehash。
  2. **G3.2 间接绘制参数 Clamp 批处理**：
     - 对同一列表内连续无数据依赖的 `ExecuteIndirect` 参数缓冲 Clamp 派发共享单次前置/后置 UAV 屏障，消除“1 次 1 线程组 Clamp + 1 次 UAV Barrier”交替打断 SM 流水线的微气泡。

**4.4 方向 G4：高读取放大率缓冲的 VRAM 晋升（消除 PCIe 4.0 读取带宽瓶颈）**

- **目标位置**：`crates/victory-gpu/src/shadow.rs`（依据探针 **P5** `--buffers vram --only-buffers seen=Combined` 实测结果推进）
- **原理与改造**：
  - ReBAR（`D3D12_HEAP_TYPE_GPU_UPLOAD` / Write-Combined）非常适合 CPU 每帧写一次、GPU 只顺序读一两次的小动态常量/流数据；但若某个松散窗口或缓冲在同一帧内被重度光追/剔除/网格着色器**随机高频读取数十次**，每次 GPU L2 未命中都要跨 PCIe 总线（~25 GB/s），比本地 GDDR6X 显存（~1,008 GB/s）慢 40 倍。
  - 利用探针 **P5**（配合 `--only-buffers min=<bytes>` 二分定位）找出把 `--buffers vram` 拉快最多的具体缓冲大小/访问特征，在 `shadow.rs` 中将高频多次 GPU 读取的热窗口自动晋升为 `DEFAULT` 本地显存镜像。

**4.5 方向 G5：HWRT 光追加速结构（BLAS / TLAS）屏障批处理与静默跳过**

- **目标位置**：`crates/victory-gpu/src/hwrt.rs`
- **改造方案**：
  - 严格遵循 NVIDIA RTX 最佳实践：**禁止每构建一个 BLAS 就发一次 UAV 屏障**；同帧所有 BLAS 更新/构建先并行发射，仅在 `TLAS` 构建前插入 **1 条** 聚合的 `SYNC_BUILD_RAYTRACING_ACCELERATION_STRUCTURE -> SYNC_BUILD_RAYTRACING_ACCELERATION_STRUCTURE` 屏障，TLAS 构建后再插入 **1 条** 到 `COMPUTE_SHADING | PIXEL_SHADING` 的屏障。
  - 核查 360° 旋转视角平移（无几何顶点形变）期间是否存在因哈希/时间戳误判导致的静态网格 BLAS 重复重建。

---

**5. 第四阶段：15 秒离线着色器与 GPU A/B 验证规程（`--retranslate` 双目录交替对比法）**

这是验证 **G1（`victory-shader` 任意优化）** 最快、最准的标准规程——**无需运行 10 分钟的 `victory preload`，也无需启动游戏**：

**步骤 1：在修改 `victory-shader` 前，导出旋转重帧的基线 DXIL 集（仅需 1 次，约 5 秒）**
```powershell
target\diag\victory.exe replay <capture-dir> --retranslate <off-repo-dir>\shaders-base
```

**步骤 2：修改 `victory-shader` 后，跑完单元正确性与 `dxil.dll` 校验（约 5~10 秒）**
```powershell
cargo test --release --locked -p victory-shader --lib
```
- 确认全部单元测试（含 GPU 真机执行测试 `valu_div_f32_sequence_executes_on_gpu`、`mul_hi`、`bfe` 等）100% 通过。

**步骤 3：增量编译 `diag` 并重翻译该旋转重帧的候选 DXIL 集（约 10 秒）**
```powershell
cargo build --locked --profile diag -p victory --features diagnostics
target\diag\victory.exe replay <capture-dir> --retranslate <off-repo-dir>\shaders-cand
```
- 只重翻译该捕获帧实际用到的千余个着色器，几秒即完；可顺手统计 `shaders-base` 与 `shaders-cand` 的文件字节数与离线 DXIL 指令数差值。

**步骤 4：锁频 20 轮交替（Turn-by-Turn）真机 GPU A/B 测速 + 图像一致性校验（约 15 秒）**
```powershell
target\diag\victory.exe replay <capture-dir> --awake --loops 20 `
    --shaders <off-repo-dir>\shaders-base `
    --compare --shaders-b <off-repo-dir>\shaders-cand
```
- **为什么极准**：`--compare` 会在**同一个进程、锁定的显卡频率下**按 `A → B → A → B ...` 交替跑 20 轮并取中位数，彻底抵消显卡温度漂移与后台偶发抖动！
- **准入硬门槛**：
  1. 候选集 B 相比基线集 A 在旋转重帧上**净省 `≥ 0.30 ~ 0.50 ms`**（单项积少成多）且无单管线异常暴涨；
  2. 输出的 `replay.png` 与呈现参考图对比无像素级渲染异常（无黑斑、无几何破面、无 NaN 噪点）；
  3. 附加跑一次 `--debug-layer`（`target\diag\victory.exe replay <capture-dir> --shaders <off-repo-dir>\shaders-cand --loops 1 --debug-layer`）确认 **D3D12 Debug Layer 0 错误**。

---

**6. 第五阶段：真机合入终验门禁**

当离线 `replay --compare` 累计将旋转峰值帧的 GPU 时间压低 **`≥ 2.0 ~ 3.0 ms`**（目标稳态与旋转峰值 `gpu_busy_ms <= 18.0 ~ 19.5 ms`）后，执行一次性真机闭环终验：

1. **全量预编译着色器与管线缓存**（切回纯净 `release` 构建）：
   ```powershell
   cargo build --release --locked -p victory
   target\release\victory.exe preload --config <off-repo-preload-config.toml>
   ```
2. **真机固定存档路线双次连续跑测**：
   - 验证日志中 35 秒全程（含顺/逆时针 360° 旋转）`gpu_busy_ms` 峰值与均值同步下降，无运行期在线编译卡顿（`0` runtime compiles）；
   - 执行全片段唯一帧去重 + 水平运动补偿闪烁扫描，提取峰值 ROI 条带并结合视觉 QA 子代理完成双签（`0` 闪烁、`0` 画质退化）。
3. **CI 与资产策略全套门禁**：
   ```powershell
   cargo clippy --workspace --all-targets --locked -- -D warnings
   cargo clippy --workspace --all-targets --all-features --locked -- -D warnings
   cargo test --workspace --locked
   cargo test -p victory-gpu --features diagnostics --locked
   cargo xtask policy
   ```

</details>
