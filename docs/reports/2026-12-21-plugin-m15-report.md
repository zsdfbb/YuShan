# plugin-kernel（`ys-plugin` M1.5）—— 修改报告

> 基线：`6ec5b89995dea95e372409bb0ffdfd4ce0da00bb`（工作区干净，未产生 commit）
> 工作区快照：`/home/zs/Develop/YuShan/.git/worktrees/1797870363_081399724/sw-snapshot-2026-12-21-plugin-m15.txt`
> 编排方案：`sequential-workflow` 的 `quick`（设计已定稿于 `docs/arch/plugin-kernel/context.md` §9，跳过 Write 阶段；N=1 ⇒ orchestrator 直接实现 + 1 次 deep 独立 review）

## 验收合同

本表从 Phase 1 的测试合同誊抄，Phase 5 逐条核对。

| # | 条目 | 优先级 | 验收方法 |
|---|---|---|---|
| N1 | `AgentBuilder::agent_loop(...)` 能替换执行策略（自定义 `AgentLoop` 被 `run_turn` 真的调到） | 必测 | `cargo test -p ys-runtime agent_loop_setter_replaces_execution_strategy` → 1 passed |
| N2 | `RuntimeContext.summarizer` 注入优先、未注入回落 `ModelSummarizer`；`AgentBuilder::summarizer(...)` 把第三方摘要器送到 `RuntimeContext` | 必测 | `cargo test -p ys-runtime summarizer_setter_reaches_runtime_context` + `cargo test -p ys-loop injected_summarizer_wins_on_`（串行/并行各一条） |
| N3 | `ApprovalChain`：`needs_approval` 任一、`request_approval` 首个 `Denied` 一票否决且不再问后续 handler、全通过/空链 ⇒ `Approved`；trait 签名不变 | 必测 | `cargo test -p ys-tool approval_chain_` → 2 passed |
| N4 | `RuntimeContext.summarizer` 默认 `None`、`with_summarizer` 后 `Some`（与 `with_boundary`/`with_subagent` 同形） | 必测 | `cargo test -p ys-component --lib`（`context.rs` 既有 `with_*` 用例同批） |
| N5 | `ys-runtime::prelude` 导出 `Summarizer` / `ApprovalChain`（facade 可达性） | 必测 | `grep -n "Summarizer\|ApprovalChain" crates/ys-runtime/src/prelude.rs` |
| 护栏 N6 | 既有测试全绿、零行为变化 | 必测 | `./scripts/par-test.sh` → 72 个测试二进制全部通过 |
| 护栏 N7 | `prefix_fingerprint_is_anchored_and_stable` 仍绿 | 必测 | `cargo test -p ys-agent --bin ys-agent prefix_fingerprint` → 1 passed |
| 护栏 N8 | `ys-core` / `ys-event` / `ys-protocol` 仍零 tokio | 必测 | `cargo tree -p ys-core/-p ys-event/-p ys-protocol -e normal \| grep -c tokio` == 0（三者同） |
| 护栏 N9 | 函数 ≤100 代码行、注释 ≤1 行 | 必测 | `python3 scripts/lint-fn-length.py` 全绿；`python3 scripts/audit.py comments` 无新增违规 |

## 变更摘要

按 `docs/arch/plugin-kernel/context.md` §9「M1.5 —— 补齐内核可达性（无消费者，机械）」补齐三条缝，
并顺带补上 `AgentBuilder::summarizer(...)`（否则 `Summarizer` 仍只有一个内部构造点，缝不可达）。
10 个文件（含 `scripts/mutation.py`），+380 / -10 行；零行为变化，默认路径逐字节不变。

## 执行效率度量

```
- 单元数 N = 1 ; 单元平均文件数 = 10 ; 单元平均墙钟 = —（N=1，无并行分母）
- subagent 调用总数 = 2（deep review 2 轮；impl 0——N=1 由 orchestrator 直接实现）
- 判据: N ≤ 6 且 并发利用率 不适用（N=1） → 未触发「拆分过细」
```

| 单元 | deps | review 档 | 轮次 | 结果 |
|---|---|---|---|---|
| U1 | — | deep | 2 | ✅ 第二轮通过（首轮判不通过，两条 P1 + 两条 P2 已修） |

