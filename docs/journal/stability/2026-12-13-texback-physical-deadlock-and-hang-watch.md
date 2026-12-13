# 2026-12-13：`texback::TICKETS` ↔ `xmem::PHYSICAL` 静默死锁根因修复、`victory-send` 预录制自锁防护与零开销 `hang_watch` 看门狗

[English](../../en/journal/stability/2026-12-13-texback-physical-deadlock-and-hang-watch.md) · [工程日志](../README.md) · [文档目录](../../README.md)

## 摘要

- **日期 / 基线**：2026-12-13，基线提交 `1a6df5f4`（`main-4090`），未改动 `crates/victory-shader/`（保持热着色器缓存 `VICTORY_SHADER_SOURCE_HASH` 100% 有效）。
- **现象与复现条件**：长时实机运行（53 分钟，`VICTORY_DLSS=1`、`VICTORY_FRAMEGEN=1`、`VICTORY_HW_RT=1`、`VICTORY_SUBMIT_SPLIT=1`、`VICTORY_RELAY=1`、`VICTORY_LATE_WAIT=2`、`VICTORY_SOFT_VIEWS=1`、`VICTORY_FILE_BACKED_PAGES=1`、`VICTORY_RANGE_LOCK=1`、`VICTORY_THIN=1`）在主机内存压力阶段（`physical_free_mib=2570`，`VRAM 19.4/21.4G`）于 `slDLSSGGetState after the present` 后突然静默冻结 `32.3 s`：连续 3 个 10 s 窗口内 `VICTORY_SOFT_VIEWS` 变为 `0 noted / 0 made views / 0 reads`、`0` 条 10 s GPU 围栏超时告警、`0` TDR，同时 OS DXGI 预算回调仍然存活。
- **根因结论（静态锁顺序审计 + 并发单元测试验证）**：
  1. **Rank #1（核心实锤）：`xmem::PHYSICAL` ↔ `texback::TICKETS` 两线程 AB-BA 与三线程 `RwLock` 写者饥饿死锁**。
     - 锁顺序 A（`xmem` 流送重映射）：`remapping_and_views`（`crates/victory-hle/src/modules/xmem.rs`）持 `MAPPING.write()` → `RANGES.write(X)` → `PHYSICAL.lock()`，随后调用 `title_memory_unmapping` / `title_memory_remapped` → `watch.rs` → `texback::remapped(X)` → `texback::invalidate`（原实现取 `TICKETS.read()` 并升级 `TICKETS.write()`）。
     - 锁顺序 B（`victory-relay` / `victory-land-*` 在 `texback::land`）：Phase 1/3 持 `RANGES.read(Y)` → 原实现持 **`TICKETS.read()`** 跨 `read_via_beside_or_mapped` / `write_via_beside_or_mapped`，在非 `beside` 块或 `section.window() == None` 路径中经 `watch::materialize` / `soft_read_inner` 进入 **`xmem::PHYSICAL.lock()`**。
     - 即使 `X` 与 `Y` 地址完全不相交：若线程 B 持 `TICKETS.read()` 等待 `PHYSICAL`，线程 C（`Target::new -> track()` 或 `released()`）在 `TICKETS.write()` 排队，线程 A 持 `PHYSICAL` 调用 `TICKETS.read()` 会被 Rust `RwLock` 的 `WRITER_WAITING` 机制阻塞在 C 之后，立即同时冻死 `xmem::PHYSICAL`、`MAPPING.write()` 与 `victory-relay`，且不触发任何 GPU 围栏告警或 TDR。
  2. **Rank #2（原生/无 FG 异步呈现路径潜在自锁）：`victory-send` `VICTORY_SEND_PRESENT_PACE_PREPREP=1` 预录制自锁**。
     - `publish_present` 在将 `SendItem::Present` 入队前已将 `Late::Run(F_p)` 推入 `line.line`。若 `victory-send` 在 `Present` 节奏等待期间预录制 Frame N+1 `Handoff`，且 `card_results_low()` 在窗口内翻转为 `true`，进入 `prepare_published -> sender_wait` 会等待 `F_p` 落地；但 `victory-send` 自身正是唯一推进 `F_p` 与 `prepared_q` 的线程，导致自锁。
  3. **Rank #3（工作线程未捕获 panic 静默挂起）**：`victory-check`、`victory-relay` 与 `victory-aside` 缺少 `catch_unwind` + `host::fail`，任意 panic 都会让等待方永久静默阻塞。
  4. **Rank #4（`sender_wait` 空队列逃逸缺失）**：`sender_wait` 缺少 `relay_wait` 的 `line.line.is_empty() && !line.settling` 逃逸保护。
  5. **可观测性补齐**：补齐残余 6 处未监控的 `WaitForSingleObject(..., INFINITE)` 为 10 s 轮询 `wait_fence_watchdog`，并新增零开销 `hang_watch` 运行时看门狗。

## 改动清单

