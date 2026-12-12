# 超分与帧生成：统一验证手册

[English](en/upscaler-validation.md) · [文档目录](README.md)

只用合成输入，不需要游戏文件。每次启动新进程，记录设备、驱动、SDK、模式和输出尺寸。能力查询、SR 像素校验、组合呈现是三种不同的证据。

## 1 · 独立超分

```text
victory.exe upscaler-check --validate --output 1920x1080
```

设置 `VICTORY_STREAMLINE_DIR` 和 `VICTORY_DLSS_MODE`。左右参考色分别为 (0.125, 0.25, 0.5) 和 (0.75, 0.5, 0.25)，深度为 0.5，运动为零，曝光为 1。先把 FP16 输出填成 NaN，再执行求值并读回。

每个 RGB 分量必须有限且在 [-0.1, 2.0] 内；两侧外四分之一区域各通道均值误差不得超过 0.02。Alpha 和中间过渡区没有颜色判据。哈希不含行尾填充，不能跨驱动当作固定金值。

默认 12 轮含 3 轮预热；`--iterations` 接受 4–48。时间含 CPU 录制、提交和等待，不是纯 GPU 时间。设置 `VICTORY_CHECK_SKIP_EVALUATE=1` 后应失败；正例应同时出现 `Readback PASS` 和 `Streamline shut down: ok (0)`。

<a id="combined"></a>

## 2 · 联合验证 SR 与 FG

```text
victory.exe upscaler-check --validate-framegen --combined --output 1920x1080 --frames 120 --focus-wait 60
```

保持窗口前台。SR 输出同时送入无界面颜色与双平面合成。检查帧令牌、首尾帧读回、FG 状态、接受的呈现次数和实际显示帧数。`--lifecycle` 覆盖七个阶段；阶段切换时重建夹具不等价于游戏内无缝切换。

组合模式允许 30–18,000 帧，单独 FG 上限是 600。独立 `--validate` 不能与 `--present` 混用。记录 `VICTORY_FRAMEGEN_X` 请求与实际倍率，不支持时要区分失败和明确允许的降级。

## 3 · 负例与限制

`VICTORY_CHECK_MOTION=1` 移动颜色边界；`VICTORY_CHECK_FG_CAP_2`、`VICTORY_CHECK_SR_INIT_FAIL` 与 `VICTORY_CHECK_DEGRADE` 用来区分能力上限、初始化失败和允许的回退。每次只改变待测条件。静态颜色通过不代表运动画质、实际扫描输出、泄漏或设备丢失恢复已经验证。

[核对原始实验资料](en/upscaler-validation.md#evidence)（仅作历史依据，旧指令与预估不代表当前行为）。

实现位置：[`crates/victory-gpu/src/streamline/probe.rs`](../crates/victory-gpu/src/streamline/probe.rs) · [`crates/victory-gpu/src/streamline/probe/combined.rs`](../crates/victory-gpu/src/streamline/probe/combined.rs)
