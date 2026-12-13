# 2026-12-13：异步拷贝撕裂回读直队抢救、`victory_safe_merge` 字节粒度部分字合并与 `beside`/重映射防写穿加固

[English](../../en/journal/stability/2026-12-13-relay-torn-fetch-and-merge-hardening.md) · [工程日志](../README.md) · [文档目录](../../README.md)

## 摘要

- **日期 / 基线**：2026-12-13，基线提交 `722fa827`（`main-4090`），未改动 `crates/victory-shader/`（保持热着色器缓存 `VICTORY_SHADER_SOURCE_HASH` 100% 有效）。
- **调查背景**：在接入 `hang_watch` 后的 38 分钟长时实机运行中（约 `106,503` 帧），`hang_watch` 与 189 线程栈回溯证实 `victory-gpu` 全部管线已排空（`present=Idle`、`submit=WaitQueue`、`send=WaitWork`、`relay=Idle`、`behind_len=0`、`flights_in_air=0`），而单个标题工作线程在统一共享堆（`XMemVirtualAlloc` `MEM_WRITE_WATCH` 区域，紧邻大量 carded GPU 缓冲区）内遍历 20 字节节点数组时陷入 39 节点闭环死循环。由此触发对所有可能向标题内存写入撕裂/陈旧字节的 GPU→CPU 回写路径的全面审计。
- **定位并修复的 3 项零性能回归内存破坏隐患**：
  1. **Bug #1（异步拷贝队列撕裂回读落入标题内存）**：`VICTORY_RELAY_COPY=1`（默认开启）在异步 Copy Queue 上并发读取 `shadow.buffer`，而 `VICTORY_FETCH_CHECK` 默认关闭；且即使开启，`host.rs` 在 `check.look` 判定片哈希不匹配（`found == 2`）后**仍将已知撕裂字节直接合并进了标题内存与 `Shadow::held`**。
  2. **Bug #2（`victory_safe_merge` 非原子 32 位 `vpmaskmovd` 读-改-写回滚并发 CPU `u16`/`u8`）**：`safecopy.rs` 在 GPU 仅修改 4 字节 dword 内 1..3 个字节时，通过 `vmovdqu` 读回标题内存 → `vpblendvb` → `vpmaskmovd` 整 dword 写回，可静默覆盖同一 4 字节内由标题 CPU 线程并发更新的相邻 `u16`/`u8`（例如 20 字节结构体中位于 `+0` 与 `+2` 的索引字段）。
  3. **Bug #3（物理页空间未加锁 `beside` 写入 + `xmem` 缺少 `land_before_remap`）**：
     - `land.rs` 此前通过 `title_memory_reading_now()`（`ALL` 锁）尝试加锁失败返回 `None` 时，仍无条件走 `inplace::beside` 写回（零 `RANGES.read` 保护）。
     - `xmem.rs` 中 `map_pages`、`scatter` 与 `title_virtual_free` 未调用 `land_before_remap`，允许在旧的 GPU 写回落地前复用虚拟地址。

## 改动清单

| 文件与符号 | 改动说明 |
|---|---|
| `crates/victory-gpu/src/host/torn.rs` (`on`, `RESCUED`, `Check::look`)、`crates/victory-gpu/src/host/flight.rs` (`RelayFetch::rescue_list`)、`crates/victory-gpu/src/host.rs` (`make_relay_fetch`, `relay_card_back`) | `VICTORY_FETCH_CHECK` 在 `VICTORY_RELAY_COPY` 路径默认开启（支持 `=0` 关闭）；`Check::look` 改为 `Acquire`/`Release` 并返回 `bool`（`false` 表示撕裂）。`relay_card_back` 在并行合并中严格跳过撕裂片，仅在罕见命中时使用懒创建的 `DIRECT` 队列命令列表 `f.rescue_list`（不复用来着 `COPY` 队列的 `f.list`）于 `self.queue` 串行重拉并按 `after`（`behind`）合并后再调用 `relay_fetched(after)`，并记录限频告警与 `torn::RESCUED` 计数。 |
| `crates/victory-gpu/src/safecopy.rs` (`victory_safe_merge`) | 保持全 dword 变更（每 4 字节要么全不变要么全变更）的零开销 AVX2 `vpmaskmovd`/`vmovdqu` 快路径（直接写 `ymm0`，无需 `vpblendvb`）；当 32 字节块内存在任意 1..3 字节部分 dword 变更时，转入位于 `victory_safe_merge_at..victory_safe_merge_after` 内的字节粒度路径，仅对变更字节执行 `mov byte ptr [rcx], al`，绝不碰触同 dword 内未变更的相邻字节（保持 `r9`/`r10`/`r11`/`rsp` 完整以兼容 VEH 故障跳转）。 |
| `crates/victory-gpu/src/land.rs` (`piece_at`) | 改用细粒度 `watch::title_memory_reading_of_now(title, end)`，仅当成功持有 `reading` 时才允许使用 `inplace::beside`，否则回退到受 VEH 保护的标题虚拟地址。 |
| `crates/victory-gpu/src/host/flight.rs` (`WRITTEN_LO`, `WRITTEN_HI`, `sync_written_hull`, `written_hull_may_overlap`, `land_before_remap`)、`crates/victory-gpu/src/lib.rs`、`crates/victory-hle/src/modules/xmem.rs` (`map_pages`, `scatter`, `title_virtual_free`) | 为 `line.written` 增加无锁原子外包区间 `[WRITTEN_LO, WRITTEN_HI)`，使不相交重映射在 ~2 ns 内返回（零 `LINE` 锁竞争）；导出 `land_before_remap` 与 `written_hull_may_overlap`，在 `xmem.rs` 全部锁之外（进入 `remapping_and_views` / `title_memory_freed` 之前）接入等待。 |
| `crates/victory-gpu/tests/unit/safecopy.rs`、`crates/victory-gpu/tests/unit/host/torn.rs` | 新增 `partial_dword_merge_never_clobbers_concurrent_sibling_u16`（多线程并发递增同 dword 高 16 位 + 20,000 次低 16 位合并零回滚验证）与 `torn_piece_is_flagged_and_excluded_until_rescued`。 |

