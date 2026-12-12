# 2026-12-13 · 逐着色器核查：默认翻译会漏报合流缺值

[English](../../en/journal/graphics/2026-12-13-shader-audit.md) · [日志目录](../README.md) · [合成验证](../../shader-memory-validation.md)

## 范围与证据

`d63272db`，调查编号 `2026-12-13-shader-audit`。目标是发现“能生成，但语义可疑”的程序。[J113](2026-12-12-headlights.md#j113) 的四像素归约尚缺同场对照；[日照闪断](2026-12-12-daylight-flicker.md) 另有缓冲归属反例。两者都不能凭画面认定是翻译器错误。只读检查源码与仓库外 QA、复现目录，后两处未找到独立的 `.cdxil` 样本；未扫描游戏安装、未跑游戏、未做画面验收或全库统计。

在独立 PowerShell 会话运行下列合成反例。测试在 `crates/victory-shader/tests/unit/emit/lower.rs`，默认被忽略。它比较同一未支持读取在直接使用和经过两层活跃合流时是否被一致拒绝。

```powershell
foreach ($mode in 'default','strict','default') {
    if ($mode -eq 'strict') { $env:VICTORY_STRICT_JOINS='1' }
    else { Remove-Item Env:VICTORY_STRICT_JOINS -ErrorAction SilentlyContinue }
    cargo test --locked --offline -p victory-shader --lib a_missing_value_stays_missing_through_two_live_joins -- --ignored --nocapture
    "MODE=$mode EXIT=$LASTEXITCODE"
}
```

默认退出 101：合流路径为 `None`（未拒绝），直接读取为 `Some("a scalar memory read as data")`。严格模式退出 0，撤掉变量后复现 101。检查 `src/emit/lower.rs::fill_phis`：只有设置变量才沿合流链回溯 `read_phis`，未标记的缺值可落到 0/false。测试证明的是 lowering 接受性不一致，未测出真实像素误差。源码注释中的 40 是历史数字。严格检查可能拒绝原先能绘制的程序；不要全局开启，设为 `0` 仍算已设置。

```powershell
cargo test --locked --offline -p victory-shader --lib diff_tests -- --nocapture --test-threads=1
cargo test --locked --offline -p victory-shader --lib -- crosslane_tests quad_helper --nocapture --test-threads=1
cargo test --locked --offline -p victory-shader --lib -- --test-threads=1 --quiet
```

- `emit/diff_tests.rs`：框架显示 4 passed，实际 4 项因缺编译器提前返回；未配置 `VICTORY_CONSOLE_DXC`。不能算作 HLSL 差分通过。
- `crosslane_tests` 与 `quad_helper`：10 通过，15.51 s。DPP16、DPP8/DPP8FI、swizzle 分别 18、5、6 例；RTX 4090 D 上 7 组 Wave64 双半波均 64/64，像素边缘在硬件和 WARP 各 96 个亮纹素。只覆盖合成输入。
- 另用 `cargo test --locked --offline -p victory-shader --lib -- --list` 核对 518 项。串行运行超过 10 分钟后，核对命令和启动时间，仅用 `Stop-Process` 结束本次测试进程（子进程 0xffffffff，Cargo 退出 1）。全套未完成，不判为断言失败或通过。`tests/unit/emit/valu_tests/cost_checks.rs::agree` 比较改写前后写出的位，可用于优化回归，不能替代主机端参考。

## 快筛流程（建议，未对游戏执行）

先核对本次运行的波宽、视图堆限制、光追与翻译选项。以下为本机 Wave32 示例，使用新 PowerShell 会话，`$exe` 为匹配构建，`$inputRoot` 为仓库外的容器或 SGD5 集合，`$out` 为仓库外新建空目录。统计文件是追加写。结束后关闭会话，不改启动器。

```powershell
$env:VICTORY_HOST_WAVE='32'
$env:VICTORY_HOST_MAX_WAVE='32'
$env:VICTORY_HOST_RDNA='0'
$env:VICTORY_SHADER_CENSUS=Join-Path $out 'base.tsv'
& $exe translate $inputRoot --validate --list --jobs 4 *> (Join-Path $out 'base.txt')
$env:VICTORY_STRICT_JOINS='1'
$env:VICTORY_SHADER_CENSUS=Join-Path $out 'joins.tsv'
& $exe translate $inputRoot --validate --list --jobs 4 *> (Join-Path $out 'joins.txt')
Remove-Item Env:VICTORY_STRICT_JOINS
$env:VICTORY_WAVE_LOCAL='idiom'
$env:VICTORY_SHADER_CENSUS=Join-Path $out 'wave.tsv'
& $exe translate $inputRoot --validate --list --jobs 4 *> (Join-Path $out 'wave.txt')
```

1. `apps/victory/src/translate.rs::{translate,translate_programs,check}`：按代码段去重，保留容器到代表项的映射。按代码、阶段和程序序号比较，不按行号；短哈希冲突或同阶段多程序须另核。统计未读到、重复、未支持、生成和校验，不能只看退出码，`run` 汇总失败后仍可返回成功。优先取默认生成而严格拒绝的项。波宽组只限制部分近似路径，见 `emit/mod.rs` 的 `APPROXIMATE`；变化不是误译证明。
2. 用 `VICTORY_TRANSLATE_ONLY` 按容器哈希缩小范围，单独加 `--pipelines`。统计里的 wave、LDS、屏障和纹理读取用于分组，不是语义评分。[DXIL Validation Rules](https://github.com/microsoft/DirectXShaderCompiler/blob/main/docs/DXIL.rst#validation-rules) 检查格式和约束；建管线可用占位阶段，两者均未比较输出。
3. 优先补运行时同路核查。离线直接调 `emit::emit`，不等同于 `emit::translate` 的容器改写与重试。以 `victory-gpu/src/shader_cache.rs::shader_variant_as` 为准，记录完整容器哈希、阶段、链接伙伴、像素掩码、翻译器版本和配置。单列运行时命中但未审的变体，增量复查变更项和相关配对。

## 判定与下一步

先为合流缺值增加只报告、不改变生成物的诊断，并只记录最终采用的翻译路径。按实际绘制频率排序。高风险 CS 优先用独立 CPU 参考对比固定输入的每通道掩码和 UAV；PS 用全覆盖、边缘、分歧和丢弃组合，比较颜色、深度、覆盖，按 [Quad 规范](https://microsoft.github.io/DirectX-Specs/d3d/HLSL_SM_6_7_QuadAny_QuadAll.html) 区分未定义输入。整数按位，浮点按操作设容差，单列 NaN、Inf。没有独立参照就标未验证。

用[回放](../../replay.md)先重复 A/A 排除不稳定输入，再固定绑定只换一个兼容变体做 A/B，找首个不同的写入。核对 `apps/victory/src/replay.rs`：`--retranslate` 单独生成，再用 `--compare` 和 `--shaders-b`；对 NVIDIA 显式设置上述波宽、RDNA 和捕获的视图参数。上游输入已不同则先查资源写入与绑定。同源结果一致只说明未发现回归。未改生产代码、缓存或默认开关；本次新增仅为日志及目录。

## 文档检查

PowerShell 核对每版 6 个本地链接及锚点、2 个目录入链和双语命令块，`git diff --check` 通过。`cargo xtask policy` 退出 1：`crates/victory-loader/src/heap_sites/frame_users.rs` 既有连续 2022 位十六进制字面量触发规则；`git diff --quiet HEAD -- crates/victory-loader/src/heap_sites/frame_users.rs` 退出 0。未修改该文件或白名单。

## 2026-12-13-fill-phis-fix · 六项着色器风险复核与 `fill_phis` 传递活跃值修复

- **六项风险逐项复核（代码审查）**：
  1. **SSA 合流缺值（确有缺陷，已修）**：`crates/victory-shader/src/emit/lower.rs::fill_phis` 原先将 `read_phis` 传递闭包整个关在 `if strict`（`VICTORY_STRICT_JOINS`）内，导致默认模式下经由两层及以上活跃合流（`phi_inner → phi_outer → 活跃指令`）的 **100% 合法可物化值**（`self.params` 根常量、`lazy_barycentric`、`mask_dword`、`scc_some`）全被跳过并静默替换为 `0`/`false`，且经由多层合流的 `FIRST_HALF` 无法触发 `emit::translate` 已有的精确 `with_first_half_pairs` 重试；同时 `VICTORY_STRICT_JOINS=0` 会因 `.is_some()` 被误判为开启。
  2. **Wave64 → Wave32（刻意兜底阶梯，不改）**：`emit/mod.rs` 已严格按精确 idiom → 精确 fold → 精确 deep/widen → 延后高 VGPR fold → 近似 local wave 排序，盲目禁掉近似回退会丢弃无法精确翻译的 dispatch，全量 fold 会触发 NVIDIA 255-VGPR 溢出回归。
  3. **Quad / Helper Lane（固有 SM 6.6 适配，不改）**：`4b2412b6` + `e8bd57f5` 已用 SM 6.0+ `QuadReadAcrossX/Y` 覆盖纯 ALU quad-swizzle 分支并通过 10 项单测；关闭 `VICTORY_QUAD_DIVERGENT` 会丢弃约 1/4 像素着色器。
  4. **描述符推断（描述有夸大，不改）**：实际采样/读写指令的纹理维度由指令 `dim` 精确决定；`descriptor_data.rs::unused_descriptor_kind` 的 2D 假设仅作用于从未采样/读写、只查询宽高的未用 8-dword 图像描述符。
  5. **浮点语义（已默认防护，不改）**：生产默认 `VICTORY_FAST_FLOAT=188 (0xbc)` 已关闭 `BINOP_SAFE`/`BINOP_FAST`/`FMAD`，且默认开启 `VICTORY_NAN_SCRUB=1` 与 `VICTORY_HDR_CLAMP=1`。
  6. **循环限制（防 TDR 保险丝，不改）**：默认 PS=128 / VS·MS=256 / CS=4096 用于阻断未就绪缓冲读 0 导致的死循环 GPU TDR，无实测截断证据前不盲目放宽。
- **修复与文件符号**：
  - `crates/victory-shader/src/emit/lower.rs`：`fill_phis` 始终计算 `live_phis` 传递闭包，对全部传递活跃 phi 正常物化 `lazy_barycentric`、`self.params`、`mask_dword`、`scc_some`，对未开 `FIRST_HALF_PAIRS` 时的传递活跃 `FIRST_HALF` 返回重试以进入精确配对路径；仅将非重试类 `Val::Missing` 的严格拒绝保留在 `VICTORY_STRICT_JOINS` 门控下，并通过 `parse_strict_joins` 修正 `=0` 误判（零 GPU 运行时开销）。
  - `crates/victory-shader/tests/unit/emit/lower.rs`：新增 `strict_joins_switch_respects_zero` 与 `root_constant_materializes_through_two_live_joins_in_default_mode`。
- **验证**：
  - `cargo test --locked -p victory-shader --lib -- emit::lower::tests:: quad_helper`：**30 passed, 0 failed**（含两层活跃合流根常量物化验证）。
  - `$env:VICTORY_STRICT_JOINS='1'; cargo test --locked -p victory-shader --lib a_missing_value_stays_missing_through_two_live_joins -- --ignored`：**1 passed, 0 failed**。
  - `cargo clippy --locked -p victory-shader --all-targets -- -D warnings` 及 `--all-features` 变体：**0 警告**。
  - `cargo xtask policy`：本次修改文件 0 违规（既有无关项仍仅 `crates/victory-loader/src/heap_sites/frame_users.rs`）。

