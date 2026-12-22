# websearch 按 key 月度配额 — 架构质量分析（第 2 轮 · 复核已处置）

> 日期：2026-10-02 ｜ 对象：[`design.md`](./design.md)（第 2 版）+ [`../../adr/0086-websearch-monthly-quota.md`](../../adr/0086-websearch-monthly-quota.md)
> 依据：[`context.md`](./context.md)（已确认决策 1–7）｜ 维度：可行性 / 可维护性 / 可理解性 / 简洁性与反过度设计 / 性能与可靠性
> 第 1 轮 🔴🟠 三条（R1 persist 处置与异步 IO、R2 锁不跨 `.await`、R3 `LIMIT_SPECS` 只进注释块）及
> R4–R7 已全部写入 `design.md`（§2 表、§3 数据流与三段说明、§4 M11–M13、§6 风险表）。

## 总评

**🟢 通过（可开工）**。第 1 轮的阻断项已闭环：`persist` 定案 `spawn_blocking` + 失败静默 `log_line`
（`design.md` §3）、锁不跨 `.await` 写成硬约束（§3 三段「为什么」+ M11）、`LIMIT_SPECS` 边界写死并加 M12 断言
（§2「`LIMIT_SPECS` 的边界」+ `init.rs:594` 生效行断言不变）。时钟可注入（`now: u64` 参数贯穿，§2 表 / §3）、
「同 key 重写不归零」有 M13、`/status` 标 `(UTC month)`、删文件需退出全部进程写明。

| 维度 | 第1轮 | 第2轮 | 主要遗留 |
|---|---|---|---|
| 可行性 | 🟢 | 🟢 | 无 |
| 可维护性 | 🟠 | 🟢 | 无阻断；`set_search_config` 的 key 比较判据已写死 |
| 可理解性 | 🟢 | 🟢 | 术语未进 `docs/CONTEXT.md`（实现时补） |
| 简洁性与反过度设计 | 🟠 | 🟢 | 公开面从 6 收到 5（`note_rate_limited` → `settle`）；`snapshot` 双结构保留（分层理由） |
| 性能与可靠性 | 🟠 | 🟢 | `spawn_blocking` 已定案；60s 冷却缺省是拍值（标估算，可接受） |

## 1. 可行性（🟢）

| 检查项 | 判断 | 依据 |
|---|---|---|
| 落点在既有接缝 | 🟢 | `WebConfig`（`adapters/tools-web/src/lib.rs:165`）已有 `Arc<RwLock<Vec<Backend>>>` 共享槽先例；`Backend` 加 `cap` 只需改 `resolve_backends`（`backends.rs:80`）与 8 处测试字面量 |
| 无新依赖 | 🟢 | 日期算术用整数 `civil_from_days`（`Cargo.lock` 只有传递的 `time`）；JSON 走已有 `serde_json`；文件写抄 `store.rs:33` 的 tmp+rename |
| HTTP 头可取 | 🟢 | `read_response` 里已持 `resp`（`net.rs:119-125`），在判 `is_success` 前读 `Retry-After` 零成本 |
| 装配点唯一 | 🟢 | `main.rs:3665` 是 `WebConfig::from_config` 唯一生产调用；`view0`（`main.rs:2838`）与 `push_view`（`app_loop.rs:724`）是仅有的两处视图刷新 |
| 契约测试可同步 | 🟢 | `tests/contracts.rs:71` 的链序断言、`:107` 的 `fixed order` 断言**都不需要改**（D5 保持链序）；只需给 `[websearch]` 键快照（`:15`）加三键 |

## 2. 可维护性（🟢 · 第1轮 🟠 → 已处置）

### 2.1 模块边界（🟢）
`quota.rs` 只做「计数 + 窗口 + 冷却 + 落盘」，不懂 HTTP、不懂链；`search.rs` 只做「闸 + 链 + 渲染」；`backends.rs` 只做「表 → 链」。
依赖方向不变：`tools-web` 不认识 `ys-config`；`ys-tui-coding` 不认识 `ys-runtime`。