## 验证命令与结果

- `cargo clippy -p victory-gpu -p victory-hle --all-targets --locked -- -D warnings`：通过，**0 警告**。
- `cargo check -p victory-gpu --features diagnostics --locked`：通过。
- `cargo test --locked -p victory-gpu --lib -- safecopy::tests:: host::torn::tests:: land::tests:: hang_watch::tests:: texback::tests::only_readbacks_for_changed_allocations_are_invalidated texback::tests::remapped_and_track_never_block_on_inflight_ticket_landing texback::tests::released_waits_for_inflight_ticket_landing_before_returning`：**29 passed, 0 failed, 5 ignored**。
- `codex exec -m gpt-6.3-astra --sandbox read-only`：审阅完整 diff。
- `cargo xtask policy --staged`：0 违规。
- `cargo build --release --locked -p victory`：未改动 `victory-shader`，热着色器缓存保持有效。

## 未决事项与下一步

- **长时实机验证（待用户实机跑测）**：本轮保留 Bug #2（`safecopy.rs` 字节粒度合并）与 Bug #3（`land.rs` 加锁 `beside` + `xmem.rs` `land_before_remap`），待实机复测确认回写时间与画面稳定性。
- 若需与外部脚本运行时（`VICTORY_SCRIPT_RUNTIME_DIR`）或 `SimRate=120`（`VICTORY_FRAME_INTERVAL_US=8333`）解耦，建议做对照实机验证。

## 撤回与修正（2026-12-13，紧随 `6d35166e` 实机回测）

- **撤回范围**：仅撤回 `6d35166e` 中 **Bug #1** 的两处改动——将 `VICTORY_FETCH_CHECK` 恢复为默认关闭（需显式 `=1` 启用），并移除 `host.rs` `relay_card_back` 中的同步 `DIRECT` 队列 `rescue_list` 重拉路径（以及 `RelayFetch::rescue_list`）。**Bug #2（`safecopy.rs` 部分 dword 字节粒度合并）与 Bug #3（`land.rs` 加锁 `beside` + `xmem.rs`/`host/flight.rs` seqlock `land_before_remap`）经逐行复核确认干净，继续保留生效。**
- **实测回归证据（`6d35166e` 实机日志与 4K 录屏）**：
  1. **10× 回写停顿**：在 `VICTORY_RELAY_COPY=1` 下，后续飞行或同一 64 KiB 片内的常规 CPU `card_before` 刷新每帧触发 **`5.6..12.3` 片** `Check::look` 哈希不匹配；每帧同步提交 `DIRECT` 队列 `rescue_list` 并等待排空整条直接队列，使 `merging what was fetched` 从 `2.2..3.8 ms` 暴涨至 `21.4..34.8 ms`，`BK (cpu_back_ms)` 从 `9.3..12.5 ms` 暴涨至 `24.0..39.7 ms`（峰值 `82.6 ms`，触发 `1,053.2 ms` / `8.2 FPS` 卡顿及 DLSS-FG `Couldn't lock mutex` / `Out of order frame`）。
  2. **陈旧 `after` 静默丢写回与 `Shadow::held` 倒流覆盖**：`rescue_list` 在 `self.queue` 靠后位置执行（实际晚于后续飞行及中间 CPU 刷新），却以旧飞行序号 `after = behind` 合并，导致 `Shadow::land_card` 通过 `sent.near(behind)` 误跳过新 GPU 写回，并将未来飞行字节写入 `Shadow::held`，下一飞行落地时把标题内存向后回滚，伴随人物湿润皮肤/衣物 mip 1–2 帧闪烁与水面泡沫 2 帧消失。
  3. **`f.suspects` 持久滞留**：抢救后 `found[idx]` 仍为 `2`，导致 `check.done` 持续将片留在 `f.suspects` 中放大后续拉取。
- **恢复后预期**：`BK` 回落至 `~10 ms`、`merging` 回落至 `~2.5 ms`，并消除陈旧 `after` 丢写回与 `Shadow::held` 倒流覆盖；若无损实机仍观察到贴图闪烁，将针对精确过场窗口做 4 帧离线回放抓帧排查。
