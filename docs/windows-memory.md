# Windows 内存与显存诊断

[English](en/windows-memory.md) · [文档目录](README.md)

先区分三件事：系统是否还允许承诺内存、进程当前驻留多少物理页、显卡距离本地预算还有多远。三者不是同一个计数器。

## 用同一时间点建立账本

记录任务管理器的“已提交：当前 / 上限”、进程工作集、专用显存使用量与预算、共享显存和事件查看器中的资源耗尽事件 2004。下面的只读查询列出分页文件，不修改系统设置。

```powershell
Get-CimInstance Win32_ComputerSystem | Select-Object AutomaticManagedPagefile
Get-CimInstance Win32_PageFileUsage | Select-Object Name, AllocatedBaseSize, CurrentUsage, PeakUsage
```

## 32 GB 内存配 8 GB 显卡的案例

在 RTX 3060 Ti 的旧记录中，未启用分页文件时提交上限为 32,686 MiB。重试时提交达到 32,647 MiB，即使可用物理内存仍有 7,620 MiB，也几乎没有提交余量。此时仅降低纹理质量可能无效。

若提交余量接近零，核对分页文件策略与磁盘空间，再按相同配置重试。若提交充足但本地预算紧张，优先比较 Series S、较低输出和关闭帧生成；不要把一种硬件上的经验阈值设成全局值。

重启且启用分页后，该机提交上限升至 34,734 MiB，采样峰值 30,716 MiB，越过了原分配失败点。重启同时改变了后台负载，不能把差值全归因于分页。过场仍出现有字幕但无三维画面的情况，说明分配通过和渲染正确是两项判据。

## 最小化变量

用原生 GUI 保存独立配置，通过 `victory.exe launch --config <profile.toml>` 重放。先看能否进入场景，再检查建筑、人物与纹理。4 GB 设备即使启动成功也不能据此保证常驻足够。

将冷缓存和热缓存分组对照，按秒记录显存、提交和 p95。需要工程侧定位时查[内存试验方案](memory-optimization-test-plan.md)和[长时间内存记录](journal/memory/2026-12-07-commit.md)。
