# 自学习回路（知识分层）执行计划

> 本文件是调度图。单元在 Phase 2 定稿，Phase 3 不再重算。
> 单元 = 一个可独立验证的不变量 / 契约，不是「一个目录」。

## 上下文引用
参考设计计划：`docs/design-plans/2026-12-27-knowledge-layers.md`
设计：`docs/arch/knowledge-layers/design-learning.md` · 评审：`docs/arch/knowledge-layers/review.md`

## 接口冻结（soft 依赖的前提）
- `ys_tools_memory::Scope { Project, User }` — 本轮新定稿（U1 内部，`scope` 字符串 `project`/`user`，`user` 落 `USER.md` 画像）。
- `MemoryStore::open(roots)` — 不变；新增 `open_with_profile(roots, profile: Option<PathBuf>)`。
- `MemoryStore::add_in / revise_in / retire_in(&self, scope: Scope, id, text, source)` — 本轮新定稿（U1）。
- `MemoryStore::profile_block(&self) -> String` — 空则空串（U1）；`render::user_profile_block(entries)` 同。
- `Config::learn_enabled(&self) -> bool` — 缺省 `true`（U2）。
- `Config::user_profile_path() -> Option<PathBuf>` — `~/.yushan/USER.md`（U2）。
- `Agent::specs(&self) -> &[ToolSpec]` / `Agent::limits(&self) -> &RunLimits` / `Agent::run_turn_with(...)` — 本轮新定稿（U3）。

## 基线
- **基线 ref**: `9901c291c58890a573481fc35c21992ee0402c4c`（备份分支 `sw-backup/knowledge-layers` @ `7399195`）
- **工作区快照**: `/home/zs/Develop/YuShan/.git/sw-snapshot-knowledge-layers.txt`

## 执行单元一览

| 单元 | 不变量 / 契约（一句话） | files（glob） | deps | weight | review |
|------|------------------------|---------------|------|--------|--------|
| U1 | `remember` 必填 `scope`；`scope=user` 只写 `~/.yushan/USER.md`（独立 24 条 / 160 B 配额），`profile_block()` 空则空串 | `adapters/tools-memory/src/store.rs`, `adapters/tools-memory/src/tool.rs`, `adapters/tools-memory/src/render.rs` | — | L | deep |
| U2 | `build_base_blocks` 拼 `<user_profile>`（空则零字节）；`learn` 缺省 `true`；`learn` 旁记忆仍缺省关 | `apps/ys-agent/src/config.rs`, `apps/ys-agent/src/prompt.rs`, `apps/ys-agent/src/assembly.rs`, `apps/ys-agent/src/tool_prompts.rs` | U1(hard) | M | deep |
| U3 | `reflect`：两计数器 10/15 + 写后清零；`should_reflect` 纯函数；复盘复用父 `Agent`（只换审批器与 limits）⇒ 前缀字节天然一致 | `apps/ys-agent/src/reflect.rs`, `crates/ys-runtime/src/agent.rs` | U1(soft), U2(soft) | L | deep |
| U4 | 三处触发点 + `/remember` + 复盘的可见性（TUI 状态行 / `-p` `--json` 走 stderr 不进 stdout） | `apps/ys-agent/src/app_loop.rs`, `apps/ys-agent/src/main.rs`, `crates/ys-tui-coding/src/draw.rs`, `crates/ys-tui-coding/src/app.rs` | U3(hard) | L | deep |

## 单元详情

### U1 — `USER.md` 画像层 + `remember` 必填 `scope`  [deep]

- **涉及文件**: `adapters/tools-memory/src/store.rs`（`Layer` 第三变体、`Scope`、`open_with_profile`、`add_in`/`revise_in`/`retire_in`、`profile_block`）、
  `adapters/tools-memory/src/tool.rs`（spec 加 `scope`、`parse` 校验、`call` 分派、夹具补 `scope`）、
  `adapters/tools-memory/src/render.rs`（`user_profile_block`）
- **不变量**:
  - M6：缺 `scope` 必拒（文案列 `user` / `project` 两个合法值）；非法值拒；`scope=user` 只写 `USER.md`，不碰 `MEMORY.md`。
  - M7：画像层超 24 条 / 单条超 160 B 必拒（回喂现状），不截断；配额与 `MEMORY.md` 各自独立。
  - `profile_block()` 空 ⇒ 空串（不含标签）；非空 ⇒ `<user_profile>\n- …\n</user_profile>`。
  - 既有 2 层记忆的 `add`/`revise`/`retire`（无 scope）行为逐字节不变。
- **测试场景**: 缺 scope / 非法 scope / user 只写 USER.md / project 只写 MEMORY.md / 画像满 24 / 超 160 B / 空画像 ⇒ 空串 / 既有 2 层回归
- **验证命令**:
  - `./scripts/par-test.sh 8 -- ys-tools-memory` — 期望全绿
  - `./scripts/cargo-build.sh -p ys-tools-memory` — 期望退出 0
  - `python3 scripts/lint-fn-length.py && python3 scripts/lint-fn-name.py` — 期望退出 0
- **变异要求**:
  - `scope` 缺省落 `project` ⇒ 「缺 scope 必拒」用例红。
  - 画像配额改成与记忆共享 24 条 ⇒ 「记忆 24 条满时画像仍可写」用例红。
  - `profile_block` 空也渲染标签 ⇒ 「空画像空串」用例红。
- **MANUAL_ACK_REQUIRED**: [ ] 无

### U2 — 常驻 `<user_profile>` 段 + `learn` 开关  [deep]

