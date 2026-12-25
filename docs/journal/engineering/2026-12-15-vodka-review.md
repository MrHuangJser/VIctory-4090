# Vodka 对照与迁移取舍

[English](../../en/journal/engineering/2026-12-15-vodka-review.md) · [工程日志](../README.md)

## 2026-12-15-vodka-review · R1

并行静审首次使用、运行兼容和优化。用户反馈上手更容易；未运行 GUI、游戏或同条件基准。git log -1 和 git status --short：Victory c4f3e1fb 加本地修改（git diff --shortstat：56 个已跟踪文件），Vodka 8ae22b0 干净。两边对象库可见时 git merge-base 退出 1。Python 比对 src/**/*.rs 相对路径：GPU 163/173 中同路径 37，shader 42/73 中同路径 29。仅衡量布局，不代表代码相似度。两份 Cargo.toml 均声明 GPL-3.0-or-later。

优先复用夜航 tasks.rs 和 jobs.rs，不整仓合并。借鉴 launcher/src/runtimePlan.ts 和 preparation.ts：计算必要修复，再串联预热与启动；取消或输入变化时作废。独立验证地图接管（menumouse.rs）和音频恢复（spatial_fallback.rs），再考虑换底座。

[历史实测](../performance/2026-12-14-native-2k-40fps-optimization.md)：先测 watch.rs 冷页；W16-1 槽量下降不等于帧率增益，W16-2/3 已撤回。对比干净首启、复玩和依赖故障恢复，再做同条件帧时间与画面验证。未改运行代码，无需回退，保留原配置。

cargo xtask policy 退出 1：非本次修改，未添加例外。 crates/victory-loader/src/heap_sites/frame_users.rs (2022 hex digits).

## 2026-12-15 · PR #2598 / R2

更新初始基线。停止 0.7.4 构建；git merge-tree 确认 render.ts 冲突。首次编码错误遗留冲突标记（TS1185），改用 UTF-8 解决，保留 Frame Warp 和原生 DLSS 2x。Fork main 快进至 926b76c；PR 14873fd 为 MERGEABLE。构建 dfc7871 源码树相同。未实测游戏，下一步验证 2x。

