# 按症状排查

[English](en/troubleshooting.md) · [文档目录](README.md)

先保留失败现场，再改一个条件。记录构建、Windows 和驱动版本、显卡、主机模式、分辨率、操作步骤及发生时间。不要提交原始日志、截图或本机路径。

## 找到正确的运行

在启动器的配置目录下打开 `logs/`，用时间和 PID 匹配 `victory-nvidia-<日期>-<时间>-<PID>.log`。日志时间若以 Z 结尾则为 UTC。对照启动参数、首次错误、最后一次成功的呈现和崩溃报告，不要把退出后的最后一行当作根因。

## 启动失败

- `0x887E0003`：检查可执行文件旁的 D3D12 运行库是否完整，使用同一版本的 `victory.exe get-d3d12`，不要混用不同来源的组件。
- 着色器模型不足：核对实际选中的 GPU 和 D3D12 支持。检查是否错误选到了集成显卡。
- 上传分配失败：先查系统提交上限，再查显存预算。按[Windows 内存诊断](windows-memory.md)取数。
- 如果安全软件告警，先验证来源和发行哈希，必要时自行构建。不要仅因程序未签名就认定是误报。

## 手柄、鼠标和登录选择

用 `victory.exe pads` 检查设备和按键；排除同一控制器被两种映射重复暴露。确认窗口焦点及鼠标捕获。离线用户选择页用 Enter 或手柄 A。

## 帧生成或 DLSS 没生效

检查组件、驱动支持、硬件 GPU 计划、窗口焦点和实际倍率。`0xbad00005` 持续出现时，先在同场景关闭 DLSS 做对照，再查输入尺寸、运动向量和运行库。详见[集成与对照](dlss.md)。

## 黑块、纹理延迟或卡顿

首轮预热与稳定游玩要分开。先测 Series S、原生输出、关闭帧生成的组合，再逐项恢复。只有长时间后变慢时，按时间串联提交量、显存预算、资源回收和 GPU 空闲。车灯条纹另见[记录 J113](journal/graphics/2026-12-12-headlights.md#j113)。

离线连接被拒、可恢复的首次异常或单条未实现警告不能单独证明崩溃。需要按版本比对时查[历史崩溃索引](crash-addresses.md)；Linux 属于[实验路线](linux-proton.md)。

实现位置：[`apps/victory/src/play.rs`](../apps/victory/src/play.rs) · [`crates/victory-core/src/logging.rs`](../crates/victory-core/src/logging.rs)