- **基线 ref**: `6ec5b89` · **subagent 中断**: 0 次
- **基线全量 diff**: 10 个文件，与计划一致，无计划外改动
- **工作区快照 diff**: 无额外脏文件

## 文件变更清单

| 操作 | 文件 | 说明 |
|---|---|---|
| M | `crates/ys-component/src/context.rs` | `RuntimeContext.summarizer: Option<&'a dyn Summarizer>` + `with_summarizer(...)` |
| M | `crates/ys-loop/src/basic.rs` | 两处调用点（串行 `invoke_tool` / 并行 `run_parallel_segment`）改「注入优先、`ModelSummarizer` 回落」 |
| M | `crates/ys-loop/src/lib.rs` | 摘要器优先级两条用例（串行/并行各一条）+ 共用 `SummaryProbe`/`probe_sees_injected_summarizer` |
| M | `crates/ys-runtime/src/builder.rs` | `AgentBuilder::agent_loop(...)` + `AgentBuilder::summarizer(...)` + `summarizer` 字段 |
| M | `crates/ys-runtime/src/agent.rs` | `Agent.summarizer` 字段 + `run_turn` 填 `ctx.summarizer` |
| M | `crates/ys-runtime/src/prelude.rs` | 导出 `Summarizer`、`ApprovalChain` |
| M | `crates/ys-runtime/src/lib.rs` | `agent_loop_setter_replaces_execution_strategy` / `summarizer_setter_reaches_runtime_context` |
| M | `crates/ys-tool/src/approval.rs` | `ApprovalChain`（`new` / `needs_approval` any / `request_approval` 一票否决短路）+ 2 条用例 |
| M | `crates/ys-tool/src/lib.rs` | re-export `ApprovalChain` |
| M | `scripts/mutation.py` | `plugin` 组新增 2 条注入点（并行段忽略注入摘要器 / `ApprovalChain` 不短路） |
| M | `docs/design-final/tools-web.md` | 摘要器接线描述改为「注入优先 + `ModelSummarizer` 回落」 |
| M | `docs/TODO.md` | 删除 M1.5 条目（完成即删） |

## 测试结果

| 类型 | 命令 | 结果 |
|---|---|---|
| UT | `cargo test -p ys-tool -p ys-component -p ys-runtime -p ys-loop` | ✅ 15 / 143 / 13 / 5 / 9 / 70 passed |
| 全量 | `./scripts/par-test.sh` | ✅ 72 个测试二进制全部通过（两轮；首轮 1 例 `parent_bash_runs_under_sandbox` 并行偶发失败，单跑通过 + 第二轮全绿） |
| 指纹护栏 | `cargo test -p ys-agent --bin ys-agent prefix_fingerprint` | ✅ 1 passed（`prefix_fingerprint_is_anchored_and_stable`） |
| 零 tokio | `cargo tree -p ys-{core,event,protocol} -e normal \| grep -c tokio` | ✅ 0 / 0 / 0 |
| Lint | `python3 scripts/lint-fn-length.py` | ✅ 全部函数 ≤100 行 |
| Lint | `cargo clippy -p ys-tool -p ys-component -p ys-runtime -p ys-loop --all-targets` | ✅ 0 新告警 |
| Lint | `cargo fmt -p ys-tool -p ys-component -p ys-runtime -p ys-loop -- --check` | ✅ 通过（全仓既有分歧不在本次文件内） |
| 变异锚点 | `python3 scripts/mutation.py --check-anchors` | ✅ 85/85 恰好命中一次 |
| 变异 | `python3 scripts/mutation.py plugin 11 12` | ✅ 2/2 被抓住 |

## 变异证据汇总

| # | 不变量 | 改坏什么 | 哪条用例变红 | 谁做的 |
|---|---|---|---|---|
| M-a | `agent_loop` setter 生效 | `build()` 忽略 `self.loop_impl` 恒用 `BasicLoop` | `agent_loop_setter_replaces_execution_strategy` | orchestrator；review 复跑确认 |
| M-b | 串行/并行两处都注入优先 | 两处同时改成 `&fallback` | `injected_summarizer_wins_on_serial_path` + `..._parallel_path` | orchestrator |
| M-c | 并行调用点单独生效 | 只改并行处为 `&fallback`（**首轮未抓住**，补用例后被抓住） | `injected_summarizer_wins_on_parallel_path` | review 首轮发现；补完后 `mutation.py plugin 11` 复跑确认 |
| M-d | `ApprovalChain` 一票否决 | `Denied` 当 `Approved` | `approval_chain_first_denied_vetoes` | orchestrator；review 复跑确认 |
| M-e | 一票否决**短路**（不再问后续） | 问完所有 handler 但仍返回首个 `Denied`（**首轮未抓住**，补计数断言后被抓住） | `approval_chain_first_denied_vetoes` | review 首轮发现；补完后 `mutation.py plugin 12` 复跑确认 |