- **涉及文件**: `apps/ys-agent/src/config.rs`、`apps/ys-agent/src/prompt.rs`、`apps/ys-agent/src/assembly.rs`、`apps/ys-agent/src/tool_prompts.rs`
- **不变量**:
  - M8：画像为空 ⇒ `build_system_prompt` 输出**逐字节等于**不含该功能的今天（不渲染标签、不渲染空行）。
  - 画像非空 ⇒ 稳定前缀含 `<user_profile>` 段，位置在 `<project_context>` 之后。
  - `learn_enabled()` 缺省 `true`；`memory_enabled()` 缺省仍 `false`（既有测试 `test_memory_enabled_reads_config_only` 一条不改就绿）。
  - `remember` 的 snippet / guideline 说明 `scope`。
- **测试场景**: 空画像零字节 / 非空画像含段 / `learn` 缺省 true 与显式 false / `memory` 缺省仍 false
- **验证命令**:
  - `./scripts/par-test.sh 8 -- ys-agent` — 期望全绿
  - `./scripts/cargo-build.sh -p ys-agent` — 期望退出 0
  - `python3 scripts/lint-fn-length.py && python3 scripts/lint-fn-name.py` — 期望退出 0
- **变异要求**:
  - 空画像也渲染标签 ⇒ M8 用例红。
  - `learn_enabled` 缺省改成 `false` ⇒ 缺省 true 用例红。
- **MANUAL_ACK_REQUIRED**: [ ] 无

### U3 — `reflect` 判据、计数器与复盘回合  [deep]

- **涉及文件**: `apps/ys-agent/src/reflect.rs`（新）、`crates/ys-runtime/src/agent.rs`（`specs()` / `limits()` / `run_turn_with()`）
- **不变量**:
  - M5′：10 个用户回合 ⇒ 跑 1 次；15 次工具迭代 ⇒ 跑 1 次；未到阈一次不跑；跑完两计数归零。
  - M5″：本回合调过 `remember` ⇒ 两计数归零且本回合不跑自动复盘。
  - M1：复盘回合所用 `Agent` 的 `system_prompt` 字节、`specs()` JSON、model id 与父**相等**（同一 `Agent` 实例 ⇒ 构造上成立，断言锁死）。
  - M2：复盘回合工具数 == 父表工具数；非白名单调用得 `is_error` 结果，且 `reason` 列出自名单并说别重试。
  - M3：复盘前后真会话长度不变、无新事件（`NoopEventSink` + `MemorySession`）。
  - M4：复盘写入后父 `store.profile_snapshot()/snapshot()` 立即可见。
  - `should_reflect` 五个输入（learn / completed / 两计数 / 历史占比）任一不满足 ⇒ false；explicit 绕过计数但不绕过占比与 completed。
- **测试场景**: 计数门控 / 写后清零 / 占比超 60% 跳过 / 未 Completed 跳过 / 开关关跳过 / 白名单拒绝文案 / 复盘写入后镜像可见 / 会话零增长
- **验证命令**:
  - `./scripts/par-test.sh 8 -- reflect` — 期望全绿
  - `./scripts/cargo-build.sh -p ys-agent -p ys-runtime` — 期望退出 0
  - `python3 scripts/lint-fn-length.py && python3 scripts/lint-fn-name.py` — 期望退出 0
- **变异要求**:
  - 去掉计数（退回每回合都跑）⇒ 「10 回合只跑 1 次」用例红。
  - 去掉写后清零 ⇒ 清零用例红。
  - 白名单改成 `AutoApprove` ⇒ 非白名单调用得 `is_error` 用例红。
- **MANUAL_ACK_REQUIRED**: [ ] 无

### U4 — 三处触发点、`/remember` 与可见性  [deep]

- **涉及文件**: `apps/ys-agent/src/app_loop.rs`、`apps/ys-agent/src/main.rs`、`crates/ys-tui-coding/src/draw.rs`、`crates/ys-tui-coding/src/app.rs`
- **不变量**:
  - M10：复盘跑了 ⇒ `Outbound::Output` 恰好一条 `⟳ 复盘中…` + 一条结果行（`✓ 学到 N 条` / `✓ 学完，没值得记的`）；**不新增 `AgentEvent` / `Outbound` 变体**；`-p` / `--json` 下这两行在 **stderr**、stdout 一行不含 `⟳`。
  - M11：计数未到阈 ⇒ 一条 `Outbound::Output` 都不发。
  - M9：`/remember <文本>` ⇒ 当回合直接写（不过模型），不看计数。
  - 三处入口（TUI / `-p` / `--json`）行为一致。
- **测试场景**: 触发后两条输出 / 未触发零输出 / `-p` stdout 干净 / `/remember` 直接写 / TUI 状态行一段
- **验证命令**:
  - `./scripts/par-test.sh 8 -- ys-agent` + `./scripts/par-test.sh 8 -- ys-tui-coding` — 期望全绿
  - `./scripts/cargo-build.sh` — 期望退出 0
  - `python3 scripts/lint-fn-length.py && python3 scripts/lint-fn-name.py` — 期望退出 0
- **变异要求**:
  - 未到阈也发 `⟳` ⇒ M11 用例红。
  - 开始行拧到 stdout ⇒ 「`-p` 输出不含 `⟳`」用例红。
  - `/remember` 塞进计数闸 ⇒ M9 用例红。
- **MANUAL_ACK_REQUIRED**: [ ] 无

## 验证清单
- [ ] 每个不变量都有对应用例，且能被破坏后变红
- [ ] `bash scripts/check-dag.sh docs/exec-plans/2026-12-27-knowledge-layers.md` — PASS
- [ ] `python3 scripts/lint-fn-length.py` / `lint-fn-name.py` — 退出 0
