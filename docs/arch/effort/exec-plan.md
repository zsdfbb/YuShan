# `/effort` 思考档位命令 执行计划

> 每个任务按模块划分；依赖声明是并发调度的依据。

## 上下文引用

参考设计计划：`docs/arch/effort/design-plan.md`

## 基线

- **基线 ref**: `f4d5449`
- 用途: review 执行 `git diff <基线 ref> -- <files>` 取字节级证据（含 `??` 新文件）

## 任务清单

### Task 1: ys-core — `EffortLevel` [type=impl]
- **涉及目录**: `crates/ys-core/src/`
- **涉及文件**: `crates/ys-core/src/effort.rs`（新增）、`crates/ys-core/src/lib.rs`
- **描述**: 新增 `EffortLevel` 枚举（`Off/Minimal/Low/Medium/High/XHigh/Max`），实现 `FromStr`、`Display`、serde 与 `as_wire()`；在 `lib.rs` re-export。
- **关联测试任务**: T2
- **依赖**: 无

### Task 2: ys-core — EffortLevel 测试 [type=test]
- **涉及目录**: `crates/ys-core/src/`
- **涉及文件**: `crates/ys-core/src/effort.rs`（内联 `#[cfg(test)] mod tests`）
- **描述**: 覆盖七个档位的解析/显示/serde 往返、`default` 令牌不进入枚举（由上层解析）、非法值报错。变异：改一个 wire 拼写 ⇒ 红。
- **验证方法**: `cargo test -p ys-core effort` — 期望全部 passed
- **关联 impl**: T1
- **依赖**: T1

### Task 3: ys-protocol — `Request::SetEffort` [type=impl]
- **涉及目录**: `crates/ys-protocol/src/`
- **涉及文件**: `crates/ys-protocol/src/request.rs`
- **描述**: 新增 `SetEffort { effort: Option<EffortLevel> }` 变体；保持既有变体与 serde 形态不变。
- **关联测试任务**: T4
- **依赖**: T1

### Task 4: ys-protocol — 协议往返测试 [type=test]
- **涉及目录**: `crates/ys-protocol/src/`
- **涉及文件**: `crates/ys-protocol/src/request.rs`
- **描述**: `SetEffort { Some(High) }` / `{ None }` roundtrip；既有变体兼容性用例保持通过。
- **验证方法**: `cargo test -p ys-protocol` — 期望全部 passed
- **关联 impl**: T3
- **依赖**: T3

### Task 5: ys-session — `SessionMeta.effort` [type=impl]
- **涉及目录**: `crates/ys-session/src/`
- **涉及文件**: `crates/ys-session/src/meta.rs`
- **描述**: 新增 `#[serde(default)] pub effort: Option<EffortLevel>`；确保首行重写保留该字段。
- **关联测试任务**: T6
- **依赖**: T1

### Task 6: ys-session — meta 兼容测试 [type=test]
- **涉及目录**: `crates/ys-session/src/`
- **涉及文件**: `crates/ys-session/src/meta.rs`、`crates/ys-session/src/jsonl.rs`（测试）
- **描述**: 含值往返；旧 JSONL 缺键 ⇒ `None`；`set_meta` 重写后字段仍在。
- **验证方法**: `cargo test -p ys-session` — 期望全部 passed
- **关联 impl**: T5
- **依赖**: T5

### Task 7: adapter — 方言与 wire 字段 [type=impl]
- **涉及目录**: `adapters/model-openai-compatible/src/`
- **涉及文件**: `compat.rs`、`request.rs`、`lib.rs`
- **描述**: `ProviderCompat` 增加 `ReasoningDialect`（`None/OpenAiEffort/DeepSeek/OpenCodeGo`）并在四个构造器赋值；`OpenAICompatibleConfig` 增加 `effort: Option<EffortLevel>`；`ChatCompletionRequest` 增加 `reasoning_effort` / `thinking`；`translate_request` 实现四方言映射（`default` 不发、`minimax` 不发、`OpenCodeGo` 绝不同发两字段）。同步补齐 13 处结构体字面量。
- **关联测试任务**: T8
- **依赖**: T1

### Task 8: adapter — wire 映射测试 [type=test]
- **涉及目录**: `adapters/model-openai-compatible/src/`
- **涉及文件**: `lib.rs`（内联测试）、`compat.rs`（内联测试）
- **描述**: 四方言 × {off, 各档位, default} 的 JSON 断言；互斥约束；`skip_serializing_if` 保证未设置时无字段。
- **验证方法**: `cargo test -p ys-model-openai-compat` — 期望全部 passed
- **关联 impl**: T7
- **依赖**: T7

