# 自学习回路（知识分层）设计计划

## 背景

- 设计正文：`docs/arch/knowledge-layers/design-learning.md`（541 行，三轮修订后定稿）。
  评审：同目录 `review.md`。决策：`docs/adr/0097-self-learning-reflection-loop.md`。
- 现状：`remember` 只写两层项目/用户记忆（`~/.yushan/memory/MEMORY.md`），
  用户画像无处安放、无自学习回路、`remember` 无 `scope` 参数。
- 目标：① `~/.yushan/USER.md` 用户画像层；② `remember` 必填 `scope`；
  ③ 回合结束后自动复盘回合（计数器门控 10/15 + 写后清零）；④ 用户显式入口（`/remember`）；
  ⑤ 复盘可见（状态行两段）。

## 设计（as-designed，逐条对齐 `design-learning.md`）

- **产物一 `~/.yushan/USER.md`**：`Layer` 第三变体，与 `MEMORY.md` **同一套**常量
  （`MAX_TEXT_BYTES=160` / `MAX_ENTRIES=24`）、同一套坏行丢弃与 `- {text} ({id})` 行格式。
  路径**独立于 `memory_roots`**（那两个根是 `<cwd>/.yushan/memory` 与 `~/.yushan/memory`，
  画像要的是 `~/.yushan/USER.md` —— 见 Phase 1 核实偏差 C）。
- **产物二 注入**：`build_base_blocks` 产 `<user_profile>` 段；**空则零字节**（M8）。
- **产物三 `remember` 必填 `scope`**：`user` | `project`，缺/错值一律拒绝，无缺省（M6）。
- **触发（D8）**：两个跨回合计数器 `turns_since_memory`（阈 10）/ `iters_since_skill`（阈 15），
  任一过阈跑一次；本回合模型调过 `remember` ⇒ 两计数清零（写后清零，M5″）；
  `/new` 归零（不做跨会话恢复）。
- **复盘回合（D1/D2/D3）**：父 agent 原样再跑一回合（system 字节、spec JSON、model 相同 ⇒ 命中前缀缓存）；
  工具限制走 `ApprovalHandler` 运行期拒绝；`MemorySession` + `NoopEventSink`，不写 jsonl、不回灌（M3）。
- **显式入口（D9）**：`/remember <文本>` 直接写（不过模型），**不被计数拦**（M9）。
- **可见性（D10）**：`Outbound::Output` 两段纯文本 —— TUI 走状态行、`-p` / `--json` 走 **stderr**
  绝不进 stdout（M10）；没跑就一条都不发（M11）。

## Phase 1 核实发现的四处偏差（已在本计划内修正）

| # | 设计原文 | 实际代码 | 处置 |
|---|---|---|---|
| A | 「记忆随之**默认开**」（D7） | `Config::memory_enabled()` 缺省 `false`（`config.rs:537`），且既有测试 `test_memory_enabled_reads_config_only` 断言「默认必须关」 | **不翻既有默认**：`learn` 新键缺省 `true`，`memory` 保持缺省 `false` 并保留原测试。`learn=true` 但 `memory` 关 ⇒ 复盘能写 `USER.md`（画像不依赖记忆开关），`scope=project` 拒绝并说明原因。这样 D7 的「用户价值」落在画像上，不打破既有 opt-in 契约 |
| B | `post_turn.rs:39-43` | 文件在 `apps/ys-agent/src/post_turn.rs`（不在 `ys-loop`） | 实施时引完整路径 |
| C | `~/.yushan/USER.md` | `memory_roots` 只给 `…/memory` 两个目录，挂不下顶层文件 | 画像根单独派生（`Config::user_profile_path()`），`MemoryStore` 收第三个可选根 |
| D | 「12 处夹具」 | 实测 15 处 `json!` 带 `"action"`（`tool.rs` 14 + `memory_inject.rs:184` 1） | 实施时一次改完，数量以实际为准 |

## 涉及文件

