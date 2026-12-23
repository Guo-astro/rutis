# 迁移到 0.26

[English](migration-0.26.en.md)

0.26 发布于 2026-12-23；本指南只写与 0.25.2 的差异。0.26 不删除、不改名任何插件看得到的 API；会话协议仍是 5，`rutis.json` 的 `format` 仍是 1；唯一必须改的是 Rust 最低版本升到 1.98。新增能力都是 additive 或 opt-in。

## 要改什么

### Rust 最低版本 1.98（#1500）

- 用 Rust 写插件、在 Rust 里嵌入，或从源码构建本仓库：`rustc` 升到 1.98 或更高（仓库 `Cargo.toml` 的 `rust-version = "1.98"`）；开发与 CI 钉的版本是 1.100.1（#1498）。
- 其他语言的运行时、SDK 和 `rutis-host` 用户不用改代码。

### 其余改动都不需要改代码

- 可选观测（#1479、#1492、#1497）：默认关闭。`rutis.json` 多一个可选字段 `observability`（`{"mode": "off|metrics|sampled", "source_map": false}`），不写与 0.25.2 相同；Rust 宿主用 `rutis` 的 `observability` feature 与 `Ctx::root_with_instrument_mode` 等显式开启。见[观测](guide/observability.md)。
- `rutis-ops` / `rutis-ffi` 与嵌入式 Host SDK（#1507–#1510）：新增工作区 crate 与 Python / Node / Bun / Go / Swift 6 / Kotlin 的进程内 Host 和 `NativeChannel`。它们依赖本仓库构建的 `librutis_ffi`（`cargo build --release -p rutis-ffi`）；`rutis-ffi` / `rutis-ops` 这一版没有发布到 crates.io。见 [C ABI 与共享内存通道](guide/c-abi-and-shm.md)、[在 Python、Bun 和 Node 中嵌入宿主](guide/embedded-host-js-py.md)、[在 Go、Swift 6 和 Kotlin 中嵌入宿主](guide/embedded-host-native.md)。
- 性能改造（#1501–#1506）：事件分发、注册表、fiber 与桥接线路的内部优化，公开 API、会话协议与配置不变。

## 开发者看到什么

| 角色 | 看到什么 |
| --- | --- |
| Rust 插件作者 / Rust 嵌入者 | 唯一必须做的是把 `rustc` 升到 1.98；依赖范围写 `rutis = "0.26"`（`>=0.26.0, <0.27.0`）。可选 `observability` feature 默认关 |
| 其他语言插件作者 | 不用改；插件 API 3、会话协议 5 不变 |
| `rutis-host` 用户 | 不写 `observability` 时 `rutis.json`、命令和输出与 0.25.2 相同；写了才多 `status` 的 `observability:` 段，`mode` 写错启动前报错 `observability.mode: expected "off", "metrics" or "sampled", got "<值>"` |
| 应用开发者（Python / Node / Bun / Go / Swift / Kotlin） | 多一套进程内 Host 与 `NativeChannel` API；需要先构建 `librutis_ffi`；现有运行时代码不变 |
| 宿主持有者 | `rutis-host` 命令和 `rutis.json` 兼容；`format` 仍是 1 |
