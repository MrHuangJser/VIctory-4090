# 架构与数据流

[English](en/architecture.md) · [文档目录](README.md)

程序在 Windows 进程中原生执行 x86-64 代码，不模拟 CPU。导入绑定、主机 API 和着色器翻译负责不同层面的兼容。排错时先确定第一处错误发生在哪一层。

## 从入口到显示

```text
apps/victory -> victory-loader -> victory-hle -> victory-gpu -> D3D12
                      |              |               |
                  victory-pe       Win32        victory-shader -> DXIL
                                                     |
                                             victory-pipeline
```

- `victory-core` 负责配置、日志和仓库外路径校验；`victory-game` 集中构建识别和专用格式。
- `victory-pe` 只读解析。`victory-loader` 准备映像、映射、绑定导入、重定向静态 TLS，安装异常报告后才执行。
- `victory-hle` 实现控制台接口；`victory-formats` 提供纹理布局、BCPack 和音频等格式支持。
- `victory-gpu` 处理对象、描述符、列表、同步和呈现；`victory-shader` 翻译程序；`victory-pipeline` 提供内容寻址缓存。

## 导入解析顺序

依次查 HLE 注册表、HostPolicy 允许的宿主 DLL、随程序提供的 DLL，最后才用桩。`--unimplemented trap` 遇到未实现调用会中止；`zero` 记录一次并返回零。动态查询也要遵守相同覆盖和白名单规则。

控制台专用 DLL 可以返回伪句柄。虚拟驱动器上的持久数据映射到 `VICTORY_DATA_DIR`。`victory census` 只分类，不等同于映射；`run` 不带 `--execute` 也不能当作纯文件扫描。

## 创建管线时发生什么

着色器来自创建管线时提交的容器，不保证对应某个独立文件。解析和解压后，GFX10 指令变为 SSA；结构化阶段把 EXEC 转成通道条件，资源跟踪恢复根参数，I/O 提升还原语义，最后生成 DXIL。

按内容与翻译配置命中缓存时可跳过重复工作。`translate`、`warm`、`preload` 只是提前完成相应阶段。遇到不一致先比配置、设备与缓存键，再查[分散管线](loose-pipelines.md)和[跨通道运算](wave64-folded.md)。

## 验证边界

控制台对象不是宿主 COM 对象。维护布局、函数表、内嵌读取字段及生命周期约束。跨包改动应同时查[测试分层](testing-layout.md)、[研究指南](ai-research-guide.md)和[资产政策](asset-policy.md)。

实现位置：[`apps/victory/src/run.rs`](../apps/victory/src/run.rs) · [`crates/victory-gpu/src/host.rs`](../crates/victory-gpu/src/host.rs) · [`crates/victory-shader/src/emit/mod.rs`](../crates/victory-shader/src/emit/mod.rs)