| 文件与符号 | 改动说明 |
|---|---|
| `crates/victory-gpu/src/texback.rs` (`Ticket`, `track`, `invalidate`, `released`, `replaced`, `remapped`, `land`) | 将全局 `TICKETS` 彻底降为 **out-degree 0 纯叶锁**（仅在 `track` 写、在 `invalidate` 只读设置 `valid = false`，绝不升级写锁、绝不跨 I/O 或 `xmem` 持有）；为每个 `Ticket` 增加细粒度 `landing: Mutex<()>`，由 `land` 在持 `RANGES.read` 后加锁，仅 `released`/`replaced`（无 `PHYSICAL`/`RANGES` 锁）在释放 `TICKETS.read()` 后等待匹配票据的 `landing` 结束，`remapped`（持 `RANGES.write` + `PHYSICAL`）直接返回零等待。形成严格无环 DAG：`RANGES -> ticket.landing -> xmem::PHYSICAL -> TICKETS`。 |
| `crates/victory-gpu/src/host.rs` (`wait_fence_watchdog`, `hang_watch_gpu_snapshot`, `prepare_published`, `send_published`, `card_clock_watch`, `relay_card_back`, `relay_land`, `send_late`, `execute_prepared`, `submit`) | 新增 10 s 轮询围栏等待辅助函数 `wait_fence_watchdog`（输出 `stage`、`waited_s`、`completed`、`target`、`device_removed` 十六进制）；升级 `card_clock_watch` 与 `relay_card_back` 的 `INFINITE` 等待；`prepare_published(..., allow_wait)` 在 `!allow_wait && h.flown && card_results_low()` 时返回 `Err(Box<Handoff>)` 而不进入 `sender_wait`；接入 `hang_watch` 阶段打点与无锁 GPU 围栏快照。 |
| `crates/victory-gpu/src/host/flight.rs` (`sender`, `sender_wait`, `relay_worker`, `publish_present`) | `preprep_on` 调用 `prepare_published(*h, false)`，遇 `Err(h)` 时回推 `SENDS.push_front` 并置 `preprep_blocked` 避免自锁；为 `sender_wait` 增加空行逃逸告警；为 `relay_worker` 增加 `catch_unwind` + `fail()`；接入 `send`/`relay` 阶段打点。 |
| `crates/victory-gpu/src/host/check.rs` (`begin_record_check`)、`crates/victory-gpu/src/host/aside.rs` (`aside`) | 为 `victory-check` 与 `victory-aside` 工作线程循环增加 `catch_unwind` + `fail()`。 |
| `crates/victory-gpu/src/host/upcheck.rs`、`crates/victory-gpu/src/host/wbi.rs`、`crates/victory-gpu/src/host/recorder.rs`、`crates/victory-gpu/src/hwrt/arena.rs`、`crates/victory-gpu/src/hwrt.rs` | 将残余 4 处运行时 `WaitForSingleObject(..., INFINITE)` 统一升级为 `wait_fence_watchdog` 并清理未使用的 `INFINITE` 导入。 |
| `crates/victory-gpu/src/hang_watch.rs`、`crates/victory-gpu/src/lib.rs`、`crates/victory-gpu/src/host/present.rs`、`crates/victory-gpu/src/streamline.rs`、`crates/victory-gpu/src/queue/behind.rs` | 新增零开销原子看门狗（`Relaxed` 原子记录 `present`/`submit`/`send`/`relay` 阶段、驻留毫秒与缓存 OS TID；`victory-hang-watch` 后台线程每 5 s 唤醒，跳过 `PRESENT_COUNT == 0` 或 `VICTORY_RECORD` 激活态，连续 `>= 15 s` 无新呈现时每 15 s 输出一次 `victory_gpu::hang_watch` 告警快照）。 |
| `crates/victory-gpu/tests/unit/hang_watch.rs`、`crates/victory-gpu/tests/unit/texback.rs` | 新增看门狗状态机与 `LaneTracker` 单元测试（3 项），以及 `remapped_and_track_never_block_on_inflight_ticket_landing` 与 `released_waits_for_inflight_ticket_landing_before_returning` 并发死锁回归测试（2 项）。 |

## 验证命令与结果

- **代码静态检查与特性编译**：
  - `cargo clippy -p victory-gpu --all-targets --locked -- -D warnings`：通过，**0 警告**。
  - `cargo check -p victory-gpu --features diagnostics --locked`：通过（覆盖 `host/wbi.rs`）。
- **单元测试（合成/并发测试，无游戏数据）**：
  - `cargo test --locked -p victory-gpu --lib -- hang_watch`：**3 passed, 0 failed**。
  - `cargo test --locked -p victory-gpu --lib -- texback::tests::only_readbacks_for_changed_allocations_are_invalidated texback::tests::remapped_and_track_never_block_on_inflight_ticket_landing texback::tests::released_waits_for_inflight_ticket_landing_before_returning`：**3 passed, 0 failed**。
- **独立只读审计**：`codex exec -m gpt-6.3-astra --sandbox read-only` 审阅完整 diff。
- **发布构建**：`cargo build --release --locked -p victory`（未改动 `victory-shader`，热着色器缓存保持有效）。
- **资产与测试布局门禁**：`cargo xtask policy --staged`（0 违规；工作区全量检查中未触碰的既有 `crates/victory-loader/src/heap_sites/frame_users.rs` 告警与本次无关）。

## 未决事项与下一步

- **长时实机验证（待用户实机跑测）**：本轮已完成静态根因修复、并发回归单元测试与零开销看门狗部署，尚未进行新一轮 1 小时+长时实机复跑。
- 若后续实机仍出现任意静默冻结，`victory_gpu::hang_watch` 与 10 s `wait_fence_watchdog` 日志将在 `15 s` 内直接锁定卡住的线程、阶段、OS TID 与 GPU 围栏进度（包含 Streamline `SwapchainPresent` / `StreamlineGetState` 路径）。
