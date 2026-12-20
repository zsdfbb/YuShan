# 配置统一（config.toml + 收敛环境变量 + `/login` 配搜索 key）— 架构质量分析报告

> **第二轮（2026-12-20）**：下列 R1–R12 全部已在 `design.md` 与 `docs/adr/0084-*.md` 落实（状态列见风险表）。
> 本文保留第一轮的发现与依据，不删除历史；已修项的「建议」列标为已采纳的具体形态。

## 分析范围

- 对象：设计方案 `docs/arch/config-toml-migration/design.md`（+ `context.md`、`docs/adr/0084-*.md`）
- 维度：全量（可行性 / 可维护性 / 可理解性 / 简洁性与反过度设计 / 性能与可靠性）
- 来源：design.md + 对代码基线的定点核实（下列 `path:line` 均已 `sed -n` 核对）

## 各维度判断

| 维度 | 第一轮 | 修订后 | 关键发现 |
|------|------|------|----------|
| 1.1 技术可实现性 | 🟡 | 🟢 | 主体可行（`toml 0.8.23` / `toml_edit 0.22.27` 已在 Cargo.lock 与本机 cache）；`ys-config` 已收窄为纯 TOML，两处注入缝（`logging::init` / `ReadTool::with_result_budget`）已写明 |
| 1.2 依赖成熟度 | 🟢 | 🟢 | `toml`/`toml_edit` 为 Rust 生态标准件；`ys-config` 新增依赖只有 `serde`/`toml`/`toml_edit` |
| 1.3 实现周期 | 🟡 | 🟢 | 已加 §12 四个可独立验证的阶段（P1–P4，每阶段列出会变绿的不变量） |
| 2.1 模块边界 | 🟡 | 🟢 | `ys-config` 只做纯 TOML（R1 已改）；`[runtime]` 已拆出 `[logging]`（R5） |
| 2.2 接口稳定性 | 🟢 | 🟢 | `Request::SetWebSearch` 带 `#[serde(default)]` 演进路径；`ConfigPaths` 单一入口 |
| 2.3 错误处理 | 🟢 | 🟢 | 迁移/读/写三路的失败分支都写明「落日志 + 不阻断」；单条非法不连坐保住（M3） |
| 2.4 并发安全 | 🟡 | 🟡 | 已改为明说「原子 rename 不半写，但**不防丢更新**，接受此代价」（R4）；锁内无 IO（好） |
| 2.5 资源管理 | 🟢 | 🟢 | 无新增长生命周期资源；`RwLock` 只装 `Vec<Backend>` |
| 3.1 概念一致性 | 🟡 | 🟢 | `schema` 键已删（R7）；`[logging]` / `[runtime]` 已拆开（R5）；动态值不进配置（R9/R10） |
| 3.2 上手成本 | 🟢 | 🟢 | 一份 TOML + `--config`，概念数比现状（三文件 + 20 env）显著下降 |
| 4. 简洁性 / 反过度设计 | 🟡 | 🟢 | 3 项可删项（`schema`、`degraded_hint` 动态化、`[weixin].send_to`）已删；`KEY_SPECS` 保留（有当下收益） |
| 5.1 性能模型 | 🟢 | 🟢 | 不涉热路径；`backends()` 每次读锁取快照，量级为纳秒（`websearch` 单次调用 ms 级） |
| 5.2 故障模式 | 🟡 | 🟡 | 迁移半途失败有兜底；跨进程丢写已如实写入风险表与 §9（接受的代价，R4） |
| 5.3 可观测性 | 🟢 | 🟢 | 迁移/解析/写失败均落一行日志；回显含当前链序 |

## 风险排序

