# 上游档案：foxhound

[English](en/README-foxhound.md) · [文档目录](README.md)

**用途：核对实现来源，不是当前安装指南。** 历史来源为 [readmet3xt-lab/foxhound](https://github.com/readmet3xt-lab/foxhound)。旧文档包含已停用的脚本启动方式，现行入口统一为[原生启动器](launcher-guide.md)。

## 仍值得参考的部分

导入绑定、控制台对象到宿主的映射、运行时着色器翻译和缓存分层仍能帮助定位代码。当前实现以[架构](architecture.md)为准。跨分支比较要保留修订号和工作负载，不能只比较一个 FPS。

## 哪些内容已替代

旧的 PowerShell 和批处理启动脚本不再维护。使用 `gui` 编辑配置、`launch` 重用配置、`preload` 预热。组件下载脚本由程序嵌入，不因旧入口移除而删除。历史原件可通过下列只读命令查阅。

```text
git show e8bd57f5:docs/README-foxhound.md
```
