# Linux 与 Proton：实验记录

[English](en/linux-proton.md) · [文档目录](README.md)

**本项目主要面向 Windows。** 这里记录的是交叉构建和特定兼容层组合的实验，不是 Linux 原生支持声明。2026-11-27 的早期记录使用 CachyOS、RTX 5080 和 `29d8dbf`，不能据此保证长期稳定。

## 构建与隔离

```sh
cargo xwin build --release --locked -p victory --target x86_64-pc-windows-msvc
```

产物仍是 Windows 程序。使用独立 Wine/Proton 前缀，记录内核、驱动、Wine、vkd3d-proton、显示模式和构建。先核对所选适配器与着色器模型，再用 `gui` 保存配置并用 `launch --config` 复用。

## 逐层定位

- 编译器崩溃：区分翻译器生成、宿主着色器编译与驱动管线创建，保留最小合成输入。
- 画面模糊或只在窗口变化时刷新：单独比较窗口、无边框与合成器，固定内部尺寸。
- 贴图或光照缺失：检查内存预算、传输与资源生命周期，不能由一次启动判断着色器正确。
- GPU 挂起：记录系统事件与最后一个已完成的提交，不对已确认挂起的捕获循环回放。

## 长时间与缓存

改变驱动、翻译器或兼容层时重建对照，不混用旧的管线缓存。原生 Windows 和 Proton 的调度结果分组记录。要观察主机回收，按[资源保留对照](research/resource-retention.md)采集 cgroup 数据。
