# DLSS、FSR 与帧生成

[English](en/dlss.md) · [文档目录](README.md)

把问题分成三步：运行库能否加载、超分是否真的执行、呈现端是否额外显示了帧。三者不能互相证明。

## 配置顺序

1. 通过启动器或 `victory.exe get-dlss` 获取 NVIDIA 组件。使用自选运行库时将 `VICTORY_STREAMLINE_DIR` 指向完整组件目录。AMD 帧生成使用 `victory.exe get-fsr`。
2. 先关闭帧生成，记录原生分辨率和基础帧率。启用超分，查日志中的输入、输出和实际档位。
3. 再开帧生成。保持窗口前台，核对设备能力、硬件 GPU 计划和实际显示倍率。恢复焦点时勿只读第一帧。

## 常用参数

- `VICTORY_DLSS=1`：请求 DLSS 超分。`VICTORY_DLSS_MODE` 支持 `dlaa`、`quality`、`balanced`、`performance`、`ultraperformance`；使用 SDK 给出的尺寸，不按百分比硬算。
- `VICTORY_DLSS_PRESET`：模型预设，先以 `default` 对照。`VICTORY_FRAMEGEN` 与 `VICTORY_FRAMEGEN_X` 分别表示功能请求和倍率，不能仅凭环境变量判断呈现结果。
- `VICTORY_DLSS_JITTER` 与 `VICTORY_DLSS_MV` 是两轴乘数，先保持 `1,1`。`VICTORY_DLSS_REACTIVE=0` 单独隔离响应掩码。
- `VICTORY_FRAMEGEN_HUDLESS=0` 用于检查无界面颜色的标记。`VICTORY_STREAMLINE_LOG` 指向仓库外的诊断目录。

## 从渲染到显示

`victory-hle` 接收缩放请求，`victory-gpu` 在提交时记录求值操作。检查颜色、深度、运动向量、抖动、曝光和重置标记是否属于同一帧。帧生成还需要同一帧令牌关联的呈现输入；Series S 的双平面合成和 Series X 的 UI 拷贝路径应分开核对。

## 预热后仍是黑屏

首次预热或更新后先看管线是否仍在创建。若三分钟后仍无场景，暂时取消驱动中的应用级 DLSS 覆盖；再复制启动配置，在副本中关闭 DLSS，保持主机模式、输出和缓存条件一致。若恢复画面，继续比较输入和合成；若两边都黑，转查资源与管线。

## 常见误判

看 `DLSS per frame` 中成功、失败和回退的次数，再比较 `present budget`、帧生成状态及基础 FPS。开启 28 次并只显示 28 帧不等于 2×。画面黑屏时，先关闭帧生成，再隔离超分和焦点；移动时重影优先核对运动向量、抖动与历史重置。

第三方兼容层不是原生功能。将其和 SDK 官方路径分组对照；不要混装后把一次成功外推到别的设备。合成验证的命令和判据见[超分与帧生成验证](upscaler-validation.md)。

实现位置：[`crates/victory-gpu/src/streamline.rs`](../crates/victory-gpu/src/streamline.rs) · [`crates/victory-gpu/src/streamline/fsr.rs`](../crates/victory-gpu/src/streamline/fsr.rs)