| # | 风险 | 影响 | 可能性 | 优先级 | 建议（及修订后落实形态） |
|---|------|------|--------|--------|------|
| R1 | `ys-config::resolve` 需要 `WebSearchConfig`（`adapters/tools-web`）与 `ys_component` 的默认常量，与「`ys-config` 零 `ys-*` 依赖」冲突 | 实现时要么破约束、要么把校验逻辑撕成两半 | 高（必然遇到） | **P0** | ✅ 已采纳 B 案：`ys-config` 只做纯 TOML（paths/document/migrate），`resolve` 留在 `apps/ys-agent/src/config.rs`（design §2、D1） |
| R2 | `logging::log()` 无参、每次重读 env（`apps/ys-agent/src/logging.rs:52-55`），而它被 `provider.rs:326`、`state.rs:33`、`subagent.rs:259` 等处调用 —— 那里**没有 `Config` 可传** | 删 `YUSHAN_LOG_DIR` 后 `log()` 无法知道 `--config` 派生的日志目录，会回落到 `~/.yushan/logs`，破 M5 | 高 | **P0** | ✅ 已采纳：装配期 `logging::init(paths.log_file)` 写进程级 `OnceLock`，此后只读（design §2、§3、M5、§6） |
| R3 | `read_result_budget()` 是无参函数（`crates/ys-tool/src/truncate.rs:18-24`），被 `adapters/tools-basic/src/read.rs:117,154,180` 三处调用；改配置后需要把值注入 `ReadTool`（现 `ReadTool::new(workspace)` 只有 workspace 一个参数） | `ys-tool` 无法读配置（它是库层、不该读文件）；不注入就仍是 env | 中 | **P1** | ✅ 已采纳：`ReadTool::with_result_budget(usize)`，由 `toolset.rs:45` 注入；删 `read_result_budget()` 与 env 常量（design §2、§6、§7） |
| R4 | 「跨进程并发用原子 `rename` 兜底、后果等价」——该论证只对**迁移**（幂等转换）成立；`/login` 写 key 与 `/context` 写窗口是 read-modify-write，两进程并发会**丢更新** | 用户同时开 TUI 与 weixin 桥时，一次写可能被另一次覆盖 | 中 | **P1** | ✅ 已采纳：§6 风险表与 §9 改为「不半写，但不防丢更新，接受此代价」，删「后果等价」 |
| R5 | `[runtime]` 段把 `debug` / `debug_args` / `channel_capacity` / `worker_threads` / `result_budget_bytes` 装一起 —— 语义混杂（日志档位与并发度、字节预算不同类） | 用户不知该去哪找；将来加项无处安放 | 中 | P2 | ✅ 已采纳：拆 `[logging]`（debug/debug_args）与 `[runtime]`（capacity/threads/budget）（design §1.1） |
| R6 | 无分阶段里程碑；测试改造量占一半以上工作量却未切分 | 一次大改难以中途验证，回滚成本高 | 中 | **P1** | ✅ 已采纳：design §12 新增 P1–P4 四个可独立验证的阶段 |
| R7 | `schema = 1` 现今无任何读点（设计自述「现今不校验」） | 装饰字段；且读者会以为有升级机制 | 高 | P2 | ✅ 已采纳：删除；§10 写明将来要加时必须被 `migrate` 真读 |
| R8 | 设计要求 `degraded_hint` 随热更新动态（§7 M4 括号里） | 该函数**只在启动期消费一次**（`apps/ys-agent/src/toolset.rs:158-160`），动态化无消费点 | 中 | P2 | ✅ 已采纳：从 M4 删掉该要求并注明理由 |
| R9 | `[weixin].send_to` 被当成配置项 | **`YUSHAN_WEIXIN_SEND_TO` 是每条消息按发送者动态注入的**（`apps/weixin-channel/src/bridge.rs:374` 用 `user` 变量；`cmd_send.rs:20` 亦按最近活跃用户），不是静态配置 | 中 | **P1** | ✅ 已采纳：schema 删 `send_to`，改 `--send-to <wxid>`；D4 加「动态值不进配置」判据 |
| R10 | `weixin` 的 `YUSHAN_MODEL` 注入（`apps/weixin-channel/src/turn/mod.rs:119`）是**按请求**的动态值（`TurnRequest.model`，来源 `BridgeConfig.model`，现恒 `None`） | 「改由透传的配置承担」不成立：动态模型不能靠静态配置 | 低 | P2 | ✅ 已采纳：`--model <name>` 旗标（design §2、D4） |
| R11 | `--config` 的「其余落点随父目录派生」未说明 `skills` 扫描根 | `skills` 根恒为 `<cwd>/.yushan/skills` + `<home>/.yushan/skills`（硬约束：无 env，D2′） | 低 | P2 | ✅ 已采纳：§1.4 写明 `--config` **不改** skills 根（§9 同步） |
| R12 | `weixin` 状态目录默认 `~/.ys-weixin-channel`，不在 `~/.yushan` 下，与「父目录派生」规则不一致 | 用户看到两处目录 | 低 | P2 | ✅ 已采纳：§1.4 写明默认值不变（用户数据零移动），仅 `[weixin].state_dir` 可覆盖 |

## 改进建议（第二轮：已全部落实，留档备查）

### 易修复（低风险快速改进）— 均已改

- **R7** ✅：删 `schema = 1`；§10 写明将来要加时必须被 `migrate` 真读（`> 当前` ⇒ 拒迁 + 日志）。
- **R8** ✅：从 M4 的不变量里去掉 `degraded_hint` 动态化要求（并注明「只在启动期消费一次，`toolset.rs:158-160`」）。
- **R9 / R10** ✅：schema 删 `[weixin].send_to`；`send_to` → `--send-to`、`model` → `--model`；D4 写明「动态值不进配置」。
- **R11 / R12** ✅：§1.4 补两句（`--config` 不改 skills 根；weixin 状态目录默认值不变），§9 同步。
- **R4** ✅：§6 风险表改为「可能丢写（接受的代价）」+「不半写但不防丢更新」，§9 删「后果等价」。

