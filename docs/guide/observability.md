# 观测

Rust 宿主和 `rutis-host` 可以打开进程内观测，回答“哪个 Rutis 边界慢、错了多少”。插件作者不需要改代码。

## 开启

### Rust 宿主

```toml
rutis = { version = "0.25", features = ["observability"] }
```

创建 root 时指定模式：

```rust
use rutis::host::observability::InstrumentMode;
use rutis::host::CtxHost;

let root = Ctx::root_with_instrument_mode(handle, InstrumentMode::Metrics);
```

需要把动态 site 还原成源码位置时，再显式开启 source map：

```rust
root.enable_source_map();
```

### rutis-host

`rutis-host` 默认编译观测代码，但默认 `mode` 是 `off`。在 `rutis.json` 加：

```json
{
  "observability": {
    "mode": "metrics",
    "source_map": false
  }
}
```

| mode | 含义 |
| --- | --- |
| `off` | 不采集，默认 |
| `metrics` | 固定计数、活跃 listener 数、固定桶时延 |
| `sampled` | `metrics` 加最多 64 条内部时延样本 |

`source_map` 只在受控环境开：开启后 listener 注册位置才保存文件名、行、列；否则动态 site 是 `unknown`。

改 `mode` 需要重启 `rutis-host`；运行中的 root 不会切换。

## 记录了什么

只记录固定边界和固定枚举，不记录 payload、参数、返回值、用户 ID、动态事件名、原始错误或源码路径。

| operation | phase | 含义 |
| --- | --- | --- |
| `EventDispatch` | `Admission` | 非空 `emit` 被接纳（只记次数） |
| `EventDispatch` | `Selection` | 非空 dispatch 选中至少一个 `live()` listener（只记次数） |
| `EventDispatch` | `Listener` | listener 执行，含错误和时延 |
| `ServiceCall` | `Lookup` | 服务查找 |
| `FiberLifecycle` | `Apply` | plugin apply |
| `FiberLifecycle` | `Cleanup` | plugin cleanup |

第一版没有 `QueueWait`、`ServiceCall/Invoke`、`BridgeRoundtrip`。

## 字段

`observability_snapshot()` 返回：

| 字段 | 含义 |
| --- | --- |
| `mode` | 当前 root 的固定模式 |
| `active_listeners` | 当前正在执行的 listener 数 |
| `rows` | 每个 `(operation, phase, code_site)` 的聚合行 |
| `samples` | `sampled` 模式下的内部时延样本，最多 64 条 |

`MetricRow`：

| 字段 | 含义 |
| --- | --- |
| `operation` / `phase` | 固定枚举 |
| `code_site` | 不透明 site ID |
| `ok` / `error` / `cancelled` / `timeout` / `unknown` | 该行的 outcome 计数 |
| `buckets` | 固定时延桶计数，长度与 `LATENCY_BUCKETS_NS` 一致 |

时延桶上界（纳秒）：

```text
100µs, 500µs, 1ms, 5ms, 10ms, 50ms, 100ms, 500ms, +∞
```

`SiteRecord`：

| 字段 | 含义 |
| --- | --- |
| `code_site` | site ID |
| `name` | 核心 site 的符号名，或动态 listener 的 `event.dispatch.listener` |
| `file` | 动态 site 的源文件；核心 site 为 `None` |
| `line` / `column` | 动态 site 的行列；核心 site 为 0 |

核心 site 名：`event.dispatch.admission`、`event.dispatch.selection`、`service.call.lookup`、`fiber.lifecycle.apply`、`fiber.lifecycle.cleanup`、`event.dispatch.remote_listener`。

## 怎么读

Rust 宿主：

```rust
let snapshot = root.observability_snapshot();
let sites = root.observability_sites();
```

`rutis-host` 库：`Host::observability_snapshot()`、`Host::observability_sites()`。运行中的 `rutis-host status` 在 mode 不是 `off` 时会多出 `observability:` 段。

### 错误率

对一行：

```text
total = ok + error + cancelled + timeout + unknown
error_rate = (error + cancelled + timeout + unknown) / total
```

`Admission` 和 `Selection` 只有计数，没有时延桶。

### 时延

`buckets` 是累计边界内的计数，不是精确百分位。近似 p95：

```text
找到第一个桶，使 buckets[0..=i] 的累计 >= total * 0.95
p95 ≈ LATENCY_BUCKETS_NS[i]
```

`slow>=100ms` 是第 7 个桶起的计数之和（100ms、500ms、+∞）。

### 排查顺序

1. 看 `EventDispatch/Listener` 的 `error` 和 `slow>=100ms`。
2. 看 `ServiceCall/Lookup` 的 `error`，判断服务缺失或类型不匹配。
3. 看 `FiberLifecycle/Apply`、`Cleanup` 的错误和时延，判断插件启动/卸载问题。
4. `active_listeners` 长期不回落，说明 listener 卡住。
5. 需要定位 listener 时开 `source_map`，用 `observability_sites()` 把动态 site 对应到注册行。

## 限制

- 快照是 best-effort，不是原子事务；并发变化可能来自不同时刻。
- 计数从 root 创建/重启开始，不会跨重启累计。
- 不跨进程；插件进程内没有观测 API。
- 不记录 payload、参数、返回值、用户标识、动态名称或原始错误。
- 没有 Prometheus、OpenTelemetry、tracing、tokio-console 或 metrics 端点。
- `metrics` 每个 root 会分配固定聚合表；`off` 不分配。
