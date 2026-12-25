# 镜中人物暗部：两条渲染路径对照

[English](../../en/journal/graphics/2026-12-16-mirror-dark.md) · [工程日志](../README.md)

## 2026-12-16-mirror-dark · R1

调查范围：Victory `c4f3e1fb` 加已有本地改动，`vodka-my-fork` `523c7fb`。用 `git status -sb`、`git log -1`、`rg` 和两份运行日志交叉核对。截图时间与 00:23、00:27（本地）两场相符，不能据此确定构建或帧号。用户另报关闭神经渲染也复现，排除其为必要条件。只查渲染，不改运行代码和配置。

PowerShell `Bitmap.GetPixel` 分别选取避开界面的区域，统计 8 位截图码值 `0.2126R + 0.7152G + 0.0722B`，不是线性光强。按 Victory → fork，镜外衣服中位数 59.1 → 56.4，镜中胸前 22.3 → 5.1（低于 8 的比例 0.0% → 95.1%），镜中额头 24.2 → 51.8。两图机位、可见背景和输出不同，不能逐像素相减；这是局部暗部层次丢失，不是整面均匀压暗。

[接续 J050](2026-12-06-interiors.md#j050)：`mirror.rs` 描述镜中独立视图先画材质，再分材质打光并叠加天空。两场硬件光追均开启；Victory 的 `mirror::light` 在 `hwrt::active()` 时返回 `false`，不能解释成它比 fork 多补了一层光。下一步对照两边浮点输出与材质写入。

## 2026-12-16-mirror-dark · R2

**历史管线。** 仓库外用 `cargo run --locked --offline -p victory-shader --example mirror_orig` 和 `--example mirror_stats` 只统计两边已有的缓存。按标签筛出的 1,194 个像素着色器容器按完整 BLAKE3 一一匹配。检查 `color_outputs` 的紧凑导出条件，0 个需要把紧凑序号改映到非连续槽。不是逐帧记录，也不能由此排除运行时视图绑定错误。

两边各 30 条镜面材质光照管线均将浮点颜色写到 `R11G11B10_FLOAT`，另有 `R32_UINT`，对 `D16_UNORM` 用 `EQUAL`；材质掩码管线写深度。见 [DXGI_FORMAT](https://learn.microsoft.com/en-us/windows/win32/api/dxgiformat/ne-dxgiformat-dxgi_format) 和 [D3D12_COMPARISON_FUNC](https://learn.microsoft.com/en-us/windows/win32/api/d3d12/ne-d3d12-d3d12_comparison_func)。30 个光照、2 个掩码、2 个天空或大气和 1 个时序着色器用两边的 `emit::translate` 离线翻译，原版和实验组均 35/35 通过 `dxil.dll` 验证。这不能证明像素内容正确，也不代表这 35 个都在截图帧运行。

**可复现实验。** 接续 [J028](early-visuals.md#j028)，不是把历史皮肤问题当成此次根因。两边的 `emit/lower.rs::Lower::export` 不同：Victory 在浮点颜色写出前执行 `scrub_nan` 和 `clamp_hdr`，fork 这一步直接输出。只在仓库外 fork 副本的 `Target::Color(0)` 浮点像素分支，按位检测并将非有限值替换为零，不改有限值、整数或深度。不是仅限镜子的修复，未部署。

- `cargo test --offline --locked -p victory-gpu --lib mirror::tests::` 3 通过；fork 的 GPU 定向套件 23 通过，均非游戏复现。
- 仓库外 `cargo test --locked --offline -p victory-shader --lib -- mirror_probe --test-threads=1 --nocapture`。初版合成程序误用反向减法，常规列断言失败（101）；对照两份 `gfx10/opcodes.rs` 更正为乘法。4×4 三角形，构造首列为零、其他列非零的分母，输出乘倒数和倒数。按 [Direct3D 浮点规则](https://learn.microsoft.com/en-us/windows/win32/direct3d11/floating-point-rules) 故意产生非有限值，不是假定游戏输入也如此。
- 在硬件 GPU 和 WARP 各读回一次 `R11G11B10_FLOAT`，fork 非有限像素 A → B → 撤回均为 4/16 → 0/16 → 4/16，Victory 始终 0/16。有限对照列两边一致；仅关闭 fork 的 `FAST_FP` 仍为 4/16。三个阶段均退出 0，回滚哈希与原件一致，补丁可重建实验副本。没有把合成读回当作游戏已修复。

**待证实。** 在同一机位用 [PIX 像素历史](https://learn.microsoft.com/en-us/windows/pix/gpu-captures/inspect-pipeline-state) 比对黑块和邻近正常像素。先查材质掩码和深度是否让光照通过，再查首个浮点颜色目标及镜面时序处理前后。若根本没写入，查覆盖和深度；若已写入且数值有限但偏暗，查法线、阴影和间接光探针；仅在首次出现非有限值时回查其来源和后续扩散。未启动游戏，未做同机位画面或 FPS A/B，两个仓库的生产代码及原配置均未改。

复核：首次双语代码标识符顺序检查发现英文两处顺序相反，已调整。两版 34 个行内标识符、4 个外链、2 个记录标题一致，8 个本地链接及锚点和 4 个目录入链有效，原目录的已有改动保留。`git diff --check` 通过。临时构建目录运行检查遇到 `LNK1104`（101），使用仓库默认构建目录重试。`cargo xtask policy` 记录前后均退出 1：`crates/victory-loader/src/heap_sites/frame_users.rs` 既有的 2022 位十六进制连续串；未改白名单。

## 2026-12-16-mirror-dark · R3

按用户要求，向 `vodka-my-fork` 的 `523c7fb` 工作树应用 R2 仓库外验证的同一份补丁，仅 `crates/larp-shader/src/emit/lower.rs` 的 `Lower::export` 增加 13 行。条件为 `self.s.pixel`、`Target::Color(0)` 和 `.f32`，各分量按位检查，`NaN`、`±Inf` 置零。未加有限值钳制，不改其他槽、整数写出和深度。这项保护未按场景限定，其他像素着色器也可能受影响。未更改 Victory 的运行代码。

`git diff --check` 及反向应用检查通过。运行 `cargo test --locked --offline -p larp-shader --lib --features host -- color_output_tests:: zero_denormals_infinities_and_nans_keep_the_quotient fast_fp_is_on_by_default_and_can_be_disabled --nocapture`，5 通过。再次用 R2 的 `mirror_probe` 直接链接修改后的 fork：硬件 GPU 和 WARP 的异常像素均为 0/16，与此前基线 4/16、实验版 0/16、撤回 4/16 对应。另将修改后的文件复制到仓库外实跑 `ROLLBACK.sh`，SHA256 恢复为基线；工作树保留保护。

按发布参数构建 `523c7fb1da3c-mirror-82514c`。首次链接因全局 Cargo 指定的临时目录不存在而失败（`LNK1104`，101）；只向本次命令传入外部临时目录，未改全局配置。`cargo --config <override> build --release --locked --offline -p larp --target x86_64-pc-windows-msvc` 成功，使用 `x86-64-v3`、fat LTO、1 个代码生成单元，耗时 4 分 36 秒。仅链接器创建导入库提示。`vodka.exe --version` 输出 `vodka 0.7.5`，`prepare-shaders --help` 退出 0；已核对新核心构建标识和保护代码标记。独立便携目录复用现有启动器和配套文件，逐一核对 329 个文件；仅更改配置副本的 `paths.larpExe` 和 `paths.cacheDir`。共用游戏数据和存档，使用新的独立着色器缓存，未预热。原安装、启动器和启动配置哈希未变。

未打开 GUI、未进游戏或测 FPS。下一步退出原版启动器，打开试验版启动器并准备着色器，同存档、机位和光照对照；结束后退出测试版，打开原版即可切回。不是镜面修复验收。

两版互链、章节、命令和两仓差异检查通过。`cargo xtask policy` 仍退出 1，仅报告 R2 已记录的 `frame_users.rs` 问题。

## 2026-12-16-mirror-dark · R4

用户反馈：正常该有阴影的部位压得过黑。两张测试版截图文件的本地时间为 01:20:05、01:20:23。用 `Get-Process`、`Get-FileHash` 和 `rg` 交叉核对：本次进程指向 R3 的测试核心，磁盘哈希匹配；启动日志标记为 `523c7fb1da3c-mirror-82514c`，硬件光追开启。附近 5 次汇总均报缺少宿主管线和间接执行丢弃为 0，不等于逐像素渲染正确。

`Bitmap.GetPixel` 沿用 R1 的 8 位截图加权码值。对齐镜框，取避开文字的 95×68 区域：第一张是胸前衣料，中位数 6.7；抱臂后变为前臂，58.6。镜外墙面 118.3 → 117.8，背部衣料 74.0 → 74.3，镜中肩部 65.6 → 67.8。暗部随遮挡内容变化，不像镜面下部固定发黑。原版与测试版放下手臂时，镜中胸前与镜外背部之比分别为 5.1/56.4 ≈ 0.090、6.7/74.0 ≈ 0.091。机位、光照与衣料朝向不同，这不是线性光强或严格的开关对照。**R3 保护不足以消除实景黑块**，不能把较亮的脸归功于它。没有新的帧率对照或视频验收。

代码线索：`larp-shader/src/emit/by_hash/code.rs` 的 #2806 对局部光阴影掩码调整了可见度与类别的位序。按该注释给定的单字节读取示例，完全遮挡且类别为 3 时，调整前后分别是 192/255 和 3/255；这是掩码读值，非镜面亮度，也不能说明哪个值更正确。相关 7 个计算着色器替换均在本次日志出现，但 `pipeline/make.rs::ready` 不把计算管线记入绘制历史，尚不能证明镜中材质采样了该掩码。另一条线索是 [镜面间接光](2026-12-06-interiors.md#j050)：直射光被挡后，检查探针是否提供足够的漫反射照明，见 [NVIDIA DDGI](https://developer.nvidia.com/blog/an-engineers-guide-to-integrating-ddgi/)。

本轮只读核查，未改运行代码或设置。下一步固定机位和姿势，在 `F10` 的 `Untested` 页一次只改一项：先对照 `rt_dynamic_shadows`，恢复后若 `rt_local_shadows` 原为中或更高，再对照低档，最后恢复。两项均标为未验证，确认实际生效；若无差异，抓取镜面独立视图的光照写入，区分阴影可见度、间接光和后续合成。

## 2026-12-16-mirror-dark · R5

启动器三项均为自动。用 `Get-Content` 和 `rg` 核对唯一的 `settings.ini`：`rt_local_shadows`、`rt_lod_light_shadows`、`rt_dynamic_shadows` 显式覆盖共 0 项。`larp-game/src/settings.rs` 与 `larp-hle/src/settings.rs`：自动沿用游戏值，不等于开或某个固定档位；游戏有值可读时，`F10` 可显示 `title (...)`。无需整体重置。以自动为基线，同机位先单独关闭动态阴影；如自动本来就是关闭，改用明确的开、关对照。恢复自动后单测局部阴影低、中，远处灯光始终自动。启动器改动下次启动生效；测试后恢复自动。只读检查，未修改设置、未运行新一轮游戏。

## 2026-12-16-mirror-dark · R6

接续 R4、R5。用 `rg` 和 `Get-Content` 复核测试版 `523c7fb1da3c-mirror-82514c` 启动日志。用户在 F10 确认局部阴影自动为低；上一场首次应用也显示游戏给出的值是低。01:29:59（本地）场次启动时 `rt_dynamic_shadows` 从游戏的开改为关，没有强制 `rt_local_shadows`。截图文件写入时间 01:31:21，早于后续切换。按相邻日志时间，约 01:32:13 动态阴影开，01:32:23 局部阴影调至超高，01:33:15 调回低，01:33:19 动态阴影关。日志说明设置已交给引擎，不代表某个绘制一定切换路径。用户观察低与超高无明显差别，没有超高档截图配对；不把本图当成超高档。

对比 R4 双臂放下的自动组与本次关闭组，`Bitmap.GetPixel` 复算 8 位加权码值，避开提示的 95×68 镜中胸前区域中位数 6.7 → 10.8，关闭后低于 16 的像素仍占 97.6%；镜中额头 69.9 → 70.4，镜外墙面 118.3 → 118.6。机位不同，不能将差值归因于开关。关掉动态阴影没有消除黑块。R4 的 #2806 注释针对中档及以上局部阴影的方块现象，本次低档已复现，下调该假设优先级，不排除其他阴影因素。

不用再测自动与低。建议仅把动态阴影改回自动；本轮未改设置或运行代码，未启动游戏。下一步同帧检查镜面材质光照的首次颜色写入及合成前后：若写入已经偏暗，分开核查法线、遮挡和间接光；若写入正常，再查时序与合成。

## 2026-12-16-mirror-dark · R7

**范围。** 继续 R6，比较 Victory `c4f3e1fb` 工作树与 fork `523c7fb` 加 R3 守卫。未改两仓生产代码，未操作运行中的游戏。用 `rg`、仓库外 `cargo run --offline --locked` 和 `cargo test --offline --locked` 读取两个缓存的元数据。按镜面、探针及辐照度相关标签选取的 101 个容器，两边内容摘要全部相同。用 fork 的 `pipeline/created.rs::indexed_key` 与测试目录的绘制历史交叉核对：30/30 条镜面材质光照管线都有请求记录。历史跨场次，不证明具体像素执行了哪个分支。

**镜面读取。** 两边均是独立视图。Victory 的 `ambient.rs::runs` 在硬件光追下还需要显式启用估计和区间限制；`mirror::light` 则直接返回。对 30 个光照着色器做静态数据流回溯：每个都有两处零级采样，从同一逻辑 `Texture2DArray` 表项取出六个分量，参与球谐常量项（基础环境光）计算，并能追溯到 RGB 输出。两边采样器描述和这些读取的逻辑位置一致。不能从逻辑位置得知每次绘制具体绑定的纹理和切片，也不是所有探针都必经同一张 3D 纹理。

- Victory 的 `Lower::handle` 通过描述符堆索引访问。fork 的 `promoted_table_srv_info` 和 `promoted_bundle_slot` 默认将该项与其他 SRV 合并，每个程序共 37–45 项。普通纹理转单切片数组有专门处理，不能假定一定出错。但 `promoted_table_view_slot` 在缺少表、记录无效或类型不匹配且无法适配时可能返回空视图。[D3D12 空 SRV](https://learn.microsoft.com/en-us/windows/desktop/api/d3d12/nf-d3d12-id3d12device-createshaderresourceview) 读零，受光部分仍可能有直射光而阴影失去补光。**没观测到该表项实际为空**；部分日志受统计开关限制。
- 两个 SH 积分程序中，两仓分别识别出 3、6 次程序内常量表访问，均无原始内存回退。Victory 的整波同步和 fork 的半波归约、批量读通道策略不同，不能仅凭实现不同断言漏掉一半贡献。

**屏幕探针和遮蔽。** fork 在 R6 截图前记录了两条采样和一条时序 GI 计算程序替换。采样按空间、法线、平面和深度筛选探针，使用弯曲法线调整球谐可见锥；时序里的 `ao4` 参与历史置信度，并非直接把当前漫反射乘四次遮蔽。不能把屏幕空间结果直接等同于镜面材质读取的数组。[NVIDIA 探针参考](https://raw.githubusercontent.com/NVIDIAGameWorks/RTXGI-DDGI/main/rtxgi-sdk/shaders/ddgi/Irradiance.hlsl) 仅用于区分可见度、方向和权重。

仓库外从两份替换 HLSL 提取系数表达式，以 `dxc -T cs_6_6 -O3 -HV 2021` 编译，在 WARP 各跑 9 个合成输入。固定指数与遮蔽权重为 1，弯曲法线长度 0.5、0.99、1.0 时，相对常量项权重分别为 0.75、0.9999、0。边界跳变存在，但共同输入的两份程序也有负一分支与一减平方结构；不是 fork 独有错误的证据。测试不含真实探针、其他球谐项、天空光或镜面合成。

**隔离验证。** fork 默认 A/A 与 `LARP_PROMOTE_TABLE_SRVS=cs` 的 B 对照，38 个程序三轮全部通过 `dxil.dll`。A/A 的 38 个输出一致。B 的 30 个镜面光照、2 个材质掩码和 1 个镜面时序翻译结果改变，相关数组进入合并表的光照程序数从 30 降到 0。抽查的 5 个计算程序（二采样、一时序、二积分）翻译结果及所查绑定信息未变。这是离线翻译比较，不是帧回放。两种模式下数组视图、描述符、缓存和替换声明定向单测均为 6/6。全局 `LARP_PROMOTE_BINDINGS=0` 会同时影响需要提升绑定的替换着色器，不用它隔离本问题。

仓库外 `Start-Mirror-GI-B.cmd --check` 返回 `vodka 0.7.5`，父进程环境未变，未实际启动 GUI。退出原有游戏和启动器后用 B 脚本，同一存档、光照、姿势对照；退出后直接开 R3 启动器恢复 A。开关影响其他图形阶段，可能重建缓存。若改善，再将分支限于镜面光照；若不改善，优先核实实际数组内容、遮蔽及合成前的光照结果。未做游戏画面和 FPS 验收。外部工具初次缺少绑定声明文件、一次借用生命周期报错，补齐文件和修正签名后重跑通过。

检查：双语链接、命令与 `git diff --check` 通过；`cargo xtask policy` 仍仅因 R2 的 `frame_users.rs` 既有规则命中退出 1。

## 2026-12-16-mirror-dark · R8

### 绑定对照的实景反馈

接续 R7。用户报告 B 启动后暗部依旧黑。核对 02:01:07 启动的 `523c7fb1da3c-mirror-82514c` 与 02:06:00 截图。仓库外 `cargo run --offline --locked` 以当次设备上限重算 A/B，按 `shader_cache.rs` 的 `VSH5` 摘要校验 19,516 条像素与计算缓存（0 校验失败），比较实际 DXIL 的完整摘要。30 个光照与 3 个掩码和时序程序的 A 结果在本次启动前命中，B 结果全在启动至截图之间命中，B 光照文件写入在启动器开始后 108–111 秒。可确认 B 翻译进入缓存，不代表每个程序都在该截图帧执行。

沿用 R4 的 `Bitmap.GetPixel` 码值采样：测试版默认与 B 的镜中肩部 65.6 → 63.5，95×68 胸前 6.7 → 6.5，B 中低于 16 的像素占 99.7%。机位和装扮不同，不做逐像素差分。取消图形阶段的表 SRV 提升没有消除黑块，下调仅由提升绑定引起的假设。不要继续重复这一开关。

### 按键分段诊断

用户选择制作只针对镜面光照的诊断版。使用 fork `523c7fb` 加 R3 守卫的独立仓库外副本。仅在副本的 `larp-gpu/src/passrec.rs` 中增加镜面模式，测试放在 `tests/unit/mirror_stage_r8.rs`。本地计划核对两边缓存，只选取 30 个镜面光照、1 个镜面天空和 1 个镜面时序程序。按一次 `F8`，延后三个呈现计数选取一个录制周期，预留四个呈现计数给后续提交，自动关闭。每次运行最多四次请求，相隔至少 180 帧，读回池上限 384 MiB。

采用现有资源状态跟踪、拷贝屏障和提交完成检查，参照 [D3D12 纹理拷贝](https://learn.microsoft.com/en-us/windows/win32/api/d3d12/nf-d3d12-id3d12graphicscommandlist-copytextureregion) 及 [读回同步](https://learn.microsoft.com/en-us/windows/win32/direct3d12/readback-data-using-heaps)。在首个材质光照前找同尺寸输入、材质深度和 R7 的探针数组；记录标准、皮肤和毛发光照绘制后的首个目标，以及天空前后、时序输入与输出。只把分块统计、提交顺序、资源别名和缺失原因保留在仓库外，不写整帧图像、原始读回包或常量数据。探针只观察子资源 0，不代表受影响像素实际采样的层。录制周期不等于提交帧；必须按帧、别名和实际区域核对。没有读回不能当作黑色。

合成测试：初次生成计划漏匹配天空，首次编译测试的模块相对路径错误，两次均退出 101，更正后重跑。原始及回滚副本各 1 项对照通过，修改后 5 项通过。独立 D3D12 测试用两次受控清除模拟前后状态，显式运行原先忽略的读回项，真实 16×8 浮点目标读回正常。离线分析确认同一目标从 0/128 到 128/128 个纯黑像素。这不是游戏中的检测结果。补丁重建和回滚字节校验通过。

构建：`cargo build --release --locked --offline --target x86_64-pc-windows-msvc -p larp --bin vodka --features diagnostics`，本地临时目录覆盖沿用 R3，8 分 05 秒，只有导入库创建提示。独立包 `523c7fb1da3c-mirror-stages-r8` 核心已核对构建标识和 SHA256，`--version`、`prepare-shaders --help` 成功。首次字符串检查要求完整阶段短名而失败，改为核对可执行文件中的构建、按键、计划、输入与网格标记，以及源码和合成读回中的实际阶段名。仅测试声明的相对路径在编译期间修正，发布路径不含单元测试。

复用并核验 329 个启动器和运行依赖文件，使用独立着色器缓存，共用存档和设置，旧包未覆盖。下一步退出旧版，直接打开诊断版启动器，不用 B 脚本；到镜前按一次 `F8`，保持不动约 10 秒，退出后检查 `Mirror-Reports` 中的 `index.txt`、`grids.txt` 和 CSV。备用 `Capture-Mirror.cmd` 仅发送按键的等价请求；时序后到最终显示之间需结合用户同期截图。未替用户启动游戏，不能提前判定黑块在哪一步出现；不以诊断版测 FPS。回退只需退出后打开原启动器。双语及差异检查通过，`cargo xtask policy` 仍因 R2 已记录的 `frame_users.rs` 告警退出 1。

## 2026-12-16-mirror-dark · R9

**本次结论修正 R4、R6 和 R7 的优先级。** 用户在 R8 实机采集后退出。镜中胸前在这一帧从有亮度变为大面积纯黑的区间是**镜面时序抗锯齿（TAA）的当前帧输入到输出**。不是天空合成时丢光，也不是本帧光照结束时已经全黑。不能据此排除上游影响暗部亮度，也未证明最初的黑值由哪条指令或哪一帧产生。

- 运行 `523c7fb1da3c-mirror-stages-r8`，本地 02:43:59 接受按键，录制帧和提交帧同为 32797。用 `Inspect-Mirror.ps1`、`index.txt` 和 `grids.txt` 核对，32 次绘制在同一提交、同一列表，顺序为 30 次材质光照、天空、镜面 TAA。16 个引用对应 15 份实际网格；`taa-input-1` 复用先前的材质输入，不是漏采。15 份网格的非有限值计数都为 0，只代表观测点。
- 在 2560×1440 的镜面目标内，按材质轮廓选取胸前 80×80 区域，100 个 8×8 块。纯黑指三个通道都为零，直接汇总 `zero_rgb`，不从显示亮度倒推。亮度为分块 RGB 均值加权后的中位数。前几次分材质绘制还没填完衣料，不能把早期空白当作黑块根因。
- 第 14 次绘制后该区域已非黑，100 块与光照结束时完全相同。资源 8 的天空前、天空后、`taa-input-2` 三份完整 CSV 的 SHA256 相同。这个当前帧输入纯黑 0/6400，中位数 0.017681，最暗像素的加权值 0.007816。同期另一输入 `taa-input-3`（资源 9）已是 6399/6400 纯黑；`temporal-after`（资源 10）也是 6399/6400，二者中位数均为 0。两者各自仅有的非黑像素分属相邻块，不是逐块复制。两路输入并列，不能误画为前后两步。
- 仓库外 `py -B verify.py` 与 PowerShell 独立求和一致。缩小到 64×64、扩大到 96×96，当前帧输入均为 0 个纯黑像素，输出分别为 4095/4096、9215/9216；墙面参照区前后均为 0/5120。没有把整张目标未使用的黑区计入人物。分块热图和报告保留在仓库外。

**下一步。** 资源 9 形态与历史缓存相符，但单帧不能确定其生产者、重投影坐标或历史权重。优先只对镜面 TAA 比较当前帧直通与原混合，并记录历史重置前后连续帧，区分历史延续和当前帧数值处理。未改生产代码、设置或诊断包，未另跑游戏；无需回滚。

双语链接、标题与 `git diff --check` 通过；`cargo xtask policy` 仍因 R2 已记录的 `frame_users.rs` 问题退出 1。

## 2026-12-16-mirror-dark · R10

接续 R9。按用户要求，以 `vodka-my-fork` 的 `523c7fb` 工作树（含 R3 非有限值保护）为 A，仓库外副本为 B。986 个源文件和构建输入逐一比对，唯一区别是 `crates/larp-shader/src/emit/lower.rs`。在 `Lower::run` 按 R8 记录的镜面时序像素程序身份分支，`mirror_current_binding` 还要求单一浮点颜色输出、有效的位置输入和唯一固定的二维 RGB 直接读取。条件不符沿用原翻译，不改全局 TAA、镜面材质、GI、天空和其他渲染开关。

R9 的 `taa-input-2` 是筛选同尺寸纹理后的序号，不是描述符编号。用资源追踪解析当前帧输入：五个二维纹理中唯一同时有直接 RGB 读取和四次采样的表项。另一个 RGB 表项只有采样。用 `mirror_current` 保留原绘制、裁剪和输出目标，由 [SV_Position](https://learn.microsoft.com/windows/win32/direct3dhlsl/dx-graphics-hlsl-semantics) 取当前像素整数坐标，在第 0 级用 [Texture2D.Load](https://learn.microsoft.com/en-us/windows/win32/direct3dhlsl/dx-graphics-hlsl-to-load) 读取并写出，不重投影、不混合历史，不是跳过整次绘制。

- 仓库外 `cargo run --offline --locked`，同一输入 A → B → 撤回：目标默认变体的表 SRV 数为 5 → 1 → 5，撤回哈希一致，补丁重建 B。48 个程序三轮均通过 `dxil.dll` 验证。仅镜面时序程序的 DXIL 及所查绑定信息改变；其余 47 个含 30 个镜面光照、8 个其他相关时序样本均一致。普通、瘦绑定和四像素掩码变体均验证通过。用缓存中匹配的顶点阶段对照，硬件和 WARP 均能建立通用测试管线。
- `cargo test --offline --locked -p victory-shader --lib -- r10_mirror_current_texel_roundtrip --nocapture` 用外部测试工具驱动 fork 的目标像素程序，使用合成顶点和纹理。两种设备在 `R11G11B10_FLOAT` 上各绘制两次，改变无关描述符，偏移裁剪区内 6,400 像素和区外 4,193 像素均零差异，包含 6,333 个暗部样本。不是游戏实测。
- `cargo build --release --locked --offline --target x86_64-pc-windows-msvc -p larp --bin vodka`，R3 的临时目录覆盖，5 分 17 秒，只有导入库提示。核对 `523c7fb1da3c-mirror-current-r10` 标识、核心哈希、329 个配套文件与启动路径；`--version` 返回 `vodka 0.7.5`，`prepare-shaders --help` 成功。新便携包只改配置副本的核心和缓存路径，共用存档和画质设置。非诊断版，未替用户启动游戏，未比较实景或 FPS。
- 直接打开 R10 启动器，固定存档、机位和姿势对照 R3，不用 B 脚本或 F8。退出后打开 R3 启动器即可撤回。若暗部恢复，只能说明绕过时序处理有效；历史源、重投影和混合仍待分别定位。
- 两版链接、命令与 `git diff --check` 通过；`cargo xtask policy` 仍仅报 R2 的 `frame_users.rs` 既有问题，退出 1。

## 2026-12-16-mirror-dark · R11

- 用户实机截图对照。用 `Get-FileHash` 和启动日志核对 `523c7fb1da3c-mirror-current-r10`。仓库外 `cargo run --offline --locked` 用本次缓存的目标输入重译，核对 `mirror_current`：1 个当前帧表 SRV、0 采样器。1,027 条像素缓存中恰有 1 条 DXIL 逐字节一致，条目摘要通过。缓存不是单次绘制跟踪。
- 用 `Meter` 比较 R7 B 和 R10 同装扮、提示下方约对应的胸前区域（95×68）。按 8 位截图码值加权，亮度中位数 6.5 → 41.5，低于 16 的比例 99.7% → 0.0%。肩部 63.5 → 66.3，镜外墙面 123.9 → 119.0。口袋和扣子重现，不像整幅提亮。机位不同，非固定输入回放，不能与 R9 线性值直接比较。
- 结合 R9，直通在这张图有效，未证明历史源、重投影或混合哪一项有误。未测运动闪烁或性能。没有新渲染改动，仍可切回 R3；后续可固定机位慢转视角检查帽沿和发丝。两版检查及 `git diff --check` 通过；`cargo xtask policy` 仍仅报 R2 既有 `frame_users.rs`，退出 1。

续见 [R12：零权重对照与绑定检查](2026-12-16-mirror-taa.md)。
