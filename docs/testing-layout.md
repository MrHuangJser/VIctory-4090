# 测试分层与验收

[English](en/testing-layout.md) · [文档目录](README.md)

**生产实现只放在 `src/`，测试代码放在所属包的 `tests/`。** 不为测试改变游戏线程的行为，不依赖本机游戏数据或显卡才能通过普通测试。

## 第一层：白盒单测

`src/foo.rs` 对应 `tests/unit/foo.rs`，`src/foo/bar.rs` 对应 `tests/unit/foo/bar.rs`。保留私有访问权限的方法是在实现文件末尾声明外部模块，测试文件中使用 `use super::*;`。

```rust
#[cfg(test)]
#[path = "../tests/unit/foo.rs"]
mod tests;
```

嵌套实现按层级调整相对路径。`src/main.rs` 的单测叫 `tests/unit/app.rs`，不要用 `tests/unit/main.rs`，否则 Cargo 会把它当成独立集成测试。允许很小的测试辅助入口，不允许在生产目录中放 `#[test]`、内联测试模块或测试文件。

## 第二层：公开接口

`tests/*.rs` 是独立测试程序，只调用公开接口。加载器的合成探针使用独立目标目录，避免递归构建争用外层 Cargo 锁。固定样本应当来自合成输入，断言属性或长度与哈希，不存快照。

## 第三层：设备与性能

需要专用机器的测量用 `#[ignore = "原因及运行方式"]` 或 `benches/`。资源不可用时应明确记录“跳过”；测试框架输出成功不代表验证器、WARP 或显卡实际运行。

```text
cargo test --locked -p victory-shader --lib
cargo test --locked -p victory-gpu --features diagnostics
cargo test --release --locked -p <crate> <name> -- --ignored --nocapture
cargo bench --locked -p victory-shader --bench guard_runs
```

## 合入前检查

`xtask/src/test_layout.rs` 与资产策略一起检查测试布局。回放集成测试另需 Windows 和 `diagnostics`。不要对整个仓库运行格式化；只检查本次改动。

```text
cargo xtask policy
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo clippy --workspace --all-targets --all-features --locked -- -D warnings
cargo test --workspace --locked
cargo xtask policy --staged
```

## 性能提案共用的验收条件

先跑合成输入验证功能和边界，再用同一离线输入交替对照，最后才在获准的设备上复现。固定构建、路线、分辨率、缓存冷热、录制和光追状态；记录 P50、P95、极值、提交与 GPU 时间、内存和视觉回归。计划中的数值不是验收结果。

见[研究与画面验收](ai-research-guide.md)及[资产政策](asset-policy.md)。

实现位置：[`xtask/src/test_layout.rs`](../xtask/src/test_layout.rs) · [`.github/workflows/ci.yml`](../.github/workflows/ci.yml)