### 2.2 接口稳定性（🟢）
- **`WebConfig::from_config` 签名不动、加 `with_quota_path`** 是对的选择（38 处测试构造点不受影响）。
- ✅ **已处置**：`set_search_config` 的 reset 判据写成「同 kind 的 `key` 不等且任一为 `Some` ⇒ `reset`」，
  并明确「**同 key 重写 / 仅改额度键不归零**」（`design.md` §2 表 + §3 末 + **M13**）。
- 遗留（实现时注意）：`reset` 仍只在 `set_search_config` 一处触发；以后若加别的写 key 路径需同步调用（文档已写判据）。

### 2.3 错误传播（🟢）
- ✅ **已处置**：第 1 轮指出的「`degraded_hint` 或进」的**「或」已删**——定案为**静默 + `crate::log_line`**，
  不进本次结果 notice（`design.md` §2「依赖方向」段末 + ADR 决策 4）。理由：`degraded_hint` 是启动期提示
  （`toolset.rs:207` 仅启动装配期调），运行期写盘失败无重算入口。

### 2.4 并发（🟢）
- ✅ **已处置（R1）**：`persist` 走 `spawn_blocking`（或 `tokio::fs`）—— `design.md` §3 写了「为什么 `persist` 不能同步写在
  `call` 末尾」；失败只 `log_line`。
- ✅ **已处置（R2）**：`verdict`（读，规划切片）与 `reserve`（占，原子重检 + `used += 1`）**两步分开**，
  `reserve` 在 `fetch_capped().await` **之前**完成并释放 guard；`design.md` §3 三段「为什么」写清 + **M11**。
  实现建议：加 `clippy::await_holding_lock` 或直接在 `quota.rs` 顶层注释标「锁不跨 await」。

### 2.5 测试难度（🟢）
- ✅ **已处置（R5）**：时钟一律作为 `now: u64` 参数传入（`run_chain` 入口取一次），`quota.rs` 无内部 `SystemTime::now`；
  M1/M5 不必 `sleep`。

## 3. 可理解性（🟢）

- §1 产物齐全（文件样例、配置样例、`/status` 行、请求与四类回显、场景走查）。
- ✅ **已处置**：§3 补了「为什么分 `verdict` 与 `reserve` 两步（TOCTOU 防护）」「为什么 `reserve` 不能在 `attempt` 内」。
- 遗留（实现时补）：`gated`、`Blocked`、`Cooling`、`cooldown_until` 只在设计文档定义，未进 `docs/CONTEXT.md`；建议补 2–3 词条。

## 4. 简洁性与反过度设计（🟢 · 第1轮 🟠 → 已部分处置）

| 机制/抽象 | 删除测试 | 结论 |
|---|---|---|
| `Quota::snapshot()` + `SearchQuotaEntry`（`ys-tui-coding`）双结构 | 移掉 `snapshot()` 会让 `/status` 无数据源 ⇒ 保留；两侧字段同形是为不依赖 `tools-web` 类型（分层理由） | 保留；文档写明「投影」 |
| `Quota::reset` | 移掉会让「换 key 归零」失效（用户需求 6） | 保留 |
| `note_rate_limited` | 移掉后 `run_chain` 要直接改 `Entry` ⇒ 封装更差 | ✅ **已处置**：与 `reserve` 合并为 **`settle`**（`design.md` §2 表、§3、§7 测试矩阵）—— 公开面 6 → 5 |
| `LIMIT_SPECS`（与 `KEY_SPECS` 平行） | `init.rs:444/545` 的 `KEY_SPECS` 循环写的是**生效行**；额度键进去 = 默认全变不限/全 0 | ✅ **已处置（R3）**：§2 加「`LIMIT_SPECS` 的边界（易错）」段 + **M12** 断言（`init.rs:594` 生效行仍只有 `[websearch]` 三空 key） |
| `with_quota_path` vs 直接改 `from_config` 签名 | 移掉它就得改 38 处测试 | 保留（正确取舍） |
| `parse_retry_after` 复用 model 侧 | 它是私有函数；重写 10 行可接受 | 保留 |
| `cooldown_until` 持久化 | 不持久化则重启后直接打 429 那家（浪费一次） | 保留 |

