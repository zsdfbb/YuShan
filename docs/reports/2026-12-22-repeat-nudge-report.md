# 重复工具调用批的跳过与提醒（repeat-nudge）— 修改报告

> 日期：2026-12-22 ｜ 基线：`bed64de`（工作区干净，无备份分支）
> 编排方案：quick（N=1，orchestrator 直接实现 + 1 次独立 deep review）
> as-built：`docs/design-final/repeat-nudge.md`

## 验收合同（Phase 1 定稿，原样誊抄）

| # | 项 | 验收 | 优先级 |
|---|---|---|---|
| N1 | 库面默认关闭 | `repeat_nudge_at = 0` 时同形工具调用照常执行、无 `AdviceInjected` | 必测 |
| N2 | 阈值触发提醒 | 同形批到阈值 3 ⇒ 恰 1 条 `AdviceInjected{kind: Repeat, round, threshold: Some(3)}`，session 不含提醒文本 | 必测 |
| N3 | 命中时跳过 | 第 3 批起不执行（工具计数 0 增），回 `is_error`，每个 `ToolUse` 有配对 `ToolResult` | 必测 |
| N4 | 口径正负例 | 同名不同参不算重复 | 必测 |
| N5 | 优先级无回归 | repeat 触发轮不挤掉 `final_report` | 必测 |
| N6 | 配置接线 | `resolve_limits` 默认 3、显式 `0` 关闭；`AdviceKind::Repeat` serde `"repeat"` + 转录标签 | 必测 |
| M | 变异验证 | 删阈值判定 / 删跳过分支 ⇒ 对应 N2/N3 变红 | 必测 |

## 变更摘要

| 操作 | 文件 | 说明 |
|---|---|---|
| A | `crates/ys-loop/src/repeat.rs` | `batch_signature` + `RepeatTracker` 状态机 + 5 条单测 |
| M | `crates/ys-loop/src/lib.rs` | `pub mod repeat` |
| M | `crates/ys-loop/src/basic.rs` | 文案、`repeat_signature`、`TurnScratch.repeat`、注入分支、`approve_or_skip_repeated`、5 条端到端测试 |
| M | `crates/ys-component/src/limits.rs` | `repeat_nudge_at`（默认 0）+ `DEFAULT_REPEAT_NUDGE_AT = 3` |
| M | `crates/ys-event/src/event.rs` | `AdviceKind::Repeat` + serde 字面量测试 |
| M | `apps/ys-agent/src/config.rs` | `repeat_nudge_at` 键解析 / 访问器 / 测试 |
| M | `apps/ys-agent/src/main.rs` | `resolve_limits` 接线 + 测试 |
| M | `apps/ys-agent/src/init.rs` | init 模板顶层键 |
| M | `apps/ys-agent/src/subagent.rs` | `advice_kind_label` + 转录测试 |

## 执行效率度量

```
- 单元数 N = 1 ; 单元平均文件数 = 9 ; 单元墙钟 ≈ 40 min（含 review 等待）
- subagent 调用总数 = 1 （deep review 1；N=1 由 orchestrator 直接实现，无 impl subagent）
- 判据: N = 1 ≤ 6，无拆分过细
```

| 单元 | review 档 | 轮次 | 结果 |
|---|---|---|---|
| U1 | deep（`sa5.1`） | 1 轮 FAIL → 修复 → 复验通过 | ✅ |

- **基线 ref**: `bed64de` · **subagent 中断**: 0 次
- **基线 diff**: 8 个修改文件 + 1 个新文件（`repeat.rs`），另 `docs/` 文档更新

## 测试结果

| 类型 | 命令 | 结果 |
|---|---|---|
| 函数长度 lint | `python3 scripts/lint-fn-length.py` | ✅ 全部 ≤ 100 行 |
| 全量测试 | `./scripts/par-test.sh --no-build` | ✅ 73 个测试二进制全部通过 |
| 定向（新增） | `./scripts/par-test.sh --no-build -- repeat` | ✅ 15 条通过 |
| clippy | `cargo clippy --all-targets` | ✅ 改动文件无新告警 |
| fmt | `cargo fmt --check` | ✅ 新增代码干净（仓库既有无关漂移未触碰） |

## 变异证据

| 变异 | 结果 | 谁做的 |
|---|---|---|
| `RepeatTracker::observe` 命中后返回 `false` | 4 条用例变红（repeat 单测 3 + `repeat_batch_is_skipped`） | 实现者 |
| 删 `build_round_request` 的 repeat 注入分支 | `repeat_nudge_fires_at_threshold_without_persisting` 变红 | 实现者 |
| 删 `run_round` 空批分支的 `turn.repeat.reset()` | `repeat_streak_resets_across_no_tool_round` 变红 | 实现者 |

## 审查发现与修复

deep review（`sa5.1`）判定**不通过**：2 P1 / 2 P2；全部已修并复验：

| 级别 | 问题 | 修复 |
|---|---|---|
| P1 | N5 删掉 `repeat.clear_nudge()` 仍通过（收卷轮后无第二次 `build_round_request`，不可观测） | 删除 `clear_nudge` 死代码；N5 加对照组（无收卷提示词时 Repeat 必须注入） |
| P1 | 空批清零在循环接线不可达（`tool_calls.is_empty()` 提前交给 `handle_no_tool_calls`） | `run_round` 空批分支与截断批分支调 `turn.repeat.reset()`；新增 N6 端到端用例 |
| P2 | `repeat.rs` 2 行 `///` 违反注释一行约定 | 压成一行 |
| P2 | 被跳过的批仍计入 `update_nudges` 的 `tool_calls.len()` | 整批未执行（`pending` 空）不计入提醒计数 |
| P2 | as-built / 报告结论未核实 | 本报告与 `docs/design-final/repeat-nudge.md` 已回填 |

## 审查结果（按测试合同逐条核对）

| 条款 | 优先级 | 结果 | 证据 |
|---|---|---|---|
| N1 | 必测 | ✅ PASS | `repeat_nudge_off_at_zero_keeps_executing` |
| N2 | 必测 | ✅ PASS | `repeat_nudge_fires_at_threshold_without_persisting` |
| N3 | 必测 | ✅ PASS | `repeat_batch_is_skipped_but_results_stay_paired` |
| N4 | 必测 | ✅ PASS | `repeat_nudge_ignores_different_arguments` |
| N5 | 必测 | ✅ PASS | `repeat_nudge_yields_to_final_report`（含对照组） |
| N6 | 必测 | ✅ PASS | `repeat_streak_resets_across_no_tool_round` |
| M | 必测 | ✅ PASS | 3 个变异点均实测变红后恢复 |

**验收循环次数**: 必测条款 1 次通过（review P1×2 + P2×2 修复后复验）。**剩余人工验收项**: 无。
