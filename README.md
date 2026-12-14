# VIctory-4090

> **语言 / Language**：**简体中文** | [English](README_EN.md)

**[下载 Windows x64 · victory.exe](https://github.com/MrHuangJser/VIctory-4090/releases/download/0.0.7/victory.exe)** · [0.0.7 更新说明](https://github.com/MrHuangJser/VIctory-4090/releases/tag/0.0.7) · [夜航启动器指南](docs/launcher-guide.md)

> **合规与版权声明摘要**：本仓库为开源的 Xbox Series X|S → Windows 原生兼容层与图形转译研究项目，**不包含任何受版权保护的游戏文件、可执行程序、密钥、美术/音频/着色器资源或反汇编转储**。运行所需的目标文件须由用户从合法渠道自行准备并置于仓库目录之外。详见文末 [版权声明与法律风险规避](#版权声明与法律风险规避) 与 [docs/asset-policy.md](docs/asset-policy.md)。

---

## 目录

- [项目来源与定位](#项目来源与定位)
- [核心特性与本分支优化](#核心特性与本分支优化)
- [运行环境要求](#运行环境要求)
- [预编译方式](#预编译方式)
  - [0. 下载 Windows 单文件版](#0-下载-windows-单文件版)
  - [1. 从源码编译 `victory.exe`](#1-从源码编译-victoryexe)
  - [2. 获取第三方运行时 SDK（按需）](#2-获取第三方运行时-sdk按需)
  - [3. 离线预编译着色器与管线缓存](#3-离线预编译着色器与管线缓存)
- [启动方式](#启动方式)
  - [方式一：原生启动器 GUI（推荐）](#方式一原生启动器-gui推荐)
  - [方式二：无界面按配置启动（`victory launch`）](#方式二无界面按配置启动victory-launch)
  - [方式三：底层 CLI 直接运行（调试用）](#方式三底层-cli-直接运行调试用)
  - [方式四：通过 Steam 启动（手柄 / Steam Input）](#方式四通过-steam-启动手柄--steam-input)
- [启动参数与环境变量参考](#启动参数与环境变量参考)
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

- **原生 DXR 1.1 硬件光线追踪（`VICTORY_HW_RT=1`）**：修复 DXIL `RayQuery` 矩阵操作码与 Committed 状态保护，强化 BLAS/TLAS 生命周期与延迟回收，支持零物化 `hwrt` 软视图几何读取（`vq_ms` 降约 85%）、收窄 HWRT Barrier，并修复阴影缓冲 WAR Barrier（`id=1332`）与 Enhanced Barrier 命令列表关闭校验（`HostList::close() -> 0x80070057`）。
- **32 GB 内存受控运行与原生 4K DLAA**：默认开启原生稀疏文件物理页（`VICTORY_FILE_BACKED_PAGES=native`）、按需 WC 堆（`wcdemand`）、`VICTORY_SOFT_VIEWS=1`、64 MiB `GPU_UPLOAD` `BarHeapPool`、`LOOSE_SPARE` 缓冲池与 `VICTORY_CARD_CPU_HEAP` 可分页镜像；在 4K 原生 / **4K DLAA** 下自动扩容 RT 堆并按需提交内存，显著压低 32 GB 主机的真实物理内存与提交内存峰值，避免 OOM 与高负载描述符死锁（已修复 `VIEW_SHARDS` 重入读写锁死锁）。
- **画质与贴图加载修复**：
  - 修复人物黑斑（`VICTORY_FAST_FLOAT=188` + `VICTORY_NAN_SCRUB=1`，禁用破坏精度的 `BINOP_FAST`/`FMAD`）、SM 6.0 `CARD_COMPARE` 波洗牌，以及跨提交/Barrier/UAV 同步导致的树冠与植被闪烁；
  - 并行场景贴图预加载（`TEX-1`：多线程并行准备 + 4 线程 / `192 MiB` 异步拷贝队列 + `O(1)` 池化与 `GetResourceAllocationInfo` 缓存），消除开场漫长白模等待。
- **CPU 提交、录制与双 CCD 调度加速（`CPU-10B` → `CPU-13B`）**：
  - 双 CCD `vcache_all` 隔离与线程优先级分层：主程序独占 CCD0 3D V-Cache 核心、`victory-submit` 独占独立核心，其余 Rust 后台/录制/拷贝线程全部隔离到 CCD1 并防止系统服务休眠核心（`VICTORY_CCD1_CORE_PIN=1`）；
  - `SharedRootSrvs` 跨列表共享只读根 SRV 槽位、64 字节紧凑 `ListView`、持久化 `cbv_made`、`TLS_DYNAMIC_SLAB`、256/2048 项 O(1) 直映 shadow 缓存，以及支持 `UPLOAD` 的 6 分片 `split_recording`；
  - `HostList::close()` 并行 `DeferredSummary`、O(1) `ComingBundle` 零拷贝挂载、稳态异步 Present、`VICTORY_ASK_FIRST` 并行写监视、AVX2 `soft_read_wc` 与 4 KiB 写保护差分拷贝；
  - `texture::digest` 8 路 AES-NI 硬件哈希与 `victory-formats` Zen 4/5 AVX-512 BCPack/XMA 解码加速。
- **GPU 着色器与 Barrier 优化（`GPU-6A` / `GPU-6B`）**：合并 Draw/Dispatch 纹理状态 Barrier（`StateBarrierGuard`），消除有界循环冗余检查并裁剪 LDS 写越界 clamp。
- **中英双语原生 GUI 启动器、DLSS / 帧生成与实时 HUD**：内置 Win32 原生双语启动器（支持左下角 **简体中文 / English** 免重启热切换与 `victory gui --config <toml>` 多配置隔离，使用说明见 [docs/launcher-guide.md](docs/launcher-guide.md)）；开箱默认启用 DXR 1.1 硬件光追与全部稳态引擎优化；支持 NVIDIA Streamline（原生 4K DLAA / DLSS SR + RTX 40 原生 FG 2× / RTX 50 MFG 最高 6×）与 AMD FSR 3（2×）；内置 **F3** 实时性能/内存/CCD 核心占用 HUD（支持启动器内 1:1 所见即所得预览）、直接 GPU 硬件 NVENC 录制（`VICTORY_GPU_RECORD`）、原生 1:1 键鼠与全手柄支持。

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

### 0. 下载 Windows 单文件版

1. 下载 [0.0.7 的 victory.exe](https://github.com/MrHuangJser/VIctory-4090/releases/download/0.0.7/victory.exe)，放入仓库外的可写目录。**只要这一个程序**，无需解压源码、安装 Rust 或选择修改器脚本目录。也可下载 [Release 页面](https://github.com/MrHuangJser/VIctory-4090/releases/tag/0.0.7)中的 Windows ZIP，里面是同一份程序、配置示例、双语说明与许可。
2. 双击启动「夜航」，选择自己合法持有的游戏程序。游戏本体不随包分发。需要 DLSS、帧生成、FSR 或 Agility SDK 时，进入「组件与缓存」按需安装。
3. **修改器默认关闭，仅限离线单机。** 在「修改器」开启「随游戏启用」，进游戏按 `F5` 或 `LB + ↑`。原版 v13 的 6 页、50 项、12 个书签位与运行库都已内置。首次使用若缺少版本数据，将从固定版本的 [VISE](https://github.com/letilav0/VISE/releases/tag/v0.4.0) 获取两份配置并校验；缓存有效时无需再次联网。可提前用下列命令准备，之后断网游玩。

在程序所在目录打开 PowerShell，对照 [SHA256SUMS.txt](https://github.com/MrHuangJser/VIctory-4090/releases/download/0.0.7/SHA256SUMS.txt) 中 `victory.exe` 一行检查文件。只有最后一条命令可能联网。

```powershell
Get-FileHash .\victory.exe -Algorithm SHA256
.\victory.exe trainer-check
.\victory.exe trainer-check --prepare
```

升级前退出旧版，替换 `victory.exe` 即可。旧配置会先备份，修改器需要重新确认；本机已有的书签和偏好不会写入发布包。`F6` 切换自由镜头，`F8` 记录快照；修改器开启时，画质重载和载具镜头回正改为 `F2`、`F11`。更多操作见[启动器指南](docs/launcher-guide.md#trainer-release)。

下文的 `target\release\victory.exe` 是源码编译路径。使用下载版时，在程序目录将命令开头的 `.\target\release\victory.exe` 换成 `.\victory.exe`。

### 1. 从源码编译 `victory.exe`

**普通源码构建不等于上面的单文件发行版。** 它提供完整启动器和宿主辅助，不含独立发布的修改器资源。需要原版菜单的玩家请直接使用发行版。发布构建见[维护者说明](docs/launcher-guide.md#trainer-release)。

开发者可从 [0.0.7 标签](https://github.com/MrHuangJser/VIctory-4090/tree/0.0.7) 获取启动器源码，从[菜单源码包](https://github.com/MrHuangJser/VIctory-4090/releases/download/0.0.7/victory-trainer-v13-source.zip)获取同版 Luau 源码及声明。玩家不需要下载这两个包。

```powershell
git clone git@github.com:MrHuangJser/VIctory-4090.git
cd VIctory-4090

# 常规源码构建，输出到 target\release\victory.exe
cargo build --release --locked -p victory

# 可选：编译诊断版（开启 DRED、抓帧回放、细粒度性能统计，输出到 target\diag\victory.exe）
cargo build --locked --profile diag -p victory --features diagnostics
```

> 校验代码健康、测试目录隔离与资产合规（开发者推荐；测试组织规范详见 [docs/testing-layout.md](docs/testing-layout.md)）：
> ```powershell
> cargo xtask policy
> cargo clippy --workspace --all-targets --locked -- -D warnings
> cargo test --workspace --locked
> ```

### 2. 获取第三方运行时 SDK（按需）

由于许可证限制，本仓库不包含任何 NVIDIA、AMD 或 Microsoft 的闭源二进制 DLL；编译阶段也不依赖它们。启动器在需要时会自动拉取，也可手动通过 `victory.exe` 内置命令从官方渠道拉取并校验哈希/签名：

```powershell
# 拉取 NVIDIA Streamline / DLSS / DLSS Frame Generation（约 70 MB → nvidia-sdk\）
.\target\release\victory.exe get-dlss

# 按需：拉取 AMD FidelityFX FSR 3 帧生成 DLL（约 30 MB → amd-sdk\，适用于 RTX 20/30 或偏好 FSR 3）
.\target\release\victory.exe get-fsr

# 按需：仅 Windows 10 需要，拉取 Microsoft D3D12 Agility SDK（约 22 MB → victory.exe 旁的 D3D12\）
.\target\release\victory.exe get-d3d12
```

### 3. 离线预编译着色器与管线缓存

每次**首次运行新版本、更新显卡驱动或修改着色器翻译开关**后，驱动编译新管线会造成明显卡顿。推荐提前离线预编译并写入内容寻址缓存：

- **启动器 GUI（推荐）**：在原生启动器中点击 **预编译 / Preload**，会自动套用当前启动器配置中的着色器与运行时开关，保证缓存键与实际启动一致；同一界面也提供 **清空着色器缓存**。
- **命令行**：

```powershell
# 1. 预编译（shaders + warm），--config 让缓存键与 `victory launch` 使用的配置一致
.\target\release\victory.exe preload 'D:\MyContent' --config "$env:VICTORY_HOME\victory-launcher.toml"

# 2. 预热全部已知管线（覆盖最全面，首次耗时较长，中断后可断点续传）
.\target\release\victory.exe preload 'D:\MyContent' --all --jobs 12

# 3. 分步执行：仅转译着色器 / 仅预热历史绘制过的管线（换驱动后极速恢复）
.\target\release\victory.exe shaders 'D:\MyContent' --jobs 16
.\target\release\victory.exe warm --used --jobs 12

# 4. 开发者验证：使用 dxil.dll 校验转译产物的 DXIL 合法性
.\target\release\victory.exe translate 'D:\MyContent' --validate --jobs 16

# 5. 清空着色器与管线缓存（保留设置、存档与日志）
.\target\release\victory.exe clear-shaders
```

> **提示**：预编译缓存按翻译器指纹、显卡与驱动版本隔离；如仅需释放空间或排查异常，可执行 `victory.exe clear-shaders`。

---

## 启动方式

> 请在**普通权限**下运行，勿以管理员权限盲目启动，避免路径与输入权限异常。

### 方式一：原生启动器 GUI（推荐）

> [夜航启动器操作指南](docs/launcher-guide.md) · [English guide](docs/en/launcher-guide.md)

双击下载的 `victory.exe`（等价于 `victory.exe gui`），首次选择游戏程序。也可用 `victory.exe gui --config <profile.toml>` 管理独立配置。

- **启动台**：顶部切换画质方案，底部预热或启动。偏好自动保存，左下角切换语言。
- **图形设置**：显示输出、DLSS、光追和帧生成共用同一套参数。可请求 2×–6×，实际倍率以运行时为准。高级画质有 9 类 88 项，支持搜索、批量调整、INI 导入与撤销。
- **组件与缓存**：分别检查 NVIDIA 原生包和可选的 MFG Unlocker。第三方组件需确认安装并手动启用，不保证提高原生倍率。
- **修改器**：[单文件发行版](docs/launcher-guide.md#trainer-release)把原版 v13 的 6 页、50 项及运行库打进 `victory.exe`。默认关闭，开启后按 `F5` 或 `LB + ↑`，不必选择脚本目录。只用于离线单机。普通源码构建不包含私有发行输入。
- **输入与 HUD / 设置**：配置控制器、查看 HUD 预览，或修改位置与外观。启动器配置保存在 `VICTORY_HOME` 下的 `victory-launcher.toml`（未设置时为 `%LOCALAPPDATA%\victory`）。

### 方式二：无界面按配置启动（`victory launch`）

复用启动器保存的 TOML 配置直接启动，不打开 GUI，适合脚本化与自动化基准测试：

```powershell
# 使用默认配置（VICTORY_HOME\victory-launcher.toml）
.\target\release\victory.exe launch

# 使用指定配置文件（例如为 A/B 对比准备多份配置）
.\target\release\victory.exe launch --config 'D:\victory-data\bench-launcher.toml'
```

### 方式三：底层 CLI 直接运行（调试用）

```powershell
# 无预设包装的原始启动，适合精细调试；开关全部通过 VICTORY_* 环境变量传入
$env:VICTORY_HW_RT = '1'
.\target\release\victory.exe run 'D:\MyContent\target.exe' --console series-x --execute

# 查看当前生效的缓存/存档/数据目录配置
.\target\release\victory.exe config
```

### 方式四：通过 Steam 启动（手柄 / Steam Input）

若需要 Steam 覆盖层或 Steam Input 虚拟手柄映射：在 Steam 中选择 **添加非 Steam 游戏 → 浏览**，选中 `victory.exe`，并在属性 → 启动选项中填入 `launch`（可追加 `--config <路径>`），即可跳过 GUI 直接按已保存配置启动。

---

## 启动参数与环境变量参考

### `victory.exe` 核心子命令

| 子命令 | 用途 |
| --- | --- |
| `victory gui [--config <toml>]` | 打开双语原生 GUI 启动器（无参数运行 `victory.exe` 的默认动作；可选指定独立配置文件） |
| `victory launch [--config <toml>]` | 按启动器 TOML 配置无界面启动目标程序 |
| `victory trainer-check` | 离线自检；另可单独指定 `--prepare` 补齐并验证版本数据，或 `--licenses` 查看许可 |
| `victory run <exe> --execute [--console series-x\|series-s]` | 准备、映射、绑定并执行目标程序（底层调试入口） |
| `victory preload [paths...] [--config <toml>] [--used \| --all] [--jobs N]` | 离线转译着色器并预编译 D3D12 驱动管线缓存 |
| `victory shaders [paths...] [--jobs N]` | 仅离线转译着色器至内容寻址缓存 |
| `victory warm [--used] [--jobs N] [--limit N] [--again]` | 根据管线记录表预热驱动 PSO 缓存 |
| `victory translate [paths...] [--validate] [--pipelines] [--jobs N]` | 批量测试着色器转译并用 `dxil.dll` 验证 |
| `victory clear-shaders` | 清除已生成的着色器与管线缓存 |
| `victory config` | 打印并校验当前生效的目录配置（`VICTORY_HOME` / `victory.toml`） |
| `victory get-dlss` / `get-fsr` / `get-d3d12` / `get-mfg` | 按需从官方上游拉取并校验运行时组件 |
| `victory upscaler-check [--device] [--present]` | 脱离目标程序单独验证本机 DLSS / Frame Generation 工作状态 |
| `victory pads` | 实时打印已连接手柄与按键编号，辅助配置 `VICTORY_PAD_BUTTONS` |
| `victory inspect <file>` / `victory census` | 检查 PE 镜像结构、导入表与 HLE 覆盖率 |

### 常用 `VICTORY_*` 环境变量开关

> 所有 `VICTORY_*` 开关在启动时读取一次并缓存；表中大多数性能优化与内存防护开关已在生产构建中内置默认开启，无需手动配置。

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
| | `VICTORY_HUD` / `VICTORY_HUD_POS` | `1` / `top-left` | 启动时默认显示 F3 性能 HUD 及停靠位置（支持 `top-left` / `top-right` / `bottom-left` / `bottom-right`） |
| | `VICTORY_KEEP_AWAKE` | `1`（默认） / `0` | 防止仅用手柄游玩时 Windows 自动息屏 |
| | `VICTORY_D3D12_DRED` / `VICTORY_LOG` | `1` / `info` | 开启 D3D12 DRED 崩溃诊断（需 `diag` 构建）与日志级别 |

---

## 运行内快捷键与交互说明

| 按键 | 功能 |
| --- | --- |
| **F3** | 显示/隐藏实时性能与内存统计面板（FPS、帧生成倍率、GPU/CPU 核心占用、内存/显存） |
| **F5** / **LB + ↑** | 开关原版修改器菜单；`Q / E` 或 `LB / RB` 切页 |
| **F6** | 默认重载画质；启用修改器后切换自由镜头，画质重载改为 **F2** |
| **Insert** / **Home** | 打开输入与画面辅助面板，快捷键可在启动器里选择 |
| **F8** | 实时切换载具视角自动回正绕过；启用原版修改器时改为 **F11**，**F8** 用于快照 |
| **F9** | 手动切换鼠标光标捕获 |
| **`[` / `]`** | 实时降低 / 提高 15% 鼠标灵敏度 |
| **`Alt + Enter`** | 切换无边框全屏（不使用独占全屏） |

---

## 延伸文档

完整的双语技术文档与分类日志请参阅 **[docs/README.md](docs/README.md)**。核心常用文档如下：

| 类别 | 文档 | 说明 |
| --- | --- | --- |
| **使用与配置** | [docs/launcher-guide.md](docs/launcher-guide.md) / [docs/en/launcher-guide.md](docs/en/launcher-guide.md) | 夜航启动器：侧栏、画质、组件和配置迁移 |
| | [docs/env-switches.md](docs/env-switches.md) | 完整 `VICTORY_*` 环境变量与内置生产默认值参考 |
| | [docs/troubleshooting.md](docs/troubleshooting.md) / [docs/windows-memory.md](docs/windows-memory.md) | 常见报错排查与 32 GB 内存 / 8 GB 显存系统指南 |
| **架构与图形** | [docs/architecture.md](docs/architecture.md) | 跨 crate 架构、执行数据流与导入解析总览 |
| | [docs/dlss.md](docs/dlss.md) / [docs/fork-ray-tracing.md](docs/fork-ray-tracing.md) | DLSS / 帧生成 / Streamline 与 DXR 1.1 硬件光追说明 |
| | [docs/replay.md](docs/replay.md) / [docs/wave64-folded.md](docs/wave64-folded.md) | 单帧录制回放（`diag` 构建）与 Wave64 折叠转译 |
| **规范与测试** | [docs/asset-policy.md](docs/asset-policy.md) | 第一准则——零游戏资产仓库策略与 `cargo xtask policy` 门禁 |
| | [docs/testing-layout.md](docs/testing-layout.md) | 三层测试目录规范（`src/` 纯实现代码 + `<crate>/tests/unit/` 白盒单测镜像） |
| | [docs/ai-research-guide.md](docs/ai-research-guide.md) | 外部规范检索矩阵、脱敏检索规则与视频/画质 QA 工作流 |
| **日志与归档** | [docs/journal/README.md](docs/journal/README.md) | 本分支 32 GB 内存优化、DXR 硬件光追与 Wave 级性能迭代日志 |
| | [docs/findings.md](docs/findings.md) / [docs/README-foxhound.md](docs/README-foxhound.md) | 跨显卡实测数据与上游 foxhound 历史归档说明 |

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
   - 关于 `crates/victory-formats/src/bcpack-tables.bin` 的历史格式表例外与 `examples/launcher-tab*.png`（本仓库开源启动器自绘界面图解，不含任何游戏内容）的显式白名单说明，请参阅 [docs/asset-policy.md](docs/asset-policy.md)；其中 `bcpack-tables.bin` 不属于本仓库 GPL 许可代码范围。

---

## 开源许可

本项目沿用上游 VIctory 与 foxhound 的 **[GPL-3.0-or-later](LICENSE)** 开源许可证发布（[docs/asset-policy.md](docs/asset-policy.md) 中列明的唯一例外文件除外）。