- `adapters/tools-memory/src/store.rs` — `Layer` 第三变体 `Profile`、`roots[2]`、`apply`/`persist`/`merged`/`locate` 三处 match 臂、`Scope` 枚举与 `add_in`/`revise_in`/`retire_in` 带 scope 的入口
- `adapters/tools-memory/src/tool.rs` — spec 加 `scope`（`required` 加它）、`parse` 校验、`call` 按 scope 走、15 处夹具补 `scope`
- `adapters/tools-memory/src/render.rs` — `user_profile_block()` 纯函数（空则空串）
- `apps/ys-agent/src/config.rs` — `learn` 顶层键（缺省 `true`）、`user_profile_path()`
- `apps/ys-agent/src/prompt.rs` — `build_base_blocks` 拼 `<user_profile>`（空则零字节）
- `apps/ys-agent/src/reflect.rs` — **新文件**：`ReflectState` 两计数器、`should_reflect` 纯函数、复盘回合装配与执行、`ApprovalGate`、状态行两段文案
- `apps/ys-agent/src/app_loop.rs` — 三处触发点（TUI `handle_prompt` 之后）、写后清零挂钩、`/remember` 命令
- `apps/ys-agent/src/main.rs` — `-p` / `--json` 两处触发点 + stderr 分流
- `crates/ys-runtime/src/agent.rs` — `specs()` / `limits()` 两个访问器
- `crates/ys-tui-coding/src/draw.rs` — `status_segments` 插一段
- `crates/ys-tui-coding/src/commands.rs` — `/remember` 命令解析（若走协议：`Request` 加变体需评估，见下）
- `apps/ys-agent/src/tool_prompts.rs` — `remember` 的 snippet / guideline 加 `scope`

## 测试策略

### 测试合同（Phase 3 审查依据）

#### T1 · `scope` 必填且落点唯一（M6）
- **验收**: `cargo test -p ys-tools-memory scope` — 缺 scope 拒绝且文案列合法值；
  `scope=user` 只写 `USER.md`、`scope=project` 只写 `MEMORY.md`；非法值拒绝。
- **变异靶**: 缺省 scope 落到 project ⇒ 缺 scope 用例红。
- **优先级**: 必测 · **验收人**: review subagent

#### T2 · 画像有界（M7）
- **验收**: 满 24 条 / 超 160 B ⇒ 拒绝并回喂现状，不截断。
- **变异靶**: 满时静默截断 ⇒ 用例红。
- **优先级**: 必测

#### T3 · 空画像零字节（M8）
- **验收**: `USER.md` 不存在 / 空 ⇒ `build_system_prompt` 与今天逐字节相同。
- **变异靶**: 空也渲染空标签 ⇒ 用例红。
- **优先级**: 必测

#### T4 · 复盘前缀逐字节一致（M1）
- **验收**: 复盘 agent 的 `system_prompt` 字节、`specs()` JSON、model id 与父相等。
- **变异靶**: 复盘改 system prompt ⇒ 断言红。
- **优先级**: 必测

#### T5 · 工具限制在运行期（M2）
- **验收**: 复盘 agent 工具数 == 父；非白名单调用得 `is_error` 结果。
- **变异靶**: 装配期 retain ⇒ M1 断言红。
- **优先级**: 必测

#### T6 · 结果不回灌（M3）
- **验收**: 复盘跑完后真 session 长度不变、无新事件、jsonl 行数不变。
- **变异靶**: 把复盘历史写进真 session ⇒ 长度断言红。
- **优先级**: 必测

#### T7 · 记忆镜像不分叉（M4）
- **验收**: 复盘写入后父 `store.snapshot()` 立即含新条目。
- **变异靶**: 复盘另建 `MemoryStore::open` ⇒ 断言红。
- **优先级**: 必测

#### T8 · 计数器门控（M5′）
- **验收**: 10 个用户回合跑 1 次；15 次工具迭代跑 1 次；未到阈不跑；跑完两计数归零。
- **变异靶**: 去掉计数 ⇒ 「10 回合只跑 1 次」断言红。
- **优先级**: 必测

#### T9 · 写后清零（M5″）
- **验收**: 本回合调过 `remember` ⇒ 两计数归零且不跑自动复盘。
- **变异靶**: 去掉清零 ⇒ 用例红。
- **优先级**: 必测

#### T10 · 显式入口不被计数拦（M9）
- **验收**: 计数为 0 时 `/remember x` ⇒ 仍当回合写。
- **变异靶**: 显式入口塞进计数闸 ⇒ 用例红。
- **优先级**: 必测

#### T11 · 可见性（M10）
- **验收**: 复盘跑了 ⇒ 恰好一条 `⟳ 复盘中…` + 一条结果行；协议变体集合不变；
  `-p` / `--json` 下这两行在 stderr 不在 stdout。
- **变异靶**: 新增 `AgentEvent::ReflectStarted` ⇒ 变体集合断言红；开始行拧到 stdout ⇒ 用例红。
- **优先级**: 必测

#### T12 · 静默（M11）
- **验收**: 计数未到阈 ⇒ 一条 `Outbound::Output` 都不发。
- **变异靶**: 未到阈也发 `⟳` ⇒ 用例红。
- **优先级**: 必测

### 编排方案

**full**（用户已放行，不再确认）。