**可简化项（第2轮）**：
1. ✅ **已完成**：`reserve` + `note_rate_limited` → `settle`（公开面 6 → 5）。
2. ✅ **已完成**：`degraded_hint` 的「或」删掉（§2.3）。
3. 仍可做（不阻断）：`Blocked` 与 `Failed` 的列表渲染共用一个小助手（只换标题 + `no request was sent` 一行）。

## 5. 性能与可靠性（🟢 · 第1轮 🟠 → 已处置）

| 项 | 评估 |
|---|---|
| 热路径额外开销 | `verdict` 查 `HashMap` × 每后端（≤3）+ 结束时一次文件写。按估算 ~百纳秒/次 + ~0.1ms/文件写，相对网络搜索可忽略（🟢） |
| 同步 IO 在 async 上下文 | ✅ **已处置**：`persist` 走 `spawn_blocking`（§3 + §6 风险表） |
| 多进程 | 后写者胜，可能少记（少记 ⇒ 可能超发 1 次，方向安全）。✅ **已写明**：删 `websearch-quota.json` 只在无 `ys-agent` 运行时有效（§3 末 + §6 风险表）；实现可选 `persist` 前重读取 `max` |
| 时钟回拨 | ✅ **已写进风险表**（§6）：`cooldown_until > now` 判定变长、跨月判定往回一次归零；接受，不 panic |
| 429 后**又**被本地闸跳过 | 冷却期 0 请求 ✓；`Retry-After` 缺失时 60s 是拍值（供应商未探测）——标「估算」，可接受 |
| 阻塞风险 | `persist` 失败不阻断结果 ✓；`load` 失败当空 ✓ |

## 6. 风险排序（复核后）

| 排序 | 风险 | 影响 | 可能性 | 状态 |
|---|---|---|---|---|
| **R1** | `persist` 在 async worker 上同步 IO + 失败去向 | 中 | 高 | ✅ 已处置：`spawn_blocking` + 静默 `log_line`（§3/§6） |
| **R2** | `MutexGuard` 跨 `.await` | 高 | 中 | ✅ 已处置：硬约束 + M11（§3 三段「为什么」） |
| **R3** | `LIMIT_SPECS` 误当 `KEY_SPECS` 用 | 中 | 中 | ✅ 已处置：边界段 + M12（§2/§4） |
| **R4** | 删 `websearch-quota.json` 不生效（内存账写回） | 中 | 中 | ✅ 已写明：需退出全部 ys-agent（§3 末/§6）；可选增强 `persist` 重读取 `max` |
| **R5** | `now` 不可注入 ⇒ 测试要 `sleep` | 低 | 中 | ✅ 已处置：`now: u64` 参数贯穿（§2 表/§3） |
| **R6** | `set_search_config` 的 reset 判据缺「同 key 重写」反例 | 低 | 中 | ✅ 已处置：判据写死 + M13 |
| **R7** | UTC 月界 vs 用户说的「自然月」 | 低（8 小时） | 一定 | ✅ 已接受并标注：`/status` 行 `(UTC month)`（§1.2/§6） |

**无红/橙遗留。**

## 7. 改进建议（第2轮）

### 实现时顺手做（文档已覆盖，不改 design）
- `docs/CONTEXT.md` 补 2–3 词条：`月度配额（monthly quota）`、`冷却（cooldown / Retry-After）`、`Blocked（全挡）`。
- `Blocked` 与 `Failed` 的列表渲染共用小助手（文案只换标题与 `no request was sent` 一行）。
- `persist` 前重读文件取 `max(内存, 盘上)`（可选，兼容手工删文件）。

### 架构级（仍不做）
- 跨进程文件锁 / 共享账本：多进程场景罕见（`weixin-channel` 单桥顺序调 `ys-agent`）；不做。
- 每日/滑动窗口：`month_of` 换成 `window_of(now, Window)` 即可，缝已在（§10）。

## 8. 结论

**🟢 通过**。第 1 轮 7 条风险全部在 `design.md` / ADR 中落定（R1–R7 见 §6 状态列），无新增阻断项。
D1–D8 的方向正确、落点真实、契约测试可同步、变异靶（M1–M13）齐备。可进入实现（`sequential-workflow`）。