## 审查结果（两轮 deep review）

**首轮：不通过**（P0 无 / P1 两条 / P2 两条）：

| 发现 | 级别 | 处理 |
|---|---|---|
| P1-1 并行路径无测试覆盖：探针 `is_concurrency_safe()` 默认 `false` ⇒ 只走串行；单点改坏并行处 142 个测试仍全绿 | P1 | 拆成 `injected_summarizer_wins_on_serial_path` / `..._parallel_path`（`SummaryProbe{safe}`），并行点登记进 `mutation.py plugin 11` |
| P1-2 「否决后不再问后续 handler」无声称承载：`Fixed` 不记调用次数 | P1 | `Fixed.calls: Arc<AtomicUsize>`，断言 `first_calls==1`、`second_calls==0`；登记进 `mutation.py plugin 12` |
| P2-3 `ys-runtime::prelude` 未导出 `Summarizer`/`ApprovalChain`，facade 可达性打折 | P2 | prelude 补两个导出 |
| P2-4 `summarizer_setter_reaches_runtime_context` 只断言 `is_some()`，未验「是那个实例」 | P2 | 改为行为断言：`InspectLoop` 真的调 `summarize` 并比对返回 `"s"` |

**第二轮：通过**（P0 无 / P1 无 / P2 三条非阻塞）：

| 发现 | 级别 | 处理 |
|---|---|---|
| `docs/design-final/tools-web.md:37` 仍写「唯一生产接线点：就地构造 ModelSummarizer」 | P2 | 本轮已更新该节（注入优先 + 回落） |
| 校验命令 `cargo test -p ys-agent --lib prefix_fingerprint` 不成立（无 lib target） | P2 | 后续改用 `--bin ys-agent` |
| `plugin` 组新条的 `package` 是 `ys-loop` / `ys-tool`，与组名不语义一致 | P2 | 已知分组约定问题，不阻塞；未改 |

## Phase 5 核对结果

| # | 结果 | 证据 |
|---|---|---|
| N1 | ✅ | `agent_loop_setter_replaces_execution_strategy`（双断言：`called` + `rounds == 7`） |
| N2 | ✅ | `summarizer_setter_reaches_runtime_context`（`Some(Some("s"))` / `Some(None)`）+ 串行/并行两条摘要器优先级用例 |
| N3 | ✅ | `approval_chain_needs_approval_is_any` / `approval_chain_first_denied_vetoes`（含 `reason` 逐字 + 短路计数） |
| N4 | ✅ | `ys-component` 既有 `with_*` 同批用例 + `RuntimeContext::new` 8 参数位置未改 |
| N5 | ✅ | `crates/ys-runtime/src/prelude.rs` 导出 `Summarizer` / `ApprovalChain` |
| N6 | ✅ | `./scripts/par-test.sh` 72 个测试二进制全通过（第二轮） |
| N7 | ✅ | `prefix_fingerprint_is_anchored_and_stable` → 1 passed |
| N8 | ✅ | `cargo tree` 三者 `grep -c tokio` == 0 |
| N9 | ✅ | `lint-fn-length.py` 全绿；`audit.py comments` 无新增违规 |

## 遗留（非阻塞）

- `scripts/mutation.py` 的 `plugin` 组现在混有 `ys-loop` / `ys-tool` 的条目（组名与包名不语义一致）。
  若将来组内条目继续增多，可拆出 `seams` 组。
- 全量测试首轮 `assembly::tests::parent_bash_runs_under_sandbox` 并行偶发失败一次（单跑通过、第二轮全绿），
  未定位到与本次改动的关联，疑为并行沙箱探测与 `$HOME` 探针文件的竞态（既有问题，不在本次范围）。
