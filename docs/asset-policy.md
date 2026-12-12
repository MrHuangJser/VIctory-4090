# 资产政策：仓库只保存工程资料

[English](en/asset-policy.md) · [文档目录](README.md)

**规则一：任何来自游戏的内容都不得进入仓库，包括暂存区、文档、测试夹具和提交历史。** 自己拥有文件、只截取一小段、压缩或转码都不改变这条规则。

## 哪些内容不能提交

- 模型、纹理、视频、音频、文本、存档、截图、游戏目录以及任何提取表。
- 可执行文件或片段、反编译或反汇编内容、着色器字节、转译输出、抓帧、转储和原始日志。
- 可定位本机安装的路径。报告改用日期、运行编号和经核对的汇总指标。

## 允许的工程资料与例外

可以提交自写的格式实现、合成数据、构建标识、为互操作所需的少量常量，以及原政策范围内用自定义名称记录的挂钩位置和识别签名。不得借此放入游戏内容。

1. `crates/victory-formats/src/bcpack-tables.bin`：项目所有者于 2026-11-23 批准的必要格式表。它不属于项目许可证的授权范围，不能据此增加其他表。
2. `examples/launcher-tab{1..4}-{zh,en}.png`：八张使用虚构路径的开源启动器图解。白名单按文件名、PNG 标识和大小检查，不涵盖任何游戏画面。

## 存放与检查

在 `victory.toml` 中将 `game_dir`、`test_titles`、`cache_dir` 指向仓库外。默认缓存位于 `%LOCALAPPDATA%\\victory\\cache`。日志、录屏和测试输出也要在仓库外；写入派生数据前调用 `victory_core::ensure_outside_repo`。

`.gitignore` 不是许可清单。`xtask/src/policy.rs` 检查文件类型、1 MiB 上限、二进制标识和过长的十六进制或 Base64 串。改文档后执行 `cargo xtask policy`，提交前执行 `cargo xtask policy --staged`。用 `cargo xtask install-hooks` 安装钩子。

## 如果误入历史

停止传播，通知维护者并保留不含原始材料的事件记录。单独提交删除操作不够；由维护者协调清理历史、更新远端并让协作者重新克隆。

实现位置：[`xtask/src/policy.rs`](../xtask/src/policy.rs)