### 需讨论（已拍板）

- **R6 分阶段切法** ✅ 已写入 `design.md` §12：
  1. **P1**：`ys-config`（paths + document + migrate，纯 TOML）落地，旧 `config.rs` 仍用 JSON —— 纯新增，零行为变化，M1/M2/M6 变绿。
  2. **P2**：`Config::from_paths` + 迁移接通（读 TOML，仍读 env 作为临时兼容）；`logging::init` 缝 —— M1/M3/M5 变绿。
  3. **P3**：删 env 读点 + `--config`/`--channel`/`--send-to`/`--model` + `read_result_budget` 注入 + 测试改造（最大一块）—— M5/M7 变绿。
  4. **P4**：`/login` 配搜索 key + `WebConfig` 共享槽热生效 + weixin 侧 —— M4 变绿。
- **R1 的修法** ✅ 采纳 B：`ys-config` 只做纯 TOML（无域类型）；`resolve` 留在 `apps/ys-agent/src/config.rs`（沿用 `parse_user_config` 逻辑只换解析器）；weixin 只读 `[paths].sessions` 与 `[weixin].*`。
  - 否决 A（`ys-config` 依赖 `ys-tools-web` + `ys-component`）：会破「零 `ys-*`」并把它变成中层。
- **R2 的缝** ✅ 采纳 `OnceLock<PathBuf>`：装配期 `logging::init(paths.log_file)` 写一次、此后只读；不选「给 `log()` 加参数」（要改 ~12 个调用点）。

### 架构级

- **R1** 已按 B 案切开：`ys-config` 保持叶子，`resolve` 留 app（与现有 `parse_user_config` 位置一致，`apps/ys-agent/src/config.rs:754`）。

## 可删除 / 可简化项（第二轮：处理结果）

| 机制 | 删除依据 | 删除风险 | 处理 |
|---|---|---|---|
| `schema = 1` 键 | 无读点（设计自述「现今不校验」）→ 无需求 | 低 | ✅ 已删（§1.1、§10、ADR 同步） |
| `degraded_hint` 动态化要求 | 无消费点（只在启动期用一次，`toolset.rs:158-160`） | 无 | ✅ 已删该要求（M4 注） |
| `[weixin].send_to` 配置项 | 不是静态配置（按消息动态，`bridge.rs:374`） | 中（会写错实现） | ✅ 已删，改 `--send-to` 旗标 |
| `ys-config::resolve` 放 `ys-config` | 与「零 `ys-*` 依赖」冲突（R1）；且校验逻辑现成就在 `config.rs` | 低 | ✅ 留在 app（B 案） |
| `[runtime]` 单段装五类 | 语义混杂（R5） | 低 | ✅ 已拆 `[logging]` + `[runtime]` |
| `read_result_budget()` 无参 + env 常量 | 改配置后无参函数拿不到值（R3） | 中（要动 `ReadTool` 构造） | ✅ 已改 `ReadTool::with_result_budget`，删函数与常量 |
| `KEY_SPECS` 由 `TABLE` 派生 | **保留** —— 现 `WebSearchConfig::key_for` 是五臂 `match`（`adapters/tools-web/src/lib.rs:111-117`），派生能消掉重复，有当下收益 | — | 保留 |

## 总体评价

**第一轮：中上，可进入实现，但需先修 3 处再动手。**

- 大方向（一份 TOML、删 env、`--config`、复用 `/login` 热生效）站得住，失败分支与不变量写得实。
- 动手前必须改：R1（`ys-config` 边界自相矛盾）、R2（`logging::log` 没有注入缝，会破 M5）、R9（`send_to` 不是静态配置）。
- 建议同时修：R3（`read_result_budget` 注入落点）、R4（收窄并发论证）、R6（4 阶段里程碑）。
- 可删项：`schema`、`degraded_hint` 动态化要求、`[weixin].send_to`。

**第二轮（当前）：R1–R12 已全部落实到 `design.md` 与 `docs/adr/0084-*.md`；维度中 6 个 🟡 转为 🟢，剩 2 个 🟡 属「已如实声明的接受代价」（R4 跨进程丢写）与「不涉热路径的性能口径」，不阻塞实现。**

- 可直接进入 `exec-plan`，按 `design.md` §12 的 P1–P4 排期；无需再改设计。
- 实现期注意：P2 的过渡期「临时仍读 env」必须只存在于 P2 一个阶段内（P3 起彻底删除），否则会违反 D4。