### Task 9: TUI — `/effort` 命令 [type=impl]
- **涉及目录**: `crates/ys-tui-coding/src/`
- **涉及文件**: `commands.rs`、`events.rs`、`view.rs`
- **描述**: `COMMANDS` 13→14；解析 `/effort [level|default]`；无参走本地显示；非法值走用法提示；`CodingView.effort`；`/status` 增加 effort 行。补全与 `/help` 继续从命令表派生。
- **关联测试任务**: T10
- **依赖**: T1、T3

### Task 10: TUI — 命令测试 [type=test]
- **涉及目录**: `crates/ys-tui-coding/src/`
- **涉及文件**: `commands.rs`、`events.rs`、`view.rs`（内联测试）
- **描述**: 命令表形状（14 条）、逐命令映射、合法/非法参数、无参显示、请求分发、`/status` 文本。
- **验证方法**: `cargo test -p ys-tui-coding` — 期望全部 passed
- **关联 impl**: T9
- **依赖**: T9

### Task 11: app — 接线、能力与持久化 [type=impl]
- **涉及目录**: `apps/coding-agent/src/`
- **涉及文件**: `config.rs`、`main.rs`、`view.rs`、`capabilities.rs`、`app_loop.rs`
- **描述**: `Config.effort`；两个 model 工厂读取 effort；启动时从 `resume_meta` 还原；`capabilities::set_effort`；`resume_session` / `build_candidate_model` 临时换入 effort；`app_loop` 新增 `Request::SetEffort` 臂与回合末 meta 写入；`build_view` 输出 effort。
- **关联测试任务**: T12
- **依赖**: T1、T3、T5、T7、T9

### Task 12: app — 能力/持久化测试 [type=test]
- **涉及目录**: `apps/coding-agent/src/`
- **涉及文件**: `config.rs`、`main.rs`、`view.rs`、`capabilities.rs`、`app_loop.rs`（内联测试）
- **描述**: set_effort 成功/无凭证/MiniMax 提示；resume 还原；finalize 三态写入；app_loop 穷尽分发与 `/new` 保留。
- **验证方法**: `cargo test -p ys-coding-agent` — 期望全部 passed
- **关联 impl**: T11
- **依赖**: T11

### Task 13: 文档与契约 [type=impl]
- **涉及目录**: `docs/`、`scripts/`
- **涉及文件**: `docs/architecture.md`、`docs/arch/coding-agent-tui/final.md`、`docs/arch/effort/final.md`（新增）、`scripts/doc-consistency.sh`
- **描述**: 更新命令表与计数（13→14）；新增 as-built 文档；文档一致性脚本断言同步。
- **关联测试任务**: T14
- **依赖**: T11

### Task 14: 文档一致性验证 [type=test]
- **涉及目录**: `scripts/`
- **涉及文件**: `scripts/doc-consistency.sh`
- **描述**: 脚本覆盖 `/effort` 与「14 条」，旧「13 条」断言消失。
- **验证方法**: `bash scripts/doc-consistency.sh` — 期望退出 0
- **关联 impl**: T13
- **依赖**: T13

## 波次计划（Phase 3 计算后回填）

| 单元 | 含任务 | 涉及文件 | 依赖 | 波次 | review 档 |
|------|--------|---------|------|------|-----------|
| U1 | T1-T6 | `crates/ys-core/`、`crates/ys-protocol/`、`crates/ys-session/` | 无 | W0 | deep |
| U2 | T7-T8 | `adapters/model-openai-compatible/` | U1 | W1 | deep |
| U3 | T9-T10 | `crates/ys-tui-coding/` | U1 | W1 | shallow |
| U4 | T11-T12 | `apps/coding-agent/` | U1、U2、U3 | W2 | deep |
| U5 | T13-T14 | `docs/`、`scripts/` | U4 | W3 | shallow |

> 同波文件集互不相交。U4 依赖 U3 的 `CodingView.effort` 字段与 U2 的 adapter 配置字段。
>
> 执行结果：U1/U2/U3/U4/U5 全部完成；U6 为 U4 review 的 P0 修复单元（子 Agent 缓存键含 `effort`）。

## 验证清单

- [ ] 所有 (impl, test) 配对均 completed
- [ ] `cargo test -p ys-core -p ys-protocol -p ys-session -p ys-model-openai-compat -p ys-coding-agent -p ys-tui-coding`
- [ ] `cargo test --workspace`
- [ ] `cargo clippy --all-targets`
- [ ] `bash scripts/doc-consistency.sh`
- [ ] N9 手测由用户勾选（真实凭证）
