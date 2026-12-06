# VIctory-4090

> **语言 / Language**：**简体中文** | [English](README_EN.md)

> **合规与版权声明摘要**：本仓库为开源的 Xbox Series X|S → Windows 原生兼容层与图形转译研究项目，**不包含任何受版权保护的游戏文件、可执行程序、密钥、美术/音频/着色器资源或反汇编转储**。运行所需的目标文件须由用户从合法渠道自行准备并置于仓库目录之外。详见文末 [版权声明与法律风险规避](#版权声明与法律风险规避) 与 [docs/asset-policy.md](docs/asset-policy.md)。

---

## 目录

- [项目来源与定位](#项目来源与定位)
- [核心特性与本分支优化](#核心特性与本分支优化)
- [运行环境要求](#运行环境要求)
- [预编译方式](#预编译方式)
  - [1. 从源码编译 `victory.exe`](#1-从源码编译-victoryexe)
  - [2. 获取第三方运行时 SDK（按需）](#2-获取第三方运行时-sdk按需)
  - [3. 离线预编译着色器与管线缓存](#3-离线预编译着色器与管线缓存)
- [启动方式](#启动方式)
  - [方式一：PowerShell 主力启动脚本（推荐）](#方式一powershell-主力启动脚本推荐)
  - [方式二：32 GB 内存 + 硬件光追专用脚本](#方式二32-gb-内存--硬件光追专用脚本)
  - [方式三：一键批处理启动器](#方式三一键批处理启动器)
  - [方式四：单文件 `victory.exe` / CLI 直接运行](#方式四单文件-victoryexe--cli-直接运行)
  - [方式五：通过 Steam 启动（手柄 / Steam Input）](#方式五通过-steam-启动手柄--steam-input)
- [启动参数与环境变量参考](#启动参数与环境变量参考)
  - [`play-foxhound.ps1` / `play-nvidia.ps1` 参数](#play-foxhoundps1--play-nvidiaps1-参数)
  - [`play-memory-rt.ps1` 专属参数](#play-memory-rtps1-专属参数)
  - [`victory.exe` 核心子命令](#victoryexe-核心子命令)
  - [常用 `VICTORY_*` 环境变量开关](#常用-victory_-环境变量开关)
- [运行内快捷键与交互说明](#运行内快捷键与交互说明)
- [延伸文档](#延伸文档)
- [上游项目与社区致谢](#上游项目与社区致谢)
- [版权声明与法律风险规避](#版权声明与法律风险规避)
- [开源许可](#开源许可)

---

## 项目来源与定位

**VIctory-4090** 是一个面向 Windows 平台（重点针对 **NVIDIA GeForce RTX 40/50 系列，特别是 RTX 4090 / 4090 D 24 GB + 32 GB 内存 + AMD Ryzen 3D V-Cache 多核平台**）持续调优的 Xbox Series X|S 原生兼容层分支。

其技术路线采用**无 CPU 模拟的原生执行架构**：

```text
用户本地 x86-64 目标可执行文件
        │
        ▼  victory-loader（PE 准备 / 内存映射 / 导入绑定 / TLS 重定向）
   原生 x86-64 执行
        │
        ├──► victory-hle（主机系统 API / 内存管理 / 音频 / 存储 / 输入 HLE）
        │
        └──► victory-gpu（D3D12.X → 主机 Direct3D 12、DXR 1.1 HWRT、DLSS / FSR 3）
                   │
                   ▼  管线创建时按字节实时转译
             victory-shader（RDNA2 / GFX10 ISA → PC DXIL SM 6.6）◄──► 内容寻址缓存
```

本项目建立在开源社区多个先驱项目之上（完整脉络见 [上游项目与社区致谢](#上游项目与社区致谢)）：

- 源头为 **[Marvisak/VIctory](https://github.com/Marvisak/VIctory)**（加载器、HLE 服务、D3D12 后端与 RDNA2→DXIL 重编译器）；
- 架构基底采用 **[readmet3xt-lab/foxhound](https://github.com/readmet3xt-lab/foxhound)** 与 **[trustno1-coder/VIctory-NVIDIA](https://github.com/trustno1-coder/VIctory-NVIDIA)**（NVIDIA RTX 适配、F1 菜单、F3 统计面板、DLSS 与帧生成集成）；
- 结合 **[dakisback2/VIctory-Nvidia-Linux](https://github.com/dakisback2/VIctory-Nvidia-Linux)** 与 **[Leslie-d-a/VIctory-NVIDIA-HWRT](https://github.com/Leslie-d-a/VIctory-NVIDIA-HWRT)** 等社区分支的硬件光追与性能优化经验，在 Windows 环境下进行实测验证、Bug 根因修复与 32 GB 内存防爆调优。

---

## 核心特性与本分支优化

- **原生 DXR 1.1 硬件光线追踪（`VICTORY_HW_RT=1`）**：修复 DXIL `RayQuery` 矩阵操作码与 Committed 状态保护，强化 BLAS/TLAS 生命周期与延迟回收，支持零物化 `hwrt` 软视图几何读取（`vq_ms` 降约 85%）并收窄 HWRT Barrier。
- **32 GB 内存受控运行**：默认开启 `VICTORY_SOFT_VIEWS=1`、按需文件映射视图、64 MiB `GPU_UPLOAD` `BarHeapPool`、`LOOSE_SPARE` 缓冲池与 `VICTORY_CARD_CPU_HEAP` 可分页镜像，在原生 `2560x1440` + HWRT 下将进程峰值提交内存压至 **`~26.4–27.5 GB`**，避免 32 GB 主机发生 OOM。
- **画质与贴图加载修复**：
  - 修复人物黑斑（`VICTORY_FAST_FLOAT=188` + `VICTORY_NAN_SCRUB=1`，禁用破坏精度的 `BINOP_FAST`/`FMAD`）、SM 6.0 `CARD_COMPARE` 波洗牌，以及跨提交/Barrier/UAV 同步导致的树冠与植被闪烁；
  - 并行场景贴图预加载（`TEX-1`：多线程并行准备 + 4 线程 / `192 MiB` 异步拷贝队列 + `O(1)` 池化与 `GetResourceAllocationInfo` 缓存），消除开场漫长白模等待。
- **CPU 提交、录制与双 CCD 调度加速（`CPU-10B` → `CPU-13B`）**：
  - 双 CCD `vcache_all` 隔离与线程优先级分层：主程序独占 CCD0 3D V-Cache 核心、`victory-submit` 独占独立核心，其余 Rust 后台/录制/拷贝线程全部隔离到 CCD1 并防止系统服务休眠核心（`VICTORY_CCD1_CORE_PIN=1`）；
  - `SharedRootSrvs` 跨列表共享只读根 SRV 槽位、64 字节紧凑 `ListView`、持久化 `cbv_made`、`TLS_DYNAMIC_SLAB`、256/2048 项 O(1) 直映 shadow 缓存，以及支持 `UPLOAD` 的 6 分片 `split_recording`；
  - `HostList::close()` 并行 `DeferredSummary`、O(1) `ComingBundle` 零拷贝挂载、稳态异步 Present、`VICTORY_ASK_FIRST` 并行写监视、AVX2 `soft_read_wc` 与 4 KiB 写保护差分拷贝；
  - `texture::digest` 8 路 AES-NI 硬件哈希与 `victory-formats` Zen 4/5 AVX-512 BCPack/XMA 解码加速。
- **GPU 着色器与 Barrier 优化（`GPU-6A` / `GPU-6B`）**：合并 Draw/Dispatch 纹理状态 Barrier（`StateBarrierGuard`），消除有界循环冗余检查并裁剪 LDS 写越界 clamp。
- **NVIDIA DLSS、多后端帧生成与开箱即用观测**：支持 Win32 原生 GUI 启动器、NVIDIA Streamline（DLSS SR + RTX 40/50 DLSS FG 2x–6x）与 AMD FSR 3（2x）；内置 **F1** 实时设置菜单、**F3** 性能/CCD 核心占用监测面板、直接 GPU 硬件 NVENC 录制（`VICTORY_GPU_RECORD`）、原生 1:1 键鼠与全手柄支持。

---

## 运行环境要求

| 项目 | 最低 / 推荐要求 |
| --- | --- |
| 操作系统 | Windows 10 (22H2，需拉取 D3D12 Agility SDK 以支持 SM 6.6) 或 **Windows 11 x64（推荐）** |
| CPU | 支持 AVX2 的 64 位处理器（推荐 8 核以上 / 支持 AVX-512 或 3D V-Cache 处理器） |
| 内存 | **32 GB 及以上**（建议配合 SSD 页面文件，32 GB 主机请开启内存优化参数） |
| 显卡 | 支持 Direct3D 12 Shader Model 6.6 与 Mesh Shader（`D3D12_OPTIONS7`）的 **NVIDIA GeForce RTX 20/30/40/50 系列**（推荐 **RTX 4090 / 4090 D 24 GB**；DLSS 帧生成需 RTX 40+ 并开启 HAGS，3x–6x MFG 需 RTX 50） |
| 存储 | 高速 NVMe SSD（用于着色器/管线缓存与目标内容读取） |
| 编译工具（仅源码构建） | [Rust](https://rustup.rs)（工具链版本由 `rust-toolchain.toml` 自动固定）+ [Visual Studio Build Tools](https://visualstudio.microsoft.com/visual-cpp-build-tools/)（勾选“使用 C++ 的桌面开发”） |

---

## 预编译方式

> **强烈建议**：将日志、着色器缓存和存档重定向到仓库外的独立高速盘目录（不要占用系统 C 盘，也**严禁**将缓存或目标文件放入本仓库目录内）：
>
> ```powershell
> # 当前 PowerShell 会话生效
> $env:VICTORY_HOME = 'D:\victory-data'
> # 如需永久生效（设置后重开终端）
> setx VICTORY_HOME "D:\victory-data"
> ```
>
> 也可复制 `victory.example.toml` 为 `victory.toml`（已被 `.gitignore` 忽略），配置 `game_dir`、`cache_dir`、`data_dir`。所有路径必须位于仓库目录之外。

### 1. 从源码编译 `victory.exe`

```powershell
git clone git@github.com:MrHuangJser/VIctory-4090.git
cd VIctory-4090

# 编译正式发布版（日常游玩与性能测试，输出到 target\release\victory.exe）
cargo build --release --locked -p victory

# 可选：编译诊断版（开启 DRED、抓帧回放、细粒度性能统计，输出到 target\diag\victory.exe）
cargo build --locked --profile diag -p victory --features diagnostics
```

> 校验代码健康与资产合规（开发者推荐）：
> ```powershell
> cargo xtask policy
> cargo clippy --workspace --all-targets --locked -- -D warnings
> cargo test --workspace --locked
> ```

### 2. 获取第三方运行时 SDK（按需）

由于许可证限制，本仓库不包含任何 NVIDIA、AMD 或 Microsoft 的闭源二进制 DLL；编译阶段也不依赖它们。运行时按需执行一次对应脚本即可从官方渠道拉取并校验哈希/签名：

```powershell
# 拉取 NVIDIA Streamline / DLSS / DLSS Frame Generation（约 70 MB → nvidia-sdk\）
.\Get-NVIDIA-DLSS.cmd

# 按需：拉取 AMD FidelityFX FSR 3 帧生成 DLL（约 30 MB → amd-sdk\，适用于 RTX 20/30 或偏好 FSR 3）
.\Get-AMD-FSR.cmd

# 按需：仅 Windows 10 需要，拉取 Microsoft D3D12 Agility SDK（约 22 MB → target\release\D3D12\）
.\Get-D3D12.cmd
```

也可直接通过 `victory.exe` 内置命令拉取：`victory.exe get-dlss`、`victory.exe get-fsr`、`victory.exe get-d3d12`。

### 3. 离线预编译着色器与管线缓存

每次**首次运行新版本、更新显卡驱动或修改着色器翻译开关**后，驱动编译新管线会造成明显卡顿。推荐提前离线预编译并写入内容寻址缓存：

#### 方法 A：通过 PowerShell 脚本一键预编译（推荐，自动带入当前启动开关）

```powershell
# 仅离线预编译着色器 + 历史运行过的管线，完成后自动退出（不启动窗口）
.\scripts\play-foxhound.ps1 -Exe 'D:\MyContent\target.exe' -PreloadOnly

# 预编译全部已知管线（覆盖最全面，首次耗时较长，支持中断后断点续传）
.\scripts\play-foxhound.ps1 -Exe 'D:\MyContent\target.exe' -PreloadOnly -PreloadAll

# 如同时使用硬件光追，请加上 -HwRt 确保按 HWRT 对应的开关生成缓存
.\scripts\play-foxhound.ps1 -Exe 'D:\MyContent\target.exe' -HwRt -PreloadOnly

# 预编译完成后直接进入运行
.\scripts\play-foxhound.ps1 -Exe 'D:\MyContent\target.exe' -Preload

# 仅重新预热历史运行记录过的管线（换驱动后极速恢复）
.\scripts\play-foxhound.ps1 -Exe 'D:\MyContent\target.exe' -WarmUsed
```

#### 方法 B：使用 `victory.exe` 独立 CLI 预编译

```powershell
# 1. 离线将 RDNA2/GFX10 着色器全部转译为 PC DXIL 并写入 cache_dir
.\target\release\victory.exe shaders 'D:\MyContent' --jobs 16

# 2. 根据历史记录的管线清单预编译 D3D12 驱动 PSO 缓存（--used 仅预热实际绘制过的管线）
.\target\release\victory.exe warm --used --jobs 12

# 3. 组合命令：依次执行 shaders + warm（等价于脚本的 -PreloadOnly）
.\target\release\victory.exe preload 'D:\MyContent' --used --jobs 12
# 或预热全部已知管线：
.\target\release\victory.exe preload 'D:\MyContent' --all --jobs 12

# 4. 开发者验证：使用 dxil.dll 校验转译产物的 DXIL 合法性
.\target\release\victory.exe translate 'D:\MyContent' --validate --jobs 16

# 5. 清空着色器与管线缓存（保留设置、存档与日志）
.\target\release\victory.exe clear-shaders
```

> **提示**：预编译缓存按翻译器指纹、显卡与驱动版本隔离；如仅需释放空间或排查异常，可执行 `victory.exe clear-shaders`（或在 F1 菜单选择 `CLEAR SHADER CACHE`）。

---

## 启动方式

> 请在**普通权限**终端窗口中运行，勿以管理员权限盲目启动，避免路径与输入权限异常。

### 方式一：PowerShell 主力启动脚本（推荐）

`scripts\play-foxhound.ps1`（与 `scripts\play-nvidia.ps1` 为同一启动器）是功能最全的启动入口，若尚未编译 `victory.exe` 会在首次运行时自动触发 `cargo build`：

```powershell
# 1. 默认启动：Series X 配置，原生 2560x1440，DLSS Quality，不锁帧
.\scripts\play-foxhound.ps1 -Exe 'D:\MyContent\target.exe'

# 2. 开启 DLSS 质量 + DLSS 帧生成（RTX 40 支持 2x；RTX 50 支持 2x-6x）
.\scripts\play-foxhound.ps1 -Exe 'D:\MyContent\target.exe' -Dlss quality -FrameGen -FrameGenX 2

# 3. 原生 1440p + 硬件光线追踪（DXR 1.1），关闭 DLSS（纯原生画质）
.\scripts\play-foxhound.ps1 -Exe 'D:\MyContent\target.exe' -Res 1440 -Dlss off -HwRt

# 4. RTX 4090 / 32 GB RAM + 3D V-Cache 推荐高性能原生 HWRT 启动命令
.\scripts\play-foxhound.ps1 -Exe 'D:\MyContent\target.exe' -Res 1440 -Dlss off -HwRt -NoMenu -More @{
    VICTORY_SUBMIT_SPLIT      = '1'
    VICTORY_OFF_LINE          = '1'
    VICTORY_ASK_FIRST         = '1'
    VICTORY_SWEEP_AHEAD       = '1'
    VICTORY_TABLE_SAME        = '1'
    VICTORY_INDIRECT_BATCH    = '3'
    VICTORY_CARD_STEPS_JOIN   = '256'
    VICTORY_PLACED_FILLS      = '1'
    VICTORY_NARROW_BARRIERS   = '1'
    VICTORY_LAND_SKIP         = '1'
    VICTORY_SEND_BAR          = '1'
    VICTORY_SNAP_BESIDE       = '1'
    VICTORY_WC_BAR            = '1'
    VICTORY_WINDOWS_BAR_MB    = '6144'
    VICTORY_CARD_CPU_HEAP     = '1'
    VICTORY_WINDOW_KB         = '1024'
    VICTORY_WINDOW_TAILS      = '1'
    VICTORY_WAIT_SPIN         = '250'
    VICTORY_THIN_COALESCE     = '1'
    VICTORY_DUE_INDEX         = '1'
    VICTORY_CLOSE_LEAN        = '2'
    VICTORY_HW_RT_TUNE_FLAGS  = '1'
    VICTORY_SUBMIT_CORE_ALONE = '1'
    VICTORY_THIN_THREADS      = '8'
}

# 5. Series S 轻量配置（内部 1280x720，更低显存占用）
.\scripts\play-foxhound.ps1 -Exe 'D:\MyContent\target.exe' -SeriesS -Dlss balanced
```

### 方式二：32 GB 内存 + 硬件光追专用脚本

`scripts\play-memory-rt.ps1` 封装了 `play-foxhound.ps1`，默认开启硬件 DXR 光追与文件映射分页内存控制（未设置 `VICTORY_HOME` 时默认写入 `%LOCALAPPDATA%\victory\memory-rt`）：

```powershell
# 默认：Series X 4K 输出 + DLSS Performance + 2x 帧生成 + HWRT + 内存优化
.\scripts\play-memory-rt.ps1 -Exe 'D:\MyContent\target.exe'

# 原生 1440p + 关闭 DLSS/帧生成 + 保留 HWRT 与内存优化
.\scripts\play-memory-rt.ps1 -Exe 'D:\MyContent\target.exe' -Res 1440 -Dlss off -NoFrameGen

# 诊断模式（使用 diag 构建 + DRED 设备丢失面包屑定位）
.\scripts\play-memory-rt.ps1 -Exe 'D:\MyContent\target.exe' -Dred
```

### 方式三：一键批处理启动器

- **`PLAY_FRAMEGEN.cmd`**：交互式 1–6 模式菜单（自动查找目标目录或读取仓库内 `game_dir.txt`，自动校验备份存档与拉取 SDK）。
  - `PLAY_FRAMEGEN.cmd check`：仅检查环境与路径是否就绪。
  - `PLAY_FRAMEGEN.cmd 1`：直接以模式 1（Series X 1440p + DLSS Quality + 帧生成）启动。
- **`Play-MyRig.cmd`**（调用 `scripts\play-rig.ps1`）：自动检测本机提交内存、CPU 拓扑与显存并匹配参数；传入 `-Summary` 可直接解析日志输出帧率、卡顿与内存摘要。

### 方式四：单文件 `victory.exe` / CLI 直接运行

```powershell
# 1. 将 target\release\victory.exe 复制到目标目录中双击（等价于 victory.exe play）
# 2. 或在命令行显式运行：
.\target\release\victory.exe play --exe 'D:\MyContent\target.exe'

# 3. 底层原始启动（无预设包装，适合精细调试）：
.\target\release\victory.exe run 'D:\MyContent\target.exe' --console series-x --execute

# 4. 查看当前生效的缓存/存档/数据目录配置：
.\target\release\victory.exe config
```

### 方式五：通过 Steam 启动（手柄 / Steam Input）

若需要 Steam 覆盖层或 Steam Input 虚拟手柄映射：

1. 编译 Steam 包装器：`scripts\build-steam-launcher.cmd`（生成 `scripts\play-foxhound.exe`）；
2. 在 Steam 中选择 **添加非 Steam 游戏 → 浏览**，选中 `scripts\play-foxhound.exe`；
3. 在属性 → 启动选项中填入目标路径及参数，例如：
   ```text
   "D:\MyContent\target.exe" -HwRt -Dlss quality -FrameGen
   ```
   （也可写入 `scripts\play-args.txt`，每行一个参数；传递多个环境变量用逗号分隔：`-More VICTORY_GAMEPAD_LOG=1,VICTORY_AMBIENT=0`）。

---

## 启动参数与环境变量参考

### `play-foxhound.ps1` / `play-nvidia.ps1` 参数

| 参数 | 可选值 / 默认值 | 说明 |
| --- | --- | --- |
| `-Exe <路径>` | **必填** | 用户自备目标可执行文件的完整路径 |
| `-Build` | `release`（默认） / `diag` | 选择发布版或诊断版 `victory.exe`（`diag` 包含抓帧、时间线与 DRED 能力但略慢） |
| `-SeriesS` | 开关（默认关闭） | 切换为 Series S 配置文件（内部 1280x720，资源占用更低） |
| `-Res` | `1440`（默认） / `1080to1440` / `4k` | Series X 分辨率模式：原生 `2560x1440` / 内部 `1080p` 放大至 `1440p` / 原生 `3840x2160` |
| `-Dlss` | `quality`（默认） / `off` / `dlaa` / `balanced` / `performance` / `ultraperformance` | DLSS 超分辨率档位；`off` 为关闭 DLSS（使用原始渲染/原生放大） |
| `-HwRt` | 开关（默认关闭） | 开启原生 DXR 1.1 硬件光线追踪（`VICTORY_HW_RT=1`，同时关闭近似环境光 `VICTORY_AMBIENT=0`） |
| `-FrameGen` | 开关（默认关闭） | 启动时即开启帧生成（需同时开启 DLSS） |
| `-FrameGenX` | `2`–`6`（默认 `2`） | 帧生成倍率（RTX 40 原生最高 `2`；`3`–`6` 需 RTX 50） |
| `-FrameGenReady` | 开关（默认关闭） | 启动时初始化 Streamline 交换链但不输出插帧，便于在 F1 菜单内热切换（会略有帧率代价） |
| `-FgType` | `auto`（默认） / `dlss` / `fsr` | 选择帧生成后端：`auto` 在 RTX 40/50 用 DLSS FG、旧卡回退 AMD FSR 3；`fsr` 强制 FSR 3（最高 2x） |
| `-Fps` | `1`–`1000`（默认 `1000`） | 目标帧率上限；`1000` 表示解除帧率限制（并自动同步模拟步长），`30` 为主机原生速率 |
| `-FixedStep` | 开关（默认关闭） | 仅修改框架时钟（`VICTORY_FRAME_INTERVAL_US`）而不修改模拟步长 |
| `-Preload` | 开关 | 启动前执行 `victory preload` 预编译着色器与管线，完成后自动进入运行 |
| `-PreloadOnly` | 开关 | 仅执行预编译并退出，不启动主程序 |
| `-PreloadAll` | 开关 | 与 `-Preload` / `-PreloadOnly` 联用，预热全部已知管线（而不只是历史绘制过的管线） |
| `-WarmUsed` | 开关 | 仅运行 `victory warm --used` 预热历史用到的管线并退出 |
| `-Splash <文件或URL>` / `-NoPreloadWindow` | 字符串 / 开关 | 自定义预编译进度窗口背景图 / 关闭图形进度窗仅在控制台输出 |
| `-NoMenu` | 开关 | 忽略 `victory-settings.txt` 中 F1 菜单保存的配置，严格使用本次命令行参数（适合 A/B 基准测试） |
| `-More` | Hashtable 或 `NAME=VAL,...` | 追加或覆盖任意 `VICTORY_*` 环境变量；留空值（`NAME=`）可清除该开关 |

### `play-memory-rt.ps1` 专属参数

| 参数 | 说明 |
| --- | --- |
| `-NoHwRt` | 关闭硬件光线追踪（用于 A/B 对照） |
| `-NoMemory` | 关闭文件映射分页与自适应视图缓存策略（用于 A/B 对照） |
| `-Dred` | 自动切换到 `diag` 构建并开启 `VICTORY_D3D12_DRED=1` 与同步日志，用于定位 GPU 设备丢失 |
| `-NoRtEvict` | 禁用 HWRT 空闲结构驱逐（`VICTORY_HW_RT_EVICT=0`） |
| `-RtCheck` | 开启 BLAS/TLAS 生命周期自检（`VICTORY_HW_RT_CHECK=1`） |
| `-SubmitSplit` | 开启双线程提交准备/发送分离（`VICTORY_SUBMIT_SPLIT=1`） |
| `-PortConstants` | 开启 32 位原地常量堆（实验项，硬件光追下默认关闭） |
| `-NoCardStepsJoin` | 禁用常量环 GPU→GPU 拷贝合并 |

### `victory.exe` 核心子命令

| 子命令 | 用途 |
| --- | --- |
| `victory play` | 以内置预设启动当前目录或指定路径的目标程序（双击 `victory.exe` 的默认动作） |
| `victory run <exe> --execute [--console series-x\|series-s]` | 准备、映射、绑定并执行目标程序 |
| `victory preload [paths...] [--used \| --all] [--jobs N]` | 离线转译着色器并预编译 D3D12 驱动管线缓存 |
| `victory shaders [paths...] [--jobs N]` | 仅离线转译着色器至内容寻址缓存 |
| `victory warm [--used] [--jobs N] [--limit N] [--again]` | 根据管线记录表预热驱动 PSO 缓存 |
| `victory translate [paths...] [--validate] [--pipelines] [--jobs N]` | 批量测试着色器转译并用 `dxil.dll` 验证 |
| `victory clear-shaders` | 清除已生成的着色器与管线缓存 |
| `victory config` | 打印并校验当前生效的目录配置（`VICTORY_HOME` / `victory.toml`） |
| `victory get-dlss` / `get-fsr` / `get-d3d12` / `get-mfg` | 按需从官方上游拉取并校验运行时组件 |
| `victory upscaler-check [--validate] [--validate-framegen]` | 脱离目标程序单独验证本机 DLSS / Frame Generation 工作状态 |
| `victory pads [--seconds N]` | 实时打印已连接手柄与按键编号，辅助配置 `VICTORY_PAD_BUTTONS` |
| `victory inspect <file>` / `victory census` | 检查 PE 镜像结构、导入表与 HLE 覆盖率 |

### 常用 `VICTORY_*` 环境变量开关

> 所有 `VICTORY_*` 开关在启动时读取一次并缓存（标有 `LIVE` 的 F1 菜单项除外）。

| 分类 | 环境变量 | 推荐 / 典型值 | 说明 |
| --- | --- | --- | --- |
| **目录与显卡** | `VICTORY_HOME` | `D:\victory-data` | 统一指定日志、缓存、存档与配置的根目录（必须在仓库外） |
| | `VICTORY_CONFIG` | `D:\victory-data\victory.toml` | 指定自定义配置文件路径 |
| | `VICTORY_CACHE_DIR` / `VICTORY_DATA_DIR` / `VICTORY_GAME_DIR` | 绝对路径 | 分别覆盖着色器缓存、存档数据与目标文件目录 |
| | `VICTORY_ADAPTER` | `RTX 4090` | 多显卡环境下按名称子串指定 GPU 适配器 |
| **画质与光追** | `VICTORY_NATIVE_1440P` / `VICTORY_RENDER_1080P` | `1` | 原生 2560x1440 / 1080p 渲染放大至 1440p |
| | `VICTORY_HW_RT` / `VICTORY_AMBIENT` | `1` / `0` | 开启 DXR 1.1 硬件光追并关闭假环境光近似 |
| | `VICTORY_DLSS` / `VICTORY_DLSS_MODE` | `1` / `quality` | 开启 DLSS 及档位（`dlaa` / `quality` / `balanced` / `performance` / `ultraperformance`） |
| | `VICTORY_FRAMEGEN` / `VICTORY_FRAMEGEN_X` | `1` / `2`–`6` | 开启 DLSS 帧生成及倍率 |
| | `VICTORY_FSR_FRAMEGEN` | `1` | 开启 AMD FSR 3 帧生成（2x） |
| | `VICTORY_FRAME_INTERVAL_MS` / `VICTORY_TITLE_FPS` | `0` / `59` | 解除 30 FPS 间隔限制并同步模拟帧率 |
| **内存与性能** | `VICTORY_CARD_CPU_HEAP` | `1` | 将双侧 Shadow CPU 镜像放入可分页进程内存，大幅降低 32 GB 主机内存压力 |
| | `VICTORY_FILE_BACKED_PAGES` / `VICTORY_SHADOW_FILE` | `native` / `1` | 启用文件支持物理页与稀疏文件镜像（低内存/大场景防 OOM） |
| | `VICTORY_WINDOW_KB` / `VICTORY_WINDOW_TAILS` | `1024` / `1` | 使用 1 MiB 窗口粒度与尾部切分，显著缩减虚拟内存占用 |
| | `VICTORY_WC_BAR` / `VICTORY_SEND_BAR` / `VICTORY_WINDOWS_BAR_MB` | `1` / `1` / `6144` | 利用 RTX 4090 大容量 ReBAR / `GPU_UPLOAD` 显存加速写入与上传 |
| | `VICTORY_SUBMIT_SPLIT` / `VICTORY_ASK_FIRST` / `VICTORY_CARD_STEPS` | `1` / `1` / `2` | 异步提交拆分、写监视并行预询问、GPU 端常量环直拷 |
| | `VICTORY_SUBMIT_CORE_ALONE` / `VICTORY_THIN_THREADS` | `1` / `8` | 7900X3D/7950X3D 为提交线程保留独立 V-Cache 物理核 + 8 线程命令列表转译 |
| | `VICTORY_WAIT_SPIN` | `250` | 工作线程池短自旋等待（微秒），减少提交线程唤醒抖动 |
| **输入与调试** | `VICTORY_NATIVE_MOUSE` / `VICTORY_MOUSE_SENS` | `1` / `0.0015` | 原生 1:1 鼠标视角控制与灵敏度 |
| | `VICTORY_MENU_PAD` | `menu` 或 `1` | 允许手柄十字键操作 F1 菜单（`1` 额外支持 `L3+R3` 呼出） |
| | `VICTORY_KEEP_AWAKE` | `1`（默认） / `0` | 防止仅用手柄游玩时 Windows 自动息屏 |
| | `VICTORY_D3D12_DRED` / `VICTORY_LOG` | `1` / `info` | 开启 D3D12 DRED 崩溃诊断（需 `diag` 构建）与日志级别 |

---

## 运行内快捷键与交互说明

| 按键 | 功能 |
| --- | --- |
| **F1** | 打开/关闭内置设置菜单（方向键选择、`Enter` 确认，设置保存在 `victory-settings.txt`） |
| **F3** | 显示/隐藏实时性能与内存统计面板（FPS、帧生成倍率、提交耗时、GPU 占用、内存/显存） |
| **F8** | 实时切换载具视角自动回正绕过 |
| **F9** | 手动切换鼠标光标捕获 |
| **`[` / `]`** | 实时降低 / 提高 15% 鼠标灵敏度 |
| **`Alt + Enter`** | 切换无边框全屏（不使用独占全屏） |

---

## 延伸文档

- [docs/architecture.md](docs/architecture.md)：跨 crate 架构与数据流总览
- [docs/asset-policy.md](docs/asset-policy.md)：第一准则——零游戏资产仓库策略与静态检查规则
- [docs/dlss.md](docs/dlss.md)：DLSS、帧生成与 Streamline 详细开关说明
- [docs/memory-rt-journal.md](docs/memory-rt-journal.md)：本分支 32 GB 内存优化、DXR 硬件光追与性能迭代实验日志
- [docs/troubleshooting.md](docs/troubleshooting.md)：常见报错与排查指引
- [docs/windows-memory.md](docs/windows-memory.md)：32 GB 内存 / 8 GB 显存系统排查指南
- [docs/README-foxhound.md](docs/README-foxhound.md) / [docs/findings.md](docs/findings.md)：上游 foxhound 原版说明与历史实测数据

---

## 上游项目与社区致谢

本项目站在大量优秀开源工作与社区贡献者的肩膀上，保留完整 Git 提交历史，在此向以下所有上游项目与贡献者致以诚挚感谢：

- **[Marvisak/VIctory](https://github.com/Marvisak/VIctory)**（Marvisak 及全体贡献者）：奠定了加载器、HLE 运行时服务、Direct3D 12 后端与 RDNA2→DXIL 着色器重编译器的核心架构。
- **[readmet3xt-lab/foxhound](https://github.com/readmet3xt-lab/foxhound)**：提供了高性能 NVIDIA 基底、Series X 1440p 路径、Streamline/DLSS 集成以及大量关键架构重构。
- **[trustno1-coder/VIctory-NVIDIA](https://github.com/trustno1-coder/VIctory-NVIDIA)**：提供了 Windows NVIDIA 生态封装、F1 菜单、F3 统计面板、多倍帧生成、一键启动器与持续 PR 验证。
- **[dakisback2/VIctory-Nvidia-Linux](https://github.com/dakisback2/VIctory-Nvidia-Linux)** 与 **[Leslie-d-a/VIctory-NVIDIA-HWRT](https://github.com/Leslie-d-a/VIctory-NVIDIA-HWRT)**：提供了原生 DXR 1.1 硬件光追、着色器优化、AVX-512 格式解码与大量 CPU/GPU/内存优化思路及参考实现。
- 社区姊妹分支与先驱项目：**[fxceless/victory-fork](https://github.com/fxceless/victory-fork)**、**[avatarmanz/VIctory-7900XTX](https://github.com/avatarmanz/VIctory-7900XTX)**、**[codec-d/cool_fox](https://github.com/codec-d/cool_fox)**、**[DexNom/VIctory](https://github.com/DexNom/VIctory)**、**[Belobug/VIctory-Belobug-AMD](https://github.com/Belobug/VIctory-Belobug-AMD)** 及各上游 PR / Issue 贡献者。
- 第三方运行时技术栈（均归各自厂商所有，未包含在本仓库内，运行时由用户按官方许可自行获取）：
  - **NVIDIA Streamline / DLSS / Reflex**（NVIDIA Corporation）
  - **AMD FidelityFX SDK / FSR 3**（Advanced Micro Devices, Inc.）
  - **Microsoft DirectX 12 Agility SDK & DirectX Shader Compiler (DXC)**（Microsoft Corporation）

---

## 版权声明与法律风险规避

请在使用、编译、分发或二次开发本项目前仔细阅读并严格遵守以下声明：

1. **零受版权保护内容政策（Rule #1）**：
   - 本仓库仅包含开源兼容层源代码、构建脚本与技术文档。
   - 本仓库及任何构建/发布产物**绝不包含、不托管、不分发**任何受版权保护的游戏可执行文件、加密密钥、固件、模型、纹理、音频、视频、文本、着色器转储、反汇编代码或运行截图。
   - 仓库通过 `.githooks` 与 `cargo xtask policy` 对文件类型、体积、二进制魔数与长十六进制/Base64 片段进行强制静态校验（详见 [docs/asset-policy.md](docs/asset-policy.md)）。
2. **合法来源与独立研究用途**：
   - 本项目仅供**软件互操作性、图形 API（D3D12 / DXR）转译、着色器编译技术与系统性能优化的学术学习与技术研究**之用。
   - 用户必须自行合法持有目标软件副本，且不得借助本项目规避任何合法的版权保护措施或从事任何侵犯知识产权的行为。项目维护者不提供、亦不会协助获取任何受版权保护的文件。
3. **第三方闭源 SDK 隔离**：
   - 本仓库不随源码分发 NVIDIA（Streamline / DLSS）、AMD（FidelityFX FSR 3）、Microsoft（Agility SDK `D3D12Core.dll`）或第三方 Mod 的二进制文件。用户通过附带脚本自行从对应官方仓库下载上述组件时，须自行阅读并遵守各厂商对应的最终用户许可协议（EULA）。
4. **无隶属与商标声明**：
   - 本项目为独立开源项目，与任何游戏发行商、开发商、Microsoft / Xbox、NVIDIA、AMD 或任何其他硬件/软件公司均无任何隶属、合作、授权或背书关系。文中提及的所有产品名称、品牌及商标均归其各自合法所有者所有，仅作技术兼容性描述之用。
5. **免责与例外说明**：
   - 本软件按“现状（AS IS）”提供，不附带任何明示或暗示的担保（包括但不限于适销性、特定用途适用性及不侵权担保）；任何因使用本软件引发的数据损失、硬件异常或法律责任均由使用者自行承担。
   - 关于 `crates/victory-formats/src/bcpack-tables.bin` 的历史例外声明，请参阅 [docs/asset-policy.md](docs/asset-policy.md)；该文件不属于本仓库 GPL 许可代码范围。

---

## 开源许可

本项目沿用上游 VIctory 与 foxhound 的 **[GPL-3.0-or-later](LICENSE)** 开源许可证发布（[docs/asset-policy.md](docs/asset-policy.md) 中列明的唯一例外文件除外）。
