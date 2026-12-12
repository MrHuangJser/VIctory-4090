# CPU 串行间隙：如何做对照

[English](en/cpu-serial-gap-plan.md) · [文档目录](README.md)

这是一份试验方案，不是默认设置清单。某轮记录里，帧间隔比提交线程和 GPU 的较大值多 6.5–9.5 ms。两者并非从同一时刻起算，先在时间线上找出不能重叠的部分。

## 建立基线

同一路线分别记录 `cpu_submit_ms`、`gpu_busy_ms`、GPU 空档、等待、列表数和回写时间。多线程累计毫秒不能直接相加到一帧上。按常规、快速转向和流送三类窗口分组。

## 五个独立问题

1. **S1 切分**：按工作权重而非条数分配，遇到光追、栅栏或等待边界逐项检查依赖。
2. **S2 前移**：只把与最终描述符无关的工作提前到列表关闭之后；后续仍可修改的状态留到提交。
3. **S3 合并**：只合并同批相邻小列表；先测合并本身，再测 CCD 亲和策略。
4. **S4 等待**：按内存副本分离 `wait_send_taken()`，保留所有别名的写后读约束。
5. **S5 锁范围**：将耗时计算移出 `host.submitted` 锁，确认释放、信号和呈现的顺序不变。

## 否决条件

