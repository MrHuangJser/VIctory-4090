# 外部查证与画面验收

[English](en/ai-research-guide.md) · [文档目录](README.md)

先判断问题属于接口语义、实现错误、性能瓶颈还是观测偏差。每个候选解释都要写清：改变哪个变量、预期什么现象、什么结果能否定它。

## 1. 何时查资料

遇到未公开行为、陌生错误码、两轮无效试错或性能停滞时，先查原始规范。排错和优化都要查。搜索只使用公开 API、通用错误码、公开指令名和症状；禁止游戏路径、私有符号、偏移、字节、转储与截图。

## 2. 一手资料

- D3D12、DXR、屏障和驻留：[Microsoft Learn](https://learn.microsoft.com/en-us/windows/win32/direct3d12/)、[DirectX 规范](https://microsoft.github.io/DirectX-Specs/)。区分接口保证和驱动观测。
- DXIL、波内操作和指令：[DXC](https://github.com/microsoft/DirectXShaderCompiler)、[LLVM](https://llvm.org/docs/)、[GPUOpen](https://gpuopen.com/)。逐项核对操作码、参数、辅助通道和目标着色器模型。
- 帧生成与超分：[Streamline](https://github.com/NVIDIA-RTX/Streamline)、[DLSS](https://github.com/NVIDIA/DLSS)、[FidelityFX SDK](https://github.com/GPUOpen-LibrariesAndSDKs/FidelityFX-SDK)。记录 SDK 与驱动版本。
- Windows 内存与 Rust 绑定：[Win32 内存管理](https://learn.microsoft.com/en-us/windows/win32/memory/memory-management)、[windows](https://docs.rs/windows/)。

## 3. 性能定位

CPU 侧分离锁等待、提交和回写，GPU 侧分离真实绘制、搬运和空闲。内存记录提交量、工作集、显存预算与共享内存。着色器同时检查寄存器压力、分支收敛和数值等价性。

## 4. 对照分支

先看本地提交和[历史测量](findings.md)，再查上游与同类分支。只移植可独立验证的机制；其他设备、操作系统和调度器上的结果不能直接外推。

## 5. 检索示例

用 `D3D12 enhanced barrier sync access validation` 或 `SM 6.6 helper lane quad read divergence`，不要把原始日志粘贴进搜索框。

## 6. 证据与记录

在[分类日志](journal/README.md)中写日期、构建、运行编号、假设、改动点、命令、结果和未决项。注明规范链接和适用条件。先中文、再同步英文。文档更新后运行 `cargo xtask policy`。

## 7. 录屏与逐帧检查

1. 画面验收用仓库外目录、HUD 和直接 GPU 录制。建议 `VICTORY_GPU_RECORD`、60 FPS、CQ 20 左右，或 `ddagrab` 搭配 `h264_nvenc`。覆盖静止、固定路线和 360° 环视；退出后才做离线分析。
2. 主执行者解码整段视频，去掉相邻重复帧，排除 HUD。重叠分块并补偿水平运动；分别检查 A-B-A、A-B-B-A，另统计天际线和树冠。持续条纹还要查空间周期，不能以闪烁分数代替。
3. 选择 5–8 个相隔至少 1.5 秒的峰值。每处保留原分辨率 512×512 区域的连续 8 个不同帧和标框全景。主执行者逐组复核，并让同一名独立审阅者对照片段，排除前景遮挡。
4. 用编码开始时间和 HUD 对齐日志，核对管线创建、HWRT 和帧时间。“零闪烁”须连续两次约 45 秒的全速运行，合计至少约 2,000 个不同渲染帧，人工确认无掉帧式闪现。条件不足就报告观察范围。