node --test tests/*.test.mjs: 167 OK; cargo test --locked: 292 OK, 8 ignored. scripts/build-release.ps1 -SkipInstaller: OK. vodka.exe --version: 0.7.3 → 0.7.5; ROLLBACK.sh: 0.7.3; live: 0.7.5. cargo xtask policy: frame_users.rs (2022 hex digits).

## 2026-12-15 · MFG / R3

Get-Process：仅启动器。Select-String 与 ConvertFrom-Json：此前 13:25 场次加载 DLL，外部 DLSS appliedMultiplier=4。plan.rs 的 configure_frame_generation 对识别出的 RTX 4090 2x 覆盖保存偏好。下次按当前 PID 核验；无需回退。

## 2026-12-15 · MFG UI / R4

仅本地，14873fd 加工作树修改。render.ts runtimeNote 原先在组件齐全时隐藏路径。runner.rs execute 记录子进程请求；frameMetrics.ts updateFgRoute 区分 DLL 加载和最近一次 DLSS 报告。RTX 4090 合成测试：空白 → 原生 2× / Unlocker 4× → 回滚为空白，原哈希一致。补齐翻译并修正 DOM 测试失败。未实测 GUI 或游戏，下一步验证两种倍率。

node --test tests/*.test.mjs: 169 OK; cargo test --locked: 292 OK, 8 ignored; pnpm run build + cargo build --release --locked: OK. cargo xtask policy: frame_users.rs (2022 hex digits).

R4 · 2026-12-15：File.Replace 仅覆盖本地启动器，Get-FileHash 核对与 R4 一致，备份与旧版一致；vodka.exe --version 前后均为 0.7.5，未启动游戏。

## 2026-12-15 · Full PSO / R5

启动慢：前次 Full 有 25,758 次管线检查，并非只转译着色器，但图形检查会搭配占位阶段。一次启动全部 3,520 个对象从缓存加载，渲染阶段累计 5,062 个，无脱离缓存新建。不能把启动时间等同于驱动编译时间。[D3D12 缓存状态](https://learn.microsoft.com/windows/win32/api/d3d12/ns-d3d12-d3d12_cached_pipeline_state)不是存活对象。

独立队列原型触发 Rust E0277，已弃用。[#2636](https://github.com/skuza-oss/vodka/pull/2636) 的 787b410 基于已注明来源的 [#2330](https://github.com/skuza-oss/vodka/pull/2330)。prepare_shaders → prepare_full_history → prepare_recorded。Full 共用逻辑处理器预算，保留 AMD 和内存保护。ShaderStats 与 updateShaderDrawer 分阶段；没有历史则无 PSO 可回放。git push：Fork main 523c7fb 已含 #2598 和 #2636。本地 1dacf16 额外保留上次 MFG 提示。

合成输入 100/100 着色器后 5/20 PSO 显示 25%。node --test tests/*.test.mjs：168 通过，合并版 171。cargo test --locked -p larp --bin vodka：106 通过、1 忽略；cargo test --locked -p larp-gpu --lib pipeline::：138 通过、2 忽略。GPU 全套 1057 通过、39 忽略，Frame Warp 遥测和纹理读取线程数两项失败在独立 v0.7.5 GPU 基线均复现。严格 clippy 被既有 abc.rs:100 阻塞。未实测游戏时间。同历史重复 Full 后对照启动耗时，保留原安装供回退。

R5 · scripts/build-release.ps1 -SkipInstaller：1dacf16 发布包校验通过。prepare-shaders --help 基线与回滚为旧说明，验证版含 recorded PSOs；隔离目录回滚与重新应用哈希一致。cargo xtask policy 仍报 frame_users.rs 2022 位十六进制。

## 2026-12-15 · VISE Menu / R6

衣柜入口：离线构页基线有 20 个未译字段。原因为词条缺失、计数动态拼接，而非字库失效。更新 menu_i18n.cpp 的 translate_zh_cn_dynamic 和 menu_ui.cpp 的 localize_menu_page。检查 65 页，包括 9 个模型分类和 43 个衣柜分类，不含逐个商品专名和原始标识符。C2065 已调整辅助函数顺序修复。两份本机安装哈希一致；隔离回滚匹配原版。未运行游戏，待核对文字宽度和剩余专名。

cmake --build build-zh --config Release --target vise_menu_asi vise_menu_ui_tests vise_menu_portable_tests --parallel 12: OK. vise_menu_ui_tests: PASS; vise_menu_portable_tests: 40/40. cargo xtask policy: frame_users.rs (2022 hex digits).

2026-12-15 · R7：用户确认 PSO 验证通过。仅替换主安装的两个程序，保留配置和插件。prepare-shaders --help 由旧说明变为 recorded PSOs，副本回滚恢复旧说明与哈希。Get-FileHash 与验证版一致，未重跑游戏。

## 2026-12-15 · VISE Menu / R8

更正 [R6](#2026-12-15--vise-menu--r6) 的覆盖范围：当时仅检查衣柜相关分支，漏掉 world_zones。VISE 81f76bf 加本地更改。通过 localize_menu_page 对照相同离线输入：79 个固定入口，加上递归子项与回退场景，共 316 个 ID（含别名）。开启全部性别筛选后核对 80,051 个非空字段，43,351 处有变动。新增 menu_zh_extra.inl、zh_menu_fields，修正遥测文字及后备字体测量。world_zones 共 36 个字段，纯英文候选从 24 降至 0。测试中所有标题、说明和输入提示均含中文。仍有 7,576 个拉丁字母候选，包括重复出现的原始模型 ID、车型代号、单位和英语语言选项；统计不能衡量译文质量，也不能覆盖所有实时状态。

cmake --build build-zh --config Release --target vise_menu_asi vise_menu_ui_tests vise_menu_portable_tests vise_menu_missions_anims_stats_tests vise_menu_overlay_tests --parallel 12: OK. UI, portable (40/40), missions/anims/stats, overlay: PASS.

二进制译文抽检：旧版 0/9 → 新版 9/9 → 副本回滚 0/9 且哈希恢复 → 安装版 9/9。部署时 PSO 副目录已不存在，仅替换正式版插件。未运行游戏。下一步在游戏内复核排版和实时数据。cargo xtask policy：既有 frame_users.rs 告警（2022 位十六进制）。

2026-12-15 · R9：修正 R8 模型 ID 漏项。外置简中语言包，匹配双语表同名 136 项（非身份验证），其余沿用旧译或人工、分类推断。vise_menu_ui_tests 316 入口，中文与原 ID 共存 2188 → 9276 → 回滚 2188 → 重装 9276。未验证实时游戏。资源仅存本地。cargo xtask policy 仍有 frame_users.rs 告警。

R10 · 2026-12-15：Python 复核 R9 离线字段，载具 402+402+3 行均有中文名，衣柜总表 162 行仅为物品或套装加哈希。静审 scarlett_runtime.cpp 存在实时回退；未实测，未改插件。下一步查物品名称来源。

2026-12-15 · R11: 更正 R10：162 只计纯哈希，含变体共 194 项。按本地双语表的唯一英文对应匹配 6074 个基础名，不等于 ID 直连。MenuI18n::translate_locked、localize_menu_page。UI 离线测试 316 入口、9276 双语角色行，泛称加哈希 194 → 0 → 回滚 194。已部署，未实机。 vise_menu_ui_tests PASS; vise_menu_portable_tests 40/40. cargo xtask policy: frame_users.rs.