如果等待只是转移到其他线程、P95 上升、设备错误或画面异常，不能判为成功。按[分层验收](testing-layout.md)验证，再比对 [J075 与 J076](journal/memory/2026-12-09-watermarks.md#j075)。

<a id="evidence"></a>

<details>
<summary>历史依据 · 仅供追溯，旧指令与预估不代表当前行为</summary>

**CPU 串行间隙（`lane_wait` 等帧间非重叠开销）深度优化与离线/真机测试方案**

**1. 背景与实测瓶颈量化**

在双 CCD 处理器（如 6+6 核 3D V-Cache 架构）搭配高端独立显卡运行 `2560x1440` 原生 DLAA + 硬件光追（HWRT）重负载场景时，即便着色器编译器优化（Wave 4C-1）已将 `gpu_busy_ms` 中位数压至 `20.9 ~ 21.6 ms`（对应 GPU 理论吞吐 `46 ~ 48 FPS`），端到端实际帧率依然受限于 **CPU 与 GPU 之间的非重叠串行间隙**。

**1.1 为什么总帧间隔 $\neq \max(\text{cpu\_submit\_ms}, \text{gpu\_busy\_ms})$**

根据多轮实测 `perf summary` 与 `VICTORY_PROF_REFRESH=1` / `VICTORY_PROF_TABLES=1` 剖析日志（`baseline`、`opt24`、`p01-cpu-prof`、`opt41`）：

| 实测样本 | `avg_fps` | 实际帧间隔 `ft_ms` | `cpu_submit_ms` | `gpu_busy_ms` | $\max(\text{sub}, \text{gpu})$ | **非重叠串行间隙** `ft - max` |
| :--- | :---: | :---: | :---: | :---: | :---: | :---: |
| `baseline`（35s 均值） | `32.36` | `30.90 ms` | `21.39 ms` | `23.10 ms` | `23.62 ms` | **`+7.28 ms`** |
| `opt24`（35s 均值） | `33.50` | `29.85 ms` | `21.03 ms` | `22.99 ms` | `23.09 ms` | **`+6.76 ms`** |
| `opt24`（最顺单秒） | `38.50` | `25.97 ms` | `19.10 ms` | `18.80 ms` | `19.10 ms` | **`+6.87 ms`** |
| **目标态（稳态 ≥ 40 FPS）** | **`≥ 45~50`** | **`≤ 20~22 ms`** | **`≤ 18.0 ms`** | **`≤ 18~20 ms`** | **`≤ 19.0 ms`** | **`≤ 1.5~2.5 ms`** |

**1.2 非重叠串行间隙（`6.5 ~ 9.5 ms`）的五项精确拆解**

```mermaid
sequenceDiagram
    participant T as 游戏录制线程 (CCD0)
    participant L as victory-list-0..7 (CCD1)
    participant S as victory-submit (CCD0 专核)
    participant K as victory-take / victory-send (CCD1)
    participant G as 独立显卡队列 (D3D12)

    Note over T,L: 现状：VICTORY_THIN_AT_SUBMIT=1 憋住所有分块，CCD1 工人空等
    T->>S: ExecuteCommandLists(lists) 入队 LANE
    activate L
    Note over S,L: 气泡 ① lane_wait: rec (7.3 ~ 9.3 ms，长尾 rec_max 达 19.6 ~ 35.7 ms)
    L-->>S: 全部 Recording 翻译并 Close 完成
    deactivate L
    activate S
    Note over S: 气泡 ② host.submitted.lock() 抢锁等待 (旋转峰值 3.9 ms)
    Note over S,K: 气泡 ③ wait_send_taken() 等上一批 Card::staging 读完 (0.4 ~ 1.5 ms)
    Note over S: WriteWatch + refresh_front + card_take (cpu_submit 主体)
    S->>K: publish 提交包至 SENDS
    deactivate S
    K->>G: card_record + ExecuteCommandLists
    Note over T,G: 气泡 ④/⑤ 220 个碎 HostList Reset/Close (9~10 ms) + 帧尾 Present/WHY_SYNC 排空
```

从源码与 `p01-cpu-prof` 统计可直接定位五处串行阻塞源：

1. **`lane_wait: rec`（`7.32 ~ 9.29 ms/帧`）与单列表木桶 `rec_max`（`19.61 ~ 35.70 ms`）**
   - 位置：`crates/victory-gpu/src/queue/behind.rs`（`IDLE_WAIT[1]` / `Reason::Recording`）与 `crates/victory-gpu/src/list/thin.rs`。
   - 机制：开启 `VICTORY_THIN_AT_SUBMIT=1` 后，录制分块在 `ExecuteCommandLists` 前不进入 `READY` 队列；一旦提交，主提交线程在 `LANE` 上停步等待所有 `Job::Lists` 翻译完毕才能展开（`unfold_outside`）并进入 `Host::submit`。
2. **`split_recording` 的三处漏切盲区与 CCD1 单核硬绑死抢占（直接制造 `35.70 ms` 长尾）**
   - 位置：`crates/victory-gpu/src/list/thin.rs`（`split_recording`，`MIN_WORDS = 2_400`，`MIN_WORK_OPS = 240`）与 `crates/victory-gpu/src/cores.rs`（`pin_worker_physical_core`）。
   - **实测抓到的三处漏切证据**（来自 `p01-cpu-prof`）：
     - **盲区 A（未加权计数漏切）**：`rec_max = 19.61 ms [c=1643, ind=19.2ms/219, drw=0.2ms/13]` —— 总操作数 `219 + 13 = 232 < 240`（`MIN_WORK_OPS`），差 8 个操作未能触发切分，单线程硬跑 `19.61 ms`。
     - **盲区 B（短字节重型 `Dispatch` 漏切）**：`rec_max = 35.70 ms [c=385, ind=11.2ms/8, dsp=20.9ms/85, rc=3.4ms]` —— 仅 `85` 个绑定大描述符表的重型 `Dispatch` + `8` 个 `ExecuteIndirect`，因总操作数 `93 < 240` 且词数低于 `MIN_WORDS` 完全绕过切分，单线程硬啃 **`35.70 ms`**！
     - **盲区 C（含单个 `HWRT` 整表放弃切分）**：`is_unsplittable_op` 只要扫到列表中含 `1` 条 `op == HWRT`（光追加速结构构建），整张包含数百次绘制/派发的列表直接放弃切分。
     - **抢占放大**：`VICTORY_CCD1_CORE_PIN=1` 用 `SetThreadAffinityMask` 将每个 `victory-list-i` 硬锁在单个物理核（2 个 SMT 位）上。当同核被 `THREAD_PRIORITY_ABOVE_NORMAL` 的 `victory-send` / `victory-take` / `victory-wide` 抢占时，Windows 调度器被禁止将该列表线程迁移到 CCD1 其他空闲核，导致单个 `Reset/Close` 被挂起 `3.4 ms`、单条 `maxop` 达 `6.5 ~ 10.8 ms`。
3. **每帧 `~220` 个碎 `HostList` 的生命周期与缓存清空税（`reset_close = 8.8 ~ 10.1 thread-ms/帧`）**
   - 位置：`crates/victory-gpu/src/list.rs`、`crates/victory-gpu/src/draw.rs`、`crates/victory-gpu/src/host.rs`。
   - 每个游戏小列表独占一个 `HostList`（`ID3D12GraphicsCommandList` + `ID3D12CommandAllocator`），每帧触发 `~454` 次 `Reset + Close`，不仅违背 NVIDIA D3D12 推荐的“每帧 15~30 个列表”粒度，还在每个列表边界清空 `State::fresh_tables`、`list_cbv_cache` 与 `Deferred::filled_held`，同时令数百个 `CommandAllocator` 永久保留历史峰值内存。
4. **`wait_send_taken()` 全局粗粒度串行阻塞（`0.4 ~ 1.5+ ms/帧`）**
   - 位置：`crates/victory-gpu/src/host.rs`（`wait_send_taken()` 在 `split.part(1)` 内，位于 `stale_under_flights` 与 `refresh_front` 之前）。
   - 当前只要全局 `TAKE_DONE < TAKE_PUBLISHED`（上一批发布的提交仍在 `victory-take` 线程读取 `Card::staging`），下一批提交即便完全不触碰上一批正在读取的 `Shadow`，也必须无条件原地阻塞等待。
5. **`host.submitted.lock()` 后台抢锁气泡（旋转流式期峰值 `3.9 ms`）与帧界 `Present` 排空**
   - 位置：`crates/victory-gpu/src/host.rs`（`publish_present`、`late_helper`、`settle_now`）。
   - 旋转流式加载阶段，`late_helper` 的 `host.settle(&mut submitted, WHY_CARD_DONE)` 等路径持有 `host.submitted` 互斥锁，直接阻塞 `victory-submit` 进入下一批次准备。

---

**2. 详细优化架构设计（五大模块改造方案）**

所有改动均通过 `crates/victory-gpu/src/switch.rs`（`toggled!` / `asked_for!`）提供独立环境变量开关，支持单点 A/B 回退与组合验证。

**2.1 方案 S1：加权代价切分（Weighted-Cost Split）+ 跨 `HWRT`/`WAIT_VALUE` 分段切分**

- **目标文件**：`crates/victory-gpu/src/list/thin.rs`
- **开关设计**：`VICTORY_THIN_WEIGHTED_SPLIT`（默认开启，`=0` 退回原固定 `240` 计数阈值）
- **核心设计**：
  1. **基于实测微秒权重的代价模型**：
     根据 `p01-cpu-prof` 实测均值（普通 `Draw` ~`13 µs`，`Dispatch` ~`12 ~ 240 µs`，`ExecuteIndirect` ~`15 ~ 90 µs`，根表切换触发冷/热表扫描），在 `Front::put` 入块时顺手O(1)累加 `Recording` 的预估代价权重（零额外遍历开销）：
     - `DRAW` / `DRAW_INDEXED`：`weight += 1`
     - `DISPATCH_MESH` / `DISPATCH_MESH_X`：`weight += 3`
     - `DISPATCH` / `DISPATCH_X`：`weight += 5`（若紧随 `COMPUTE_TABLE` 切换再 `+2`）
     - `EXECUTE_INDIRECT`：`weight += 6`（含批量 indirect `max_command_count > 1` 时按 `6 + min(max_count / 8, 12)` 计权）
  2. **降低长尾触发门槛并去除 `MIN_WORDS = 2400` 硬锁**：
     - 原逻辑要求 `inner.words >= 2_400 && work_ops >= 240`，导致 `385` 词、`85` 次重型 `Dispatch` 的 `35.7 ms` 巨型计算列表被漏放。
     - 新判据：只要 `weighted_cost >= 240`（约等价于预计耗时 `> 2.5 ms`，例如 `40` 次 `ExecuteIndirect` 或 `35` 次带表切换的 `Dispatch`，或 `240` 次普通 `Draw`），不论 `inner.words` 大小均触发切分；目标单切片权重 `TARGET_WEIGHT_PER_SLICE = 140`，最大切片数 `MAX_SLICES = 8`（匹配 8 个列表工人）。
  3. **跨 `HWRT` / `WAIT_VALUE` 分段切分（Segmented Split）**：
     - 当列表内含有 `op == HWRT` 或 `WAIT_VALUE*` 时，不再整表 `return vec![rec]` 放弃；而是以 `unsplittable_op` 为硬切点将流划分为 `[纯 Direct 前缀段] -> [单条不可切分段（带 ShadowState 恢复前导）] -> [纯 Direct 后缀段]`，对前缀段与后缀段分别执行加权并行切分，严格保持队列内执行顺序不变。

**2.2 方案 S2：两阶段 `VICTORY_THIN` —— `Front::close()` 零描述符依赖预处理前移**

- **目标文件**：`crates/victory-gpu/src/list/thin.rs`、`crates/victory-gpu/src/list.rs`、`crates/victory-gpu/src/draw.rs`
- **开关设计**：`VICTORY_THIN_PREPREP`（初期 `asked_for!` 实验验证，确认零闪烁后转 `toggled!`）
- **D3D12 语义安全边界（铁律）**：
  > 游戏线程在调用 `ExecuteCommandLists` 之前，可能在并发线程上继续填充本次提交引用的 Descriptor Heap 槽位或动态 Upload 内存；但在游戏调用某个列表的 `ID3D12GraphicsCommandList::Close()` 之后，**该列表自身的命令词流、绑定的 PSO 指针、Root Signature、视口/裁剪矩形、根常量字节、间接签名对象均已 100% 冻结不可变**。

  | 阶段划分 | 允许在 `Close()` 后立即并发执行（Stage 1：零描述符竞态） | 必须留到 `ExecuteCommandLists` 后执行（Stage 2：读当前堆） |
  | :--- | :--- | :--- |
  | **列表与分配器** | 从 `BACKS` / `IDLE` 取出 `HostList` 并完成底层 `CommandAllocator::Reset` + `CommandList::Reset`（省去提交期 ~`4.5 ms`） | 最终 `CommandList::Close()` |
  | **状态与管线** | 扫描词流：预做加权切分（S1）、每个切片生成 `ShadowState` 前导、完成全部 `SET_PIPELINE` 哈希/PSO 对象解析并缓存指针、预归并连续 `BARRIER` 组 | 绑定 shader-visible 描述符堆、读取 guest 描述符槽位（`bind_tables` / `bind_roots`） |
  | **间接绘制/派发** | 预查 `ExecuteIndirect` 命令签名（`ei_lookup`）与批次分段规划（`ei_batch` 静态结构） | 读取间接参数缓冲当前脏状态并发射 D3D12 `Draw*` / `Dispatch*` / `ExecuteIndirect` |

- **执行流**：
  1. `Front::close()` 时若 `defer_until_submit == true`，将 `Recording` 推入低优先级预热队列 `PREPREP_READY`（仅当 CCD1 `victory-list-*` 无活跃提交任务时消费，绝不抢占当前帧正在等待的 Stage 2 提交任务）。
  2. `thin::submitted(lists)` 到达时：若某列表已完成 Stage 1 预切分与 `HostList` Reset + PSO/EI 预解析，Stage 2 工人直接跳过 `Reset`、词流二遍扫描与 PSO/签名查找，仅跑紧凑的描述符绑定与 D3D12 调用发射。

**2.3 方案 S3：同批次连续小 `HostList` 合并（Coalescing）+ CCD1 整簇软亲和调度**

**S3-A：CCD1 整簇硬边界 + 物理核错位 `IdealProcessor`（消除单核抢占长尾）**
- **目标文件**：`crates/victory-gpu/src/cores.rs`、`crates/victory-gpu/src/list/thin.rs`
- **开关设计**：`VICTORY_CCD1_CLUSTER_PIN`
- **原理与修正**：
  - 现有 `pin_worker_physical_core` 调用 `SetThreadAffinityMask(GetCurrentThread(), single_core_2smt_mask)` 把单个 `victory-list-i` 钉死在 1 颗物理核上。
  - 修正为：对所有 CCD1 工作线程调用 `SetThreadSelectedCpuSets(worker_ccd_all_sets)` + **`SetThreadAffinityMask(GetCurrentThread(), workers_mask)`（如 7900X3D 上整颗 CCD1 的 12 逻辑核掩码 `0xfff000`）**，再用 `SetThreadIdealProcessor(GetCurrentThread(), primary_lp_of_core_i)` 将线程一核一个错位锚定到 CCD1 的 6 颗物理核上。
  - **双重收益**：
    1. 显式非全集 `SetThreadAffinityMask(0xfff000)` 依然覆盖进程级 `DefaultCpuSets`，强制 Windows 11 / AMD PPM 唤醒整颗 CCD1，且**硬隔离 CCD0（绝不抢占游戏线程或产生跨 CCD Infinity Fabric 抖动）**；
    2. 当某核被 `ABOVE_NORMAL` 的 `victory-send` 临时占用 2~5 ms 时，Windows 调度器可将排队的 `victory-list-i` **在同颗 CCD1 内部零跨核延迟地迁移至空闲物理核**（共享同一块 32 MB L3），直接砍掉 `rc=3.4 ms` / `maxop=10.8 ms` 的被抢占尖峰。
  - 同时将 `ReadyPool::pop_for` 的窃取策略从“按队列长度 `q.len()`”改为**“按队列头部最大剩余 `weighted_cost` 优先窃取”**。

**S3-B：同批次连续小列表合并录制（Small-List `HostList` Coalescing）**
- **目标文件**：`crates/victory-gpu/src/list/thin.rs`、`crates/victory-gpu/src/list.rs`
- **开关设计**：`VICTORY_THIN_COALESCE_SMALL`（阈值 `VICTORY_THIN_COALESCE_COST=120`）
- **原理**：
  - 在 `thin::submitted(lists)` 中，扫描同一次 `ExecuteCommandLists` 提交的连续 Direct 列表 `lists[i..j]`：
  - 若相邻多个已关闭小列表均满足 `kind == DIRECT`、不含 `WAIT_VALUE*`（`!cut_list`）、且合并累计 `weighted_cost <= 180`，将它们的词流拼接进**同一个合成 `Recording`**（中间插入轻量级逻辑状态复位伪指令 `SOFT_RESET`：仅复位 `draw::State` 的绑定槽位、PSO、视口/目标状态，**不调用底层 D3D12 `Close/Reset`，也不清空 `HostList` 的 `Deferred::filled_held`、`shared_chunks` 及同堆 `FreshTable` 缓存**）。
  - **预期收益**：将每帧 `~220` 个 `HostList` 压缩至 `~45 ~ 60` 个，立省 `60%+` 的 `Reset/Close`（`~5 ~ 6 thread-ms`）、减少 `Batch::copy_spans` 遍历开销、提升跨小列表 CBV/描述符表缓存命中率，并把池化 `CommandAllocator` 的峰值常驻 Commit 内存削减一半以上。

**2.4 方案 S4：细粒度按 Shadow 解耦 `wait_send_taken()` 串行等待**

- **目标文件**：`crates/victory-gpu/src/host.rs`、`crates/victory-gpu/src/shadow.rs`
- **开关设计**：`VICTORY_FINE_SEND_TAKE`
- **现状根因**：
  `host.rs` 在 `split.part(1)` 无条件调用全局 `wait_send_taken()`（等待 `TAKE_DONE >= TAKE_PUBLISHED`），只为防止当前提交修改 `victory-take` 正在后台读取的 `Shadow` CPU 镜像（`CardCpu`）。但绝大多数相邻子提交（每帧约 20 次提交）触碰的脏 `Shadow` 集合只有局部交集甚至无交集。
- **精细化解耦方案**：
  1. 在 `Shadow`（或 `Card`）上增加一个轻量原子序号 `taking_seq: AtomicU64`（默认 `0`）。
  2. `start_async_send_take` 入队前，对本次 `dirty` 与 `placed` 涉及的每个 `Shadow` 执行 `shadow.set_taking_seq(seq)`；`victory-take` 每拷完一个 `Shadow`（或整批完成 `mark_send_taken(seq)`）时推进 `TAKE_DONE`。
  3. **删掉 `host.rs:12318` 的无条件全局 `wait_send_taken()`**！改为在 `Shadow` 真正要写 CPU 镜像的入口（`Shadow::update_free` 实际发生脏拷贝前、`merge_under_writes`、`take_landed`）检查：
     ```rust
     let s_seq = self.taking_seq.load(Ordering::Acquire);
     if s_seq != 0 && TAKE_DONE.load(Ordering::Acquire) < s_seq {
         crate::host::wait_send_taken_seq(s_seq);
     }
     ```
  4. **效果**：90%+ 未撞上后台正在拷贝的 `Shadow`（包括全部 `14,000+` 个 `nothing_new_raw` 静默区间和已预刷新的缓冲）**零等待直接并行通过**；仅当极少数同一块 `Shadow` 恰在上一批 `send::take` 尚未拷完且本批又要改写同一镜像时，才精确等待该 `s_seq`，彻底把 `victory-take` 从主提交串行关键路径上摘除。

**2.5 方案 S5：剥离 `host.submitted` 锁内重活 + 压缩帧界 `Present` 排空气泡**

- **目标文件**：`crates/victory-gpu/src/host.rs`、`crates/victory-gpu/src/queue/behind.rs`
- **核心设计**：
  1. **`late_helper` 非阻塞退让（Yield-to-Submit）**：
     - 在 `host.rs` 中新增原子标志 `SUBMIT_WANTED: AtomicU32`：`victory-submit` 在尝试 `self.submitted.lock()` 前 `fetch_add(1)`，拿到锁后 `fetch_sub(1)`。
     - `late_helper`（`host.rs:8010`）在 GPU fence 到期准备抢 `host.submitted` 做 `WHY_CARD_DONE` 结算前，若检测到 `SUBMIT_WANTED.load(Acquire) > 0` 且当前在途列表数远低于上限（`< late_most() / 2`），主动跳过本次后台抢锁（交由 `victory-relay` 或提交末段的轻量回收处理），彻底杜绝旋转期 `late_helper` 反卡 `victory-submit` `3.9 ms` 的反转现象。
  2. **帧界 `Present` 与下一帧 Stage 1 录制无缝重叠**：
     - 结合方案 S2，当帧 $N$ 的 `Present` 在 `LANE` / `victory-send` 中收尾时，帧 $N+1$ 游戏线程已在 CCD0 开始录制并关闭早期列表，CCD1 工人通过 `PREPREP_READY` 立即开始帧 $N+1$ 的 Stage 1 预处理，消除帧与帧交界处的 CCD1 空转断层。

---

**3. 分级测试与验证方案（免启动游戏初筛 + 真机终验）**

严格遵循仓库三层测试分离规范（`docs/testing-layout.md`）：**严禁在 `crates/**/src/**` 内编写任何内联 `#[test]` 或测试模块**，所有白盒单元测试统一放在 `<crate>/tests/unit/`，集成/压测放在 `<crate>/tests/`，每次变更后运行 `cargo xtask policy` 校验。

**3.1 Tier 1：白盒正确性与并发不变量单元测试（不启动游戏，`< 5 秒`）**

在 `crates/victory-gpu/tests/unit/` 下扩展以下必测用例：

1. **`crates/victory-gpu/tests/unit/list/thin.rs`**
   - `weighted_split_catches_short_heavy_dispatch_and_indirect_lists`：构造 `85` 条 `DISPATCH` + `8` 条 `EXECUTE_INDIRECT`（词数 `< 500`，操作数 `93 < 240`），断言加权切分将其拆分为多个并行子录制，且还原的 `ShadowState`（根表、根常量、描述符堆）逐字一致。
   - `segmented_split_preserves_order_around_hwrt_and_wait_value`：构造 `[150 Indirect] + [1 HWRT] + [150 Dispatch]` 混合列表，断言切分后生成 `前缀多片 + HWRT 单片 + 后缀多片`，且 `unfold` 后的宿主列表顺序严格等于原始录制顺序。
   - `coalesce_small_lists_isolates_virtual_reset_state`：模拟同批次提交 8 个小列表（首个绑定 PSO-A + StencilRef=3，第二个不设 StencilRef 绑定 PSO-B），断言 `SOFT_RESET` 严格清除上一小列表遗留的管线/根绑定状态，不发生跨列表状态串染。
   - `preprep_on_close_never_reads_descriptor_heap_before_submit`：在 `Close()` 后、`submitted()` 前修改模拟 guest 描述符堆槽位内容，断言最终生效的是 `submitted()` 时刻的新描述符（零提前快照竞态）。
2. **`crates/victory-gpu/tests/unit/host/`（或 `tests/unit/shadow.rs`）**
   - `fine_send_take_skips_wait_for_disjoint_shadows_and_blocks_on_overlap`：线程 A 模拟慢速 `send::take` 持有 `Shadow #1`（`taking_seq = 5`），主线程并发刷新无交集的 `Shadow #2` 断言在 `< 1 ms` 内无阻塞完成；刷新重叠的 `Shadow #1` 则精确阻塞至 `mark_send_taken(5)` 后才写入镜像。

运行命令：
```powershell
cargo test -p victory-gpu --lib --locked -- list::thin
cargo test -p victory-gpu --lib --locked -- shadow
```

**3.2 Tier 2：免启动游戏离线性能基准与 D3D12 驱动压测（`10 ~ 20 秒` 初筛漏斗）**

在不启动任何外部游戏程序的前提下，通过两套离线基准直接量化 `lane_wait`、`rec_max`、`Reset/Close` 和驱动耗时，**离线没测出 ≥ 30% 单项提速的改动直接淘汰，不进真机**：

**A. 合成双 CCD 提交流水线微基准（扩展 `crates/victory-gpu/tests/replay_big.rs` 或新增 `crates/victory-gpu/tests/serial_gap_bench.rs`）**
- 使用 `#![cfg(all(windows, feature = "diagnostics"))]` + `#[ignore = "benchmark"]`，复刻真实帧负载画像：
  - **模拟录制端**：5 个生产者线程模拟每帧 20 批 `ExecuteCommandLists`、共 `220` 个列表（含 `190` 个 `< 80` 调用的小列表 + `2` 个 `85-Dispatch` 重计算列表 + `2` 个 `220-ExecuteIndirect` 几何列表 + `1` 个含 `HWRT` 的混合列表），每个列表在 `Close()` 与 `ExecuteCommandLists` 之间间隔 `1.5 ms` 模拟真实录制窗口。
  - **模拟干扰端**：1 个 `ABOVE_NORMAL` 线程每 `1.5 ms` 在 CCD1 上执行 `400 µs` 内存带宽拷贝模拟 `victory-send` / `victory-take` 抢核。
  - **跑 200 帧并直接输出量化指标**：
    - `lane_wait_rec_ms/frame`（目标：较基线下降 **`≥ 50%`**）
    - `rec_max_p99_ms`（目标：从 `20+ ms` 压至 **`≤ 5 ms`**）
    - `reset_close_ms/frame` 与活跃 `ID3D12CommandAllocator` 数量（目标：下降 **`≥ 55%`**）
- 同时开启 D3D12 调试层跑一轮 10 帧正确性检查（断言 `0` 条 D3D12 Debug Layer 错误/警告）：
  ```powershell
  $env:VICTORY_D3D12_DEBUG="1"
  cargo test --release --locked -p victory-gpu --features diagnostics --test replay_big -- --ignored --nocapture
  Remove-Item Env:VICTORY_D3D12_DEBUG
  ```

**B. 旋转最重单帧离线 `victory replay` 驱动/GPU 回归校验**
- 使用 `diag` 构建配合 `VICTORY_RECORD=<off-repo-capture-dir>` + `VICTORY_RECORD_FRAMES=3` 预抓一次 360° 旋转期的最重帧快照，后续每次改完 S3（小列表合并）直接离线执行：
  ```powershell
  target\diag\victory.exe replay <off-repo-capture-dir> --loops 30 --compare
  ```
- 验证合并 `HostList` 后 GPU 执行时间不增加、渲染输出图像像素一致、且 CPU 侧 `ExecuteCommandLists` 提交耗时下降。

**3.3 Tier 3：真机确定性路线终验与双签门禁**

只有通过 Tier 1 + Tier 2 初筛的改动，才进入真机固定存档路线（静止 3s → 转向对准马路 → 跳走至路边 → 360° 顺时针旋转 8.4s → 360° 逆时针旋转 8.4s）终验：

1. **日志硬指标验收标准（先开 1 轮 `VICTORY_PROF_REFRESH=1` 验细项，再关剖析跑纯速度）**：
   - `lane_wait/f: rec`：从 `7.3 ~ 9.3 ms` 压至 **`≤ 2.5 ms`**；
   - `rec_max`：全程无 `> 8 ms` 单列表长尾；
   - `waiting for the submission lock`：旋转期峰值 **`≤ 0.5 ms`**（消除 `3.9 ms` 尖峰）；
   - `ft_ms - max(cpu_submit_ms, gpu_busy_ms)` 非重叠间隙：从 `~6.8 ms` 压至 **`≤ 2.5 ms`**；
   - 关闭剖析开关后，连续两次完整跑测全段（含顺/逆时针 360° 旋转）每秒 `fps >= 40.0`（`ft_p50_ms <= 25.0 ms`）。
2. **零画质退化双签验证**：
   - 离线跑全片段唯一帧去重 + 水平运动补偿 1 帧 A-B-A / 2 帧 A-B-B-A 闪烁扫描，确认 `0` 处草木/几何漏绘闪烁（尤其重点核查 S2/S3 启用后的间接绘制批次）；
   - 提取峰值帧条带与视觉 QA Reviewer 子代理进行 A/B 画质双签。
3. **合入前静态门禁**：
   ```powershell
   cargo clippy --workspace --all-targets --locked -- -D warnings
   cargo clippy --workspace --all-targets --all-features --locked -- -D warnings
   cargo test --workspace --locked
   cargo test -p victory-gpu --features diagnostics --locked
   cargo xtask policy
   ```

---

**4. 推荐分步实施顺序（小步快跑、逐项可证伪）**

| 阶段 | 组合内容 | 改动复杂度 | 离线初筛重点 | 预期削减串行间隙 |
| :---: | :--- | :---: | :--- | :---: |
| **Step 1** | **S1（加权切分 + 跨 HWRT 分段）+ S3-A（CCD1 整簇亲和 + 按权重窃取）** | 低（~120 行，纯调度与切分阈值） | 单测验证 `85-Dispatch`/`232-EI`/`HWRT` 切分；微基准测 `rec_max` p99 | **`-2.0 ~ -3.5 ms`** |
| **Step 2** | **S4（按 Shadow 细粒度 `taking_seq` 替代全局 `wait_send_taken`）+ S5（`SUBMIT_WANTED` 礼让锁）** | 低（~80 行，原子序号交接） | 并发单测验有交集/无交集 Shadow 行为 | **`-1.0 ~ -2.0 ms`**（消除旋转 `3.9 ms` 锁刺） |
| **Step 3** | **S3-B（同批次连续小列表 `SOFT_RESET` 合并录制）** | 中（~180 行，需严谨复位 `draw::State`） | 单测验状态隔离 + `D3D12_DEBUG=1` 零告警 + `replay_big` 测 `Reset/Close` | **`-1.0 ~ -1.5 ms`** + 省百 MB 级 Commit |
| **Step 4** | **S2（`Front::close()` 零描述符依赖 Stage 1 预处理前移）** | 中高（~250 行，拆分 Stage 1/2） | 单测验 `Close->改堆->Submit` 零竞态 + 真机重点查零闪烁 | **`-1.5 ~ -2.5 ms`** |

</details>
