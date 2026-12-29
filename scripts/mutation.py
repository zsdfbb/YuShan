#!/usr/bin/env python3
"""关键逻辑的**变异测试**：注入 bug ⇒ 期望测试变红 ⇒ 还原。

为什么要有它：一批不变量「看代码一眼觉得对」，而全绿的测试套件对它们可能零覆盖
（顺序颠倒、探针缺失、边界副本化、静默丢内容 —— 这些 bug 都不让任何既有用例失败）。
AGENTS.md 约定「关键逻辑要做变异测试」，这个脚本就是那把尺子。八组变异点合在一个
数据表里：形态统一、编号稳定、锚点自检一次跑完全部。

设计要点：
  - **一次跑完全部 mutant**（或只跑指定组 / 编号），跑完给一张汇总表。
  - 每个 mutant 跑**包级**或**过滤器级**测试（模板见 `CMD_*`），能报出「哪些用例抓到了它」。
  - 注入用**精确文本替换**（不是行号/正则），`old` 必须恰好命中一次；锚点失效在跑第一个
    mutant **之前**就报出来 —— 这是脚本随源码漂移的唯一信号。
  - 还原靠**进程内快照**（不用 `git checkout`，允许带未提交改动运行），并**逐字节校验**
    还原结果；一条没还原干净的源码会让后面每个结果都是假的。
  - `finally` 兜底，异常也不留脏工作区。

组（`group`）与编号：每组内从 1 起编号；不给组名时编号是跨组的全局序号（1..78）。

用法：
    python3 scripts/mutation.py                  # 跑全部
    python3 scripts/mutation.py --list           # 只列清单
    python3 scripts/mutation.py cancellation     # 只跑某一组
    python3 scripts/mutation.py wheel 3 7        # 跑某组的第 3、7 条
    python3 scripts/mutation.py --check-anchors  # 只做锚点自检（不编译、不改文件）
选项：
    --force  跳过并发写入预检（默认跑前采样 mtime+md5 两次，间隔 3 s）
"""
from __future__ import annotations

import hashlib
import re
import subprocess
import sys
import time
from dataclasses import dataclass, field
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent

GROUPS = (
    "cancellation",
    "goal",
    "selection",
    "theme",
    "vision",
    "wheel",
    "plugin",
    "cross-provider",
    "plan",
    "sandbox",
    "empty-retry",
    "steer",
    "cwd",
    "wait-pause",
)

# 测试命令模板：`{pkg}` 由 `Mutant.package` 填，其余原样。
CMD_PKG = ("cargo", "test", "-p", "{pkg}", "--", "--test-threads=1")
# vision 用：cargo 默认在第一个失败的测试二进制处收手，会漏掉集成测试的红。
CMD_PKG_NFF = ("cargo", "test", "-p", "{pkg}", "--no-fail-fast", "--", "--test-threads=1")
CMD_TUI_SEL = ("cargo", "test", "-p", "{pkg}", "--lib", "selection::")
CMD_TUI_EV = ("cargo", "test", "-p", "{pkg}", "--lib", "events::")
CMD_TUI_LIB = ("cargo", "test", "-p", "{pkg}", "--lib")
CMD_PLUGIN_CONC = (
    "cargo", "test", "-p", "{pkg}", "--test", "kernel",
    "concurrent_provide_and_plugin_do_not_deadlock",
)


@dataclass
class Mutant:
    """一处注入。

    `edits` 的 `old`/`new` 必须是**精确**文本；`old` 在目标文件里不唯一或不存在时，
    注入直接失败（不算「测试通过」）。
    """

    group: str
    package: str
    name: str
    desc: str
    edits: list[tuple[str, str, str]] = field(default_factory=list)
    cmd: tuple[str, ...] = CMD_PKG
    #: 期望变红的用例名子串；可为元组（命中任一即算）。空表示「只要求整包不绿」。
    expect_red: str | tuple[str, ...] = ""
    #: 期望命中的用例名**末段**（`a::b::c` 取 `c`）——与 `expect_red` 的整名子串匹配不同。
    expect_suffix: str = ""
    #: 本变异的守护**就在类型层**：注入使它编译失败即为被抓住。
    compile_is_catch: bool = False
    #: 类型层守护的靶子：编译错误里必须出现它，否则说明注入错在别处。
    compile_must_mention: str = ""
    #: 跳过原因（依赖未落地时给人看的那句话）。
    note: str = ""
    #: 基线跑不起来（编译不过）时跳过本条而不算失败 —— 依赖的用例可能还没合入。
    skip_if_uncompiled: bool = False

    def expects(self) -> tuple[str, ...]:
        """全部候选匹配子串：`expect_red` 展开成元组，`expect_suffix` 折叠成末段。"""
        exp = self.expect_red
        out = (exp,) if isinstance(exp, str) else tuple(exp)
        if self.expect_suffix:
            out = (*out, self.expect_suffix.rsplit("::", 1)[-1])
        return tuple(e for e in out if e)


# ─────────────────────────────── 目标文件 ───────────────────────────────
ADAPTER_LIB = "adapters/model-openai-compatible/src/lib.rs"
ADAPTER_MEDIA = "adapters/model-openai-compatible/src/media.rs"
ADAPTER_REQUEST = "adapters/model-openai-compatible/src/request.rs"
ADAPTER_COMPAT = "adapters/model-openai-compatible/src/compat.rs"
MODEL_REQUEST = "crates/ys-model/src/request.rs"
LOOP_BASIC = "crates/ys-loop/src/basic.rs"
LOOP_TOKEN = "crates/ys-loop/src/token.rs"
LOOP_BUDGET = "crates/ys-loop/src/turn_budget.rs"
TUI_EVENTS = "crates/ys-tui-coding/src/events.rs"
TUI_APP = "crates/ys-tui-coding/src/app.rs"
TUI_RUN = "crates/ys-tui-coding/src/run.rs"
TUI_SEL = "crates/ys-tui-coding/src/selection.rs"
TUI_TRANSCRIPT = "crates/ys-tui-coding/src/transcript.rs"
APP_LOOP = "apps/ys-agent/src/app_loop.rs"
GOAL = "apps/ys-agent/src/goal.rs"
GOAL_STATE = "apps/ys-agent/src/goal_state.rs"
ADVANCE = "apps/ys-agent/src/turn_advance.rs"
INJECT = "apps/ys-agent/src/todo_inject.rs"
CAPS = "apps/ys-agent/src/capabilities.rs"
PROVIDER = "apps/ys-agent/src/provider.rs"
CONFIG = "apps/ys-agent/src/config.rs"
SUBAGENT = "apps/ys-agent/src/subagent.rs"
PLUGIN_FIBER = "crates/ys-plugin/src/fiber.rs"
SEABOX_CONFIG = "crates/ys-seabox/src/config.rs"
PLUGIN_CONTEXT = "crates/ys-plugin/src/context.rs"
PLUGIN_EFFECT = "crates/ys-plugin/src/effect.rs"
PLUGIN_EVENTS = "crates/ys-plugin/src/events.rs"
PLUGIN_APPROVAL = "crates/ys-tool/src/approval.rs"
TOOLS_BASIC_BASH = "adapters/tools-basic/src/bash.rs"
TOOLS_BASIC_EXEC = "adapters/tools-basic/src/exec.rs"
YS_PROTOCOL_BOUNDARY = "crates/ys-protocol/src/boundary.rs"


# ─────────────────────── cancellation：取消链路（ADR-0046） ───────────────────────
CANCEL: list[Mutant] = [
    Mutant(
        group="cancellation",
        package="ys-model-openai-compat",
        name="适配器发送阶段的 select! 去掉（退化为直接 await）",
        desc="已 abort 的 boundary 仍会把请求发上线 ⇒ 取消请求形同虚设",
        cmd=CMD_PKG,
        expect_red="already_aborted_boundary",
        edits=[
            (
                ADAPTER_LIB,
                """            biased;
            _ = wait_abort(boundary) => SendOutcome::Cancelled,
            result = self.send(url, chat_request, body_cache) => SendOutcome::Sent(result),""",
                """            biased;
            _ = std::future::pending::<()>() => SendOutcome::Cancelled,
            result = self.send(url, chat_request, body_cache) => SendOutcome::Sent(result),""",
            )
        ],
    ),
    Mutant(
        group="cancellation",
        package="ys-model-openai-compat",
        name="适配器流式阶段的中止分支去掉",
        desc="流式读取期间 abort 不再中断 ⇒ 已吐 delta 也拿不回 partial",
        cmd=CMD_PKG,
        expect_red="cancelled_after_delta_carries_partial_text",
        edits=[
            (
                ADAPTER_LIB,
                """            biased;
            _ = wait_abort(boundary) => StreamOutcome::Cancelled,""",
                """            biased;
            _ = std::future::pending::<()>() => StreamOutcome::Cancelled,""",
            )
        ],
    ),
    Mutant(
        group="cancellation",
        package="ys-model-openai-compat",
        name="into_partial 恒返回 None",
        desc="中止时已产出的文本被丢弃 ⇒ 用户付费拿到的内容消失",
        cmd=CMD_PKG,
        expect_red="cancelled_after_delta_carries_partial_text",
        edits=[
            (
                ADAPTER_LIB,
                """    fn into_partial(self) -> Option<Message> {
        let block = text_block(self.text)?;
        Some(Message {
            role: Role::Assistant,
            content: vec![block],
        })
    }""",
                """    fn into_partial(self) -> Option<Message> {
        let _ = self;
        None
    }""",
            )
        ],
    ),
    Mutant(
        group="cancellation",
        package="ys-model-openai-compat",
        name="into_partial 多吐 ToolUse（带出未完成的工具调用）",
        desc="中止在工具参数途中 ⇒ partial 里出现参数残缺的 ToolUse",
        cmd=CMD_PKG,
        expect_red="cancelled_with_partial_tool_call_carries_no_tool_use",
        edits=[
            (
                ADAPTER_LIB,
                """    fn into_partial(self) -> Option<Message> {
        let block = text_block(self.text)?;
        Some(Message {
            role: Role::Assistant,
            content: vec![block],
        })
    }""",
                """    fn into_partial(self) -> Option<Message> {
        let mut content = Vec::new();
        if let Some(block) = text_block(self.text) {
            content.push(block);
        }
        for (_, accumulator) in self.tool_calls {
            if !accumulator.name.is_empty() {
                content.push(accumulator.into_content_block(&|_| {}));
            }
        }
        if content.is_empty() {
            return None;
        }
        Some(Message {
            role: Role::Assistant,
            content,
        })
    }""",
            )
        ],
    ),
    Mutant(
        group="cancellation",
        package="ys-model-openai-compat",
        name="退避退回裸 sleep（退避期间不可取消）",
        desc="重试退避期间按 Esc 无效 ⇒ 用户要等满整个退避窗口",
        cmd=CMD_PKG,
        expect_red="cancellation_during_backoff_returns_promptly",
        edits=[
            (
                ADAPTER_LIB,
                """                    tokio::select! {
                        _ = tokio::time::sleep(delay) => {}
                        _ = wait_abort(boundary) => {
                            return Err(ModelError::Cancelled { partial: None });
                        }
                    }""",
                """                    tokio::time::sleep(delay).await;""",
            )
        ],
    ),
    Mutant(
        group="cancellation",
        package="ys-loop",
        name="ys-loop 的 Cancelled 分流去掉（落回通用 Err）",
        desc="用户主动取消被当成故障 ⇒ 发 RunFailed（红色失败）",
        cmd=CMD_PKG,
        expect_red="model_cancelled_finishes_with_cancelled_and_never_run_failed",
        edits=[
            (
                LOOP_BASIC,
                """                Err(ys_model::ModelError::Cancelled { partial }) => {""",
                """                Err(ys_model::ModelError::Cancelled { partial }) if false => {""",
            )
        ],
    ),
    Mutant(
        group="cancellation",
        package="ys-loop",
        name="「先 append partial 再收场」的顺序颠倒",
        desc="先发 RunFinished、后 append ⇒ 消费端已判定回合结束，partial 无人接收",
        cmd=CMD_PKG,
        expect_red="model_cancelled_appends_partial_before_run_finished",
        edits=[
            (
                LOOP_BASIC,
                """                    let final_message = partial.clone();
                    if let Some(partial) = partial {
                        ctx.session
                            .append(partial)
                            .await
                            .map_err(|_| LoopError::Event(ys_core::EventError::SendFailed))?;
                    }
                    emit(
                        ctx.events,
                        AgentEvent::RunFinished {
                            stop_reason: StopReason::Cancelled,
                            usage: total_usage.clone(),
                            rounds,
                        },
                    )
                    .await
                    .map_err(LoopError::Event)?;""",
                """                    let final_message = partial.clone();
                    emit(
                        ctx.events,
                        AgentEvent::RunFinished {
                            stop_reason: StopReason::Cancelled,
                            usage: total_usage.clone(),
                            rounds,
                        },
                    )
                    .await
                    .map_err(LoopError::Event)?;
                    if let Some(partial) = partial {
                        ctx.session
                            .append(partial)
                            .await
                            .map_err(|_| LoopError::Event(ys_core::EventError::SendFailed))?;
                    }""",
            )
        ],
    ),
    Mutant(
        group="cancellation",
        package="ys-tui-coding",
        name="Esc 的系统行去掉",
        desc="按 Esc 后界面纹丝不动 ⇒ 用户分不清「没生效」与「正在取消」",
        cmd=CMD_PKG,
        expect_red="test_esc_while_turning_appends_system_line",
        edits=[
            (
                TUI_EVENTS,
                """                app.transcript
                    .push(crate::transcript::TranscriptLine::System(
                        "已请求取消，正在停止…".into(),
                    ));""",
                """                // MUTATION: 系统行被去掉""",
            )
        ],
    ),
    Mutant(
        group="cancellation",
        package="ys-tui-coding",
        name="Esc 置 abort_requested（破坏「Esc 非两段式」）",
        desc="按完 Esc 再按 Ctrl-C 会直接退出进程，跳过「先取消」这一步",
        cmd=CMD_PKG,
        expect_red="test_esc_does_not_set_abort_requested",
        edits=[
            (
                TUI_EVENTS,
                """            if app.is_turning || app.command_in_flight {
                request_abort(boundaries);""",
                """            if app.is_turning || app.command_in_flight {
                app.abort_requested = true;
                request_abort(boundaries);""",
            )
        ],
    ),
    Mutant(
        group="cancellation",
        package="ys-loop",
        name="工具之间的 abort 探针去掉",
        desc="一批工具里第一个跑完后，后续工具仍会继续执行",
        cmd=CMD_PKG,
        expect_red="abort_between_tools_stops_the_next_tool",
        edits=[
            (
                LOOP_BASIC,
                """                        if let Some(skip) = skip_reason(ctx.boundary.as_deref()) {
                            outcomes[i] = Some(skip);
                            continue;
                        }""",
            """                        // MUTATION: abort 探针被去掉""",
            )
        ],
    ),
    Mutant(
        group="cancellation",
        package="ys-model",
        name="ModelRequest 重新成为线格式契约（加回 serde 派生）",
        desc="请求体重新可以序列化 ⇒ 既有的「进程内契约 / 线格式在适配器」边界被破坏",
        cmd=CMD_PKG,
        # 类型层守护：`boundary` 是 `Arc<dyn BoundarySource>`（无 Serialize），加回派生
        # 必然编译失败 —— 「不绿」正是守卫生效，所以没有运行期用例可抓。
        expect_red="",
        compile_is_catch=True,
        compile_must_mention="Arc<dyn BoundarySource>: serde::Serialize",
        edits=[
            (
                MODEL_REQUEST,
                """#[derive(Debug, Clone, Default)]
pub struct ModelRequest {""",
                """#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ModelRequest {""",
            )
        ],
    ),
    Mutant(
        group="cancellation",
        package="ys-model",
        name="ModelRequest::clone 产生独立的边界副本",
        desc="clone 后 loop 侧与 model 侧看到不同的 abort 状态 ⇒ 模型侧永远看不到 abort",
        cmd=CMD_PKG,
        expect_red="model_request_clone_keeps_same_boundary_arc",
        edits=[
            (
                MODEL_REQUEST,
                """#[derive(Debug, Clone, Default)]
pub struct ModelRequest {""",
                """#[derive(Debug, Default)]
pub struct ModelRequest {""",
            ),
            (
                MODEL_REQUEST,
                """/// provider 的 finish_reason 归一化后的形态；归一化在适配器完成，ys-loop 不必认识方言。""",
                """impl Clone for ModelRequest {
    fn clone(&self) -> Self {
        Self {
            messages: self.messages.clone(),
            tools: self.tools.clone(),
            system: self.system.clone(),
            max_tokens: self.max_tokens,
            temperature: self.temperature,
            thinking: self.thinking.clone(),
            boundary: self.boundary.as_ref().map(|_| {
                Arc::new(ys_protocol::QueueBoundarySource::new()) as Arc<dyn BoundarySource>
            }),
        }
    }
}

/// provider 的 finish_reason 归一化后的形态；归一化在适配器完成，ys-loop 不必认识方言。""",
            ),
        ],
    ),
]


# ─────────────────────────── goal：`/goal` 推进判据 ───────────────────────────
GOAL_GROUP: list[Mutant] = [
    Mutant(
        group="goal",
        package="ys-agent",
        name="① 判据 4 反转失效：有目标 + 从未写过清单也报 NoPlan",
        desc="用户设了目标、模型还没拆清单 ⇒ 运行时当场 Stop(NoPlan) 收场，"
        "目标被静默忽略（退回成立即放弃）。这条判据是本设计唯一的『目标不会白设』保证。",
        cmd=CMD_PKG,
        expect_red="goal::tests::never_written_plan_pushes_only_with_goal",
        edits=[
            (
                GOAL,
                """        return match goal {
            Some(_) => FollowUp::Push,
            None => FollowUp::Stop(StopCause::NoPlan),
        };""",
                """        // MUTATION: 有目标也报 NoPlan（判据 4 反转失效）
        return FollowUp::Stop(StopCause::NoPlan);""",
            )
        ],
    ),
    Mutant(
        group="goal",
        package="ys-agent",
        name="② 收卷回合计入 200：收卷之前先 consume()",
        desc="收卷回合记账 ⇒ 收尾报账变成「已用 201 回合」，任务级 200 上限被自己突破一次；"
        "此后任何按 `turns()` 算的读数都偏移一格。",
        cmd=CMD_PKG,
        expect_red="app_loop::tests::wrap_up_turn_runs_and_does_not_consume",
        edits=[
            (
                APP_LOOP,
                """                if let Some(g) = goal.as_ref().filter(|_| need_wrap_up) {
                    let wrap = Message {""",
                """                if let Some(g) = goal.as_mut().filter(|_| need_wrap_up) {
                    // MUTATION: 收卷回合也走一次 consume（设计：它不计入 200）
                    g.consume();
                    let wrap = Message {""",
            )
        ],
    ),
    Mutant(
        group="goal",
        package="ys-agent",
        name="③ 无目标也设 200：`advance` 里 `used` 到了上限也判耗尽",
        desc="无目标追问（一期的 HEAD 追问）被加上 200 回合阀 ⇒ 与 D-K 直接冲突；"
        "而它本来靠判据 2/3/4 收场，多这一条只会让人反复遮蔽其中一条。",
        cmd=CMD_PKG,
        expect_red="turn_advance::tests::no_goal_never_final_reports",
        edits=[
            (
                ADVANCE,
                """        FollowUp::Push => match goal {
            Some(g) if g.exhausted() => Advance::FinalReport,
            // 等待后台子 agent：所有高优先闸门已过，追问链暂停直到句柄核销完。
            _ if parked => Advance::Parked,
            _ => Advance::Push,
        },""",
                """        FollowUp::Push => match goal {
            Some(g) if g.exhausted() => Advance::FinalReport,
            // 等待后台子 agent：所有高优先闸门已过，追问链暂停直到句柄核销完。
            _ if parked => Advance::Parked,
            // MUTATION: 无目标也按回合数判上限（D-K 只对有目标生效）
            None if state.used >= crate::goal_state::GOAL_TURN_CAP => Advance::FinalReport,
            _ => Advance::Push,
        },""",
            )
        ],
    ),
    Mutant(
        group="goal",
        package="ys-agent",
        name="④ 目标块含回合序号：`marker_text()` 里带上回合数",
        desc="注入块每回合都变 ⇒ 每回合都是一笔全价尾字节（前缀缓存全破），"
        "而模型知道回合序号也不能改变行为（结局由 harness 判定）。",
        cmd=CMD_PKG,
        expect_red="goal_state::tests::marker_text_is_byte_identical_across_calls",
        edits=[
            (
                GOAL_STATE,
                """             </goal_brief>",
            text = self.text""",
                """             </goal_brief>
             （第 {turns} 回合）",
            text = self.text,
            turns = self.turns""",
            )
        ],
    ),
    Mutant(
        group="goal",
        package="ys-agent",
        name="⑤ `GoalReached` 错报 `AllDone`",
        desc="有目标的达成被报成普通回合收尾 ⇒ UI 无法区分「目标达成」与「清单清空」，"
        "`/goal` 的结果对用户不可见。",
        cmd=CMD_PKG,
        expect_red="goal::tests::no_open_items_reports_goal_reached_or_all_done",
        edits=[
            (
                GOAL,
                """        return FollowUp::Stop(match goal {
            Some(_) => StopCause::GoalReached,
            None => StopCause::AllDone,
        });""",
                """        // MUTATION: 有目标也错报 AllDone
        return FollowUp::Stop(StopCause::AllDone);""",
            )
        ],
    ),
    Mutant(
        group="goal",
        package="ys-agent",
        name="⑥ stall 残留：把 `stall_digest` / `StallTracker` 判据加回 `decide`",
        desc="【等价注入】stall 检测（集合指纹 + 连续 N 回合不变 ⇒ 停机）已随 T21 整体删除，"
        "当前没有可逐字复原的注入点。设计 §8 要验的是『有人把它加回来时测试会不会红』，"
        "故此处注入它**最危险的形态**：`used >= 4` 且清单无 open 项就直接 Stop(NotContinuable)，"
        "即用回合数误杀正常收场（stall 判据当年正是这样绕过判据 3/4 的）。",
        cmd=CMD_PKG,
        expect_red="goal::tests::used_never_changes_the_verdict",
        edits=[
            (
                GOAL,
                """    // 判据 3：`revision > 0` 才区分「刚干完」与「根本没计划」——`apply` 清空后两者快照一样。""",
                """    // MUTATION: stall 残留 —— 用回合数误杀正常收场（等价注入，非逐字复现）
    if used >= 4 && !store.has_open_items() {
        return FollowUp::Stop(StopCause::NotContinuable);
    }

    // 判据 3：`revision > 0` 才区分「刚干完」与「根本没计划」——`apply` 清空后两者快照一样。""",
            )
        ],
    ),
    Mutant(
        group="goal",
        package="ys-agent",
        name="⑦ 提醒不封顶：`plan_remind()` 去掉上限判断",
        desc="同一句「还没写清单」无限重复进上下文 ⇒ 每回合白烧 token 且稀释真正的追问文案；"
        "它不改变判据，只会污染长任务的前缀。",
        cmd=CMD_PKG,
        expect_red="goal_state::tests::plan_remind_caps_at_limit",
        edits=[
            (
                GOAL_STATE,
                """        if self.plan_reminders >= NO_PLAN_REMIND_LIMIT {
            return None;
        }""",
                """        // MUTATION: 提醒不封顶""",
            )
        ],
    ),
    Mutant(
        group="goal",
        package="ys-agent",
        name="⑧ 收卷回合丢目标原文（替换设计 §8 的『收卷回合被削工具』）",
        desc="【等价替换】设计 §8 第 8 条要的是「收卷回合工具被削」。当前结构下**无法注入**："
        "工具表由 `agent` 内部持有，`run_turn_chain` 的参数里没有工具表，追问与收卷两个"
        "调用点传的是同一个 `agent` —— 从调用点改不动工具面（D-N 因此由结构保证，"
        "`request.tools` 直取 registry）。故换成同一 D-N 目的下可执行的变异："
        "收卷输入丢掉目标原文 ⇒ 收卷回合看不到原话，只能凭记忆汇报，正是 D-N 要防的。",
        cmd=CMD_PKG,
        expect_red="goal_state::tests::wrap_up_text_quotes_goal",
        edits=[
            (
                GOAL_STATE,
                """             清单里仍未完成的项要逐项点到，不要含糊带过。",
            text = self.text""",
                """             清单里仍未完成的项要逐项点到，不要含糊带过。",
            text = "",""",
            ),
        ],
    ),
    Mutant(
        group="goal",
        package="ys-agent",
        name="注入：去掉「历史里找不到标记」的自愈分支",
        desc="压缩（含手敲 /compact）吃掉注入块后永不补回 ⇒ 长任务中途失明",
        cmd=CMD_PKG,
        expect_red="todo_inject::tests::lost_marker_reinjects",
        edits=[
            (
                INJECT,
                """    !session.iter().any(contains_marker)""",
                """    false""",
            )
        ],
    ),
    Mutant(
        group="goal",
        package="ys-agent",
        name="注入：去掉 revision 检查",
        desc="清单变了也不重注 ⇒ 模型一直看着旧版本，按已作废的计划干活",
        cmd=CMD_PKG,
        expect_red="todo_inject::tests::revision_change_injects_even_if_marker_present",
        edits=[
            (
                INJECT,
                """    if last_injected_rev != Some(store.revision()) {
        return true;
    }""",
                """    // MUTATION: revision 检查被移除""",
            )
        ],
    ),
    Mutant(
        group="goal",
        package="ys-agent",
        name="注入：空清单也注入",
        desc="没有计划时白注一份空块 ⇒ 每回合多花 token 且暗示「有计划」",
        cmd=CMD_PKG,
        expect_red="todo_inject::tests::empty_plan_never_injects",
        edits=[
            (
                INJECT,
                """    if store.snapshot().is_empty() {
        return false;
    }""",
                """    // MUTATION: 非空检查被移除""",
            )
        ],
    ),
    Mutant(
        group="goal",
        package="ys-agent",
        name="空产出：一次就停链（回到「NoOutput 一律不可续」）",
        desc="模型只输出思考、一次空产出后清单还剩未完成项也不再继续 ⇒ 长任务卡死在真正的交活之前。",
        cmd=CMD_PKG,
        expect_red="goal::tests::empty_output_once_still_pushes",
        edits=[
            (
                GOAL,
                """        StopReason::NoOutput if empty_streak < EMPTY_STREAK_LIMIT => {}""",
                """        // MUTATION: 空产出容忍臂被删掉（一律不可续）""",
            )
        ],
    ),
    Mutant(
        group="goal",
        package="ys-agent",
        name="空产出：连空计数不归零（改成「总共两次空」）",
        desc="中间有正常产出也算进连空 ⇒ 长任务里两次不相干的空产出就把追问链断掉。",
        cmd=CMD_PKG,
        expect_red="turn_advance::tests::normal_turn_resets_empty_streak",
        edits=[(
            ADVANCE,
            """    } else {
        state.empty_streak = 0;
    }""",
            """    } // MUTATION: 连空计数永不归零""",
        )],
    ),
    Mutant(
        group="goal",
        package="ys-agent",
        name="空产出：追问输入不带空产出话术",
        desc="模型以为自己上一回合正常收场了 ⇒ 只给一句「继续推进未完成项」，它会再空一次。",
        cmd=CMD_PKG,
        expect_red="todo_inject::tests::empty_output_prefix_leads_every_branch",
        edits=[(
            INJECT,
            """    if empty_output {
        parts.push(EMPTY_OUTPUT_PREFIX);
    }""",
            """    // MUTATION: 空产出话术被去掉""",
        )],
    ),
]


# ─────────────────────── selection：应用内选区（ADR-0051） ───────────────────────
# 注入 #3 取 `skip = 0`：设计文档里那条 `max(skip, w) - 1 → skip = w - 1` 是**语义等价**的
# （`w <= 1` 时 `max` 不改变值），实测打不红，故换成真正改变行为的写法。
SELECTION: list[Mutant] = [
    Mutant(
        group="selection",
        package="ys-tui-coding",
        name="缓存键漏 inner.width（只比 height）",
        desc="",
        cmd=CMD_TUI_SEL,
        expect_red="inner_geometry_change_forces_rebuild",
        edits=[(TUI_SEL, "&& self.key.inner == key.inner", "&& self.key.inner.height == key.inner.height")],
    ),
    Mutant(
        group="selection",
        package="ys-tui-coding",
        name="shift 方向取反（rotate_left → rotate_right）",
        desc="",
        cmd=CMD_TUI_SEL,
        expect_red="v3_shift_matches_full_rebuild",
        edits=[(TUI_SEL, "            self.order.rotate_left(n);", "            self.order.rotate_right(n);")],
    ),
    Mutant(
        group="selection",
        package="ys-tui-coding",
        name="续格规则失效（skip = 0，完全不跳续格）",
        desc="",
        cmd=CMD_TUI_SEL,
        expect_red="v4_wide_chars_round_trip_without_extra_spaces",
        edits=[
            (
                TUI_SEL,
                "        let cell_width = if grid.is_cont(y, x + 1) { 2 } else { 1 };",
                "        let cell_width = 1u16;",
            )
        ],
    ),
    Mutant(
        group="selection",
        package="ys-tui-coding",
        name="高亮边界不调整宽字符（head_col 直返 x）",
        desc="",
        cmd=CMD_TUI_SEL,
        # `head_col` 同时被 `extract`（按内容裁剪）与 `rects`（高亮边界）使用，任一相关用例红都算。
        expect_red=("rects_widen_wide_char_right_edge", "glyph_grid_matches_whole_window_render"),
        edits=[
            (
                TUI_SEL,
                "        if self.is_cont(y, x) {\n            x.saturating_sub(1)\n        } else {\n            x\n        }",
                "        x",
            )
        ],
    ),
    Mutant(
        group="selection",
        package="ys-tui-coding",
        name="行尾不 trim_end（尾部空格带出）",
        desc="",
        cmd=CMD_TUI_SEL,
        expect_red="read_back_never_leaves_trailing_spaces",
        edits=[(TUI_SEL, "    let trimmed = out.trim_end_matches(' ');", "    let trimmed = out.as_str();")],
    ),
    Mutant(
        group="selection",
        package="ys-tui-coding",
        name="Resize 不清选区",
        desc="",
        cmd=CMD_TUI_EV,
        expect_red=("v9_resize_clears_selection", "v9_resize_clears_input_drag_too"),
        # 锚点覆盖**整个分支体**：只匹配头行会在分支体增长时静默失效。替换体用
        # `let _ = (...)` 而非注释，保证「测试抓不到」不被「编译失败」掩盖。
        edits=[
            (
                TUI_EVENTS,
                "            app.selection.clear();\n" "            app.input_drag = None;\n",
                "            let _ = (&app.selection, app.input_drag);",
            )
        ],
    ),
    Mutant(
        group="selection",
        package="ys-tui-coding",
        name="自动滚动不压回 follow（删掉 drag_tick 第 5 步）",
        desc="",
        cmd=CMD_TUI_SEL,
        expect_red="v8_drag_tick_never_restores_follow",
        edits=[
            (
                TUI_SEL,
                "    app.follow = false;\n" '    debug_assert!(!app.follow, "自动滚动期间必须脱离底部跟随");',
                "    // MUTANT: 压回被删除",
            )
        ],
    ),
    Mutant(
        group="selection",
        package="ys-tui-coding",
        name="高亮把内区相对坐标当绝对坐标（漏平移）",
        desc="",
        cmd=CMD_TUI_SEL,
        expect_red="highlight_translates_relative_rects_by_area_origin",
        edits=[
            (
                TUI_SEL,
                "            let abs = Rect::new(\n"
                "                r.x.saturating_add(area.x),\n"
                "                r.y.saturating_add(area.y),",
                "            let abs = Rect::new(\n" "                r.x,\n" "                r.y,",
            )
        ],
    ),
    Mutant(
        group="selection",
        package="ys-tui-coding",
        name="松手不复制（回到「等右键才拷」）",
        desc="",
        cmd=CMD_TUI_EV,
        expect_red="drag_then_release_copies_text",
        edits=[
            (
                TUI_EVENTS,
                "    app.selection.mark();\n    copy_marked_selection(app);\n",
                "    app.selection.mark();\n",
            )
        ],
    ),
    Mutant(
        group="selection",
        package="ys-tui-coding",
        name="松手清高亮（复制成功与否只能猜）",
        desc="",
        cmd=CMD_TUI_EV,
        expect_red="drag_then_release_copies_text",
        edits=[
            (
                TUI_SEL,
                "        self.phase = Phase::Marked;\n        self.edge = 0;",
                "        self.phase = Phase::Marked;\n        self.clear();\n        self.edge = 0;",
            )
        ],
    ),
    Mutant(
        group="selection",
        package="ys-tui-coding",
        name="左键不清旧选区（旧高亮只能靠 resize 消失）",
        desc="",
        cmd=CMD_TUI_EV,
        expect_red="left_down_outside_inner_clears_finished_selection",
        edits=[
            (
                TUI_EVENTS,
                "fn begin_selection(app: &mut App, m: MouseEvent, width: u16, height: u16) {\n"
                "    app.selection.clear();",
                "fn begin_selection(app: &mut App, m: MouseEvent, width: u16, height: u16) {\n"
                "    // MUTANT: 不清理旧选区",
            )
        ],
    ),
    Mutant(
        group="selection",
        package="ys-tui-coding",
        name="右键补救只认 `Down`（缺该位的终端按了没反应）",
        desc="",
        cmd=CMD_TUI_EV,
        expect_red="right_release_alone_recopies_marked_selection",
        edits=[
            (
                TUI_EVENTS,
                "        MouseEventKind::Down(MouseButton::Right)\n"
                "            | MouseEventKind::Up(MouseButton::Right)\n"
                "            | MouseEventKind::Drag(MouseButton::Right)",
                "        MouseEventKind::Down(MouseButton::Right)",
            )
        ],
    ),
    Mutant(
        group="selection",
        package="ys-tui-coding",
        name="复制不挂状态行提示（高亮不消失 ⇒ 用户无法区分成功与被抢）",
        desc="",
        cmd=CMD_TUI_EV,
        expect_red="drag_then_release_copies_text",
        edits=[
            (
                TUI_EVENTS,
                '            app.note_status(format!("已复制 {chars} 字"));',
                "            // MUTANT: 不挂提示",
            )
        ],
    ),
]


# ───────────────────────── theme：配色主题（TUI theme switch） ─────────────────────────
# 每条自带 `--lib` / `--bins` 与过滤器：`ys-agent` 没有 lib target（单测长在 bin 里）。
# 基线编译不过时跳过而不算失败（依赖的用例可能还没合入）。
THEME: list[Mutant] = [
    Mutant(
        group="theme",
        package="ys-tui-coding",
        name="M1 set_theme 漏作废 markdown 缓存",
        desc="",
        cmd=("cargo", "test", "-p", "{pkg}", "--lib", "test_set_theme_invalidates_both_caches"),
        expect_suffix="app::tests::test_set_theme_invalidates_both_caches",
        skip_if_uncompiled=True,
        edits=[(TUI_APP, "        self.md_cache.borrow_mut().set_theme(kind.palette());\n", "")],
    ),
    Mutant(
        group="theme",
        package="ys-agent",
        name="M2 login 整份重建 AppState 清掉 theme",
        desc="",
        cmd=("cargo", "test", "-p", "{pkg}", "--bins", "test_login_and_logout_preserve_theme"),
        expect_suffix="capabilities::tests::test_login_and_logout_preserve_theme",
        skip_if_uncompiled=True,
        # 不能删 `#[serde(default)]`（`Option<T>` 缺键本就解成 `None`，等价变异，实测仍绿）。
        edits=[
            (
                CAPS,
                """    let mut st = state.load();
    st.last_active_provider = Some(provider_name.to_string());
    st.last_active_model = Some(model_name.clone());
    if let Err(e) = state.save(&st) {""",
                """    if let Err(e) = state.save(&crate::state::AppState {
        last_active_provider: Some(provider_name.to_string()),
        last_active_model: Some(model_name.clone()),
        ..Default::default()
    }) {""",
            )
        ],
    ),
    Mutant(
        group="theme",
        package="ys-tui-coding",
        name="M3 theme_modal_step 的 Esc 改成 Confirm",
        desc="",
        cmd=(
            "cargo",
            "test",
            "-p",
            "{pkg}",
            "--lib",
            "test_theme_modal_escape_restores_opened_with",
        ),
        expect_suffix="run::tests::test_theme_modal_escape_restores_opened_with",
        skip_if_uncompiled=True,
        edits=[
            (
                TUI_RUN,
                "        ThemeKey::Esc => ThemeModalStep::Restore(state.opened_with),",
                "        ThemeKey::Esc => ThemeModalStep::Confirm(state.selected),",
            )
        ],
    ),
]


# ─────────────────── vision：图像输入（vision input）链路 ───────────────────
# 图像链路的失败形态几乎全是静默的（丢图不报错、计成 0 token 不报错），故这里没有
# `compile_is_catch` 条目：`ContentBlock` 是 `#[non_exhaustive]`，消费点本就必须有通配臂。
VISION: list[Mutant] = [
    # K2 的两半
    Mutant(
        group="vision",
        package="ys-model-openai-compat",
        name="K2 上半：`Image` 臂改回 `_ => {}`（不产出 image_parts）",
        desc="advance：图块落进通配臂 ⇒ 线上没有任何 image_url，也不给占位（静默丢图）",
        cmd=CMD_PKG_NFF,
        expect_red="message_count_is_conserved",
        edits=[
            (
                ADAPTER_LIB,
                """                ContentBlock::Image { path, detail } => {
                    // 判定顺序不得调换：门控 → 单图 → 图数 → 累计 → push；每级不满足都写占位（不静默），且占位只进出站临时副本 `image_parts`，`ContentBlock::Image` 保持原样以便下一回合重试。门控只问 `supports_image` 一处，本分支不得自己按 id 再判。""",
                """                ContentBlock::Image { path, detail } if false => {
                    // 判定顺序不得调换：门控 → 单图 → 图数 → 累计 → push；每级不满足都写占位（不静默），且占位只进出站临时副本 `image_parts`，`ContentBlock::Image` 保持原样以便下一回合重试。门控只问 `supports_image` 一处，本分支不得自己按 id 再判。""",
            )
        ],
    ),
    Mutant(
        group="vision",
        package="ys-model-openai-compat",
        name="K2 下半：推送条件去掉 `|| !image_parts.is_empty()`",
        desc="只含 Image 的消息没有文本也没有工具调用 ⇒ 整条消失（`\"messages\":[]`）",
        cmd=CMD_PKG_NFF,
        expect_red="image_only_message_is_not_dropped",
        edits=[
            (
                ADAPTER_LIB,
                """        if !text_content.is_empty() || !tool_calls.is_empty() || !image_parts.is_empty() {""",
                """        if !text_content.is_empty() || !tool_calls.is_empty() {""",
            )
        ],
    ),
    # K3 估算器
    Mutant(
        group="vision",
        package="ys-loop",
        name="K3 上半：`token.rs` 的 `Image` 分支删掉（回到 `_ => 0`）",
        desc="图片被算成 0 token ⇒ 上下文预算看不见图，压缩就永远不会因图触发",
        cmd=CMD_PKG_NFF,
        expect_red="test_estimate_tokens_counts_image_block",
        edits=[
            (
                LOOP_TOKEN,
                """            ContentBlock::Image { .. } => IMAGE_TOKEN_ESTIMATE,\n""",
                "",
            )
        ],
    ),
    Mutant(
        group="vision",
        package="ys-loop",
        name="K3 下半（反向）：`turn_budget.rs` 的 `_ => 0` 改成计入 IMAGE_TOKEN_ESTIMATE",
        desc="图片计入回合预算分子但那部分降不掉 ⇒ 每回合空转重试降级",
        cmd=CMD_PKG_NFF,
        expect_red="plan_elisions_empty_when_overage_is_caused_only_by_images",
        edits=[
            (
                LOOP_BUDGET,
                """            _ => 0,\n""",
                """            ContentBlock::Image { .. } => crate::token::IMAGE_TOKEN_ESTIMATE,\n            _ => 0,\n""",
            )
        ],
    ),
    # A 档静默丢图
    Mutant(
        group="vision",
        package="ys-loop",
        name="A1：`basic.rs` 折叠时不追加 `Image` 块",
        desc="工具产出的图片附件被丢弃 ⇒ 模型永远看不见用户让它看的那张图",
        cmd=CMD_PKG_NFF,
        expect_red="collapse_appends_images_to_the_same_tool_result_message",
        edits=[
            (
                LOOP_BASIC,
                """                for attachment in media {
                    let MediaAttachment::Image { path, detail } = attachment;
                    tool_results_for_message.push(ContentBlock::Image { path, detail });
                }""",
                """                for attachment in media {
                    let MediaAttachment::Image { .. } = attachment;
                }""",
            )
        ],
    ),
    Mutant(
        group="vision",
        package="ys-loop",
        name="A2：`basic.rs` 把图片另起一条消息（而非同一条）",
        desc="消息数与工具调用数不再一一对应 ⇒ 多数 provider 对此敏感",
        cmd=CMD_PKG_NFF,
        expect_red="collapse_appends_images_to_the_same_tool_result_message",
        edits=[
            (
                LOOP_BASIC,
                """                for attachment in media {
                    let MediaAttachment::Image { path, detail } = attachment;
                    tool_results_for_message.push(ContentBlock::Image { path, detail });
                }""",
                """                for attachment in media {
                    let MediaAttachment::Image { path, detail } = attachment;
                    ctx.session
                        .append(Message {
                            role: Role::User,
                            content: vec![ContentBlock::Image { path, detail }],
                        })
                        .await
                        .map_err(|_| LoopError::Event(ys_core::EventError::SendFailed))?;
                }""",
            )
        ],
    ),
    Mutant(
        group="vision",
        package="ys-tui-coding",
        name="A3：`app.rs` 的 `message_text` 的 `Image` 臂改回丢弃",
        desc="用户带图消息在 transcript 里只剩文本（或空行）⇒ 界面看起来图没被接收",
        cmd=CMD_PKG_NFF,
        expect_red="u9_message_text_renders_image_marker_with_and_without_detail",
        edits=[
            (
                TUI_APP,
                """            ContentBlock::Image { path, detail } => parts.push(image_marker(path, *detail)),\n""",
                "",
            )
        ],
    ),
    Mutant(
        group="vision",
        package="ys-tui-coding",
        name="A4：`transcript.rs` 回放 assistant 侧 `Image` 臂改回 `None`",
        desc="`--resume` 后 assistant 行里的图消失 ⇒ 回放与 live 画成不一样的历史",
        cmd=CMD_PKG_NFF,
        expect_red="u4_replay_lines_must_render_image_block",
        edits=[
            (
                TUI_TRANSCRIPT,
                """                        ContentBlock::Image { path, detail } => {
                            Some(crate::app::image_marker(path, *detail))
                        }
""",
                "",
            )
        ],
    ),
    Mutant(
        group="vision",
        package="ys-agent",
        name="A5：`expand_skill_invocation` 改回只建一个 `Text` 块",
        desc="`/demo` + 截图 ⇒ 展开后图片静默消失（无编译错误、无运行期告警）",
        cmd=CMD_PKG_NFF,
        expect_red="skill_expansion_keeps_image_block",
        edits=[
            (
                APP_LOOP,
                """            for block in &mut message.content {
                if let ContentBlock::Text { text } = block {
                    *text = expanded;
                    break;
                }
            }""",
                """            message.content = vec![ContentBlock::Text { text: expanded }];""",
            )
        ],
    ),
    # 适配器 media
    Mutant(
        group="vision",
        package="ys-model-openai-compat",
        name="M1：单图判据改回按原图判（`raw > limit`，两处闸门都改）",
        desc="24 MiB 原图（编码后 32 MiB+22）会被放行 ⇒ 端点 400 或静默截断",
        cmd=CMD_PKG_NFF,
        # 两处都改才对得上「按原图判」：只改后一处时，按 `metadata.len()` 做的预估仍会先拒。
        expect_red="limit_is_judged_on_encoded_bytes_not_raw_bytes",
        edits=[
            (
                ADAPTER_MEDIA,
                """    if expected_wire_len > limit {""",
                """    let _ = expected_wire_len;
    if false {""",
            ),
            (
                ADAPTER_MEDIA,
                """    let prefix_len = "data:".len() + mime.len() + ";base64,".len();
    let mut url = String::with_capacity(prefix_len + base64_len(raw.len()));
    url.push_str("data:");
    url.push_str(mime);
    url.push_str(";base64,");
    STANDARD.encode_string(&raw, &mut url);
    drop(raw);

    // 精确判定以实际编码后的长度为准：文件在 `metadata` 与读盘之间长大时上面的预估不准。
    if url.len() > limit {
        return Err(MediaError::SingleTooLarge {
            bytes: url.len(),
            limit,
        });
    }
""",
                """    if raw.len() > limit {
        return Err(MediaError::SingleTooLarge {
            bytes: wire_len(raw.len(), mime),
            limit,
        });
    }

    let prefix_len = "data:".len() + mime.len() + ";base64,".len();
    let mut url = String::with_capacity(prefix_len + base64_len(raw.len()));
    url.push_str("data:");
    url.push_str(mime);
    url.push_str(";base64,");
    STANDARD.encode_string(&raw, &mut url);
    drop(raw);
""",
            ),
        ],
    ),
    Mutant(
        group="vision",
        package="ys-model-openai-compat",
        name="M2：缓存键去掉 `mtime`",
        desc="同长度改写原图 ⇒ 命中旧条目，送出去的是上一版字节",
        cmd=CMD_PKG_NFF,
        expect_red="mtime_is_part_of_the_cache_key",
        edits=[
            (
                ADAPTER_MEDIA,
                """            path: path.to_owned(),
            mtime,
            len: meta.len(),""",
                """            path: path.to_owned(),
            mtime: (0, 0),
            len: meta.len(),""",
            )
        ],
    ),
    Mutant(
        group="vision",
        package="ys-model-openai-compat",
        name="M3：缓存键去掉 `len`",
        desc="长度变化的改写只靠 mtime 区分 ⇒ mtime 精度不足时命中旧内容",
        cmd=CMD_PKG_NFF,
        expect_red="len_is_part_of_the_cache_key",
        edits=[
            (
                ADAPTER_MEDIA,
                """            path: path.to_owned(),
            mtime,
            len: meta.len(),""",
                """            path: path.to_owned(),
            mtime,
            len: 0,""",
            )
        ],
    ),
    Mutant(
        group="vision",
        package="ys-model-openai-compat",
        name="M4：`Content` 去掉 `#[serde(untagged)]`",
        desc="纯文本序列化成 `{\"Text\":\"hi\"}` 而非 `\"hi\"` ⇒ 所有 provider 的请求形态变了",
        cmd=CMD_PKG_NFF,
        expect_red="pure_text_content_serializes_as_a_json_string",
        edits=[(ADAPTER_REQUEST, "#[serde(untagged)]\n", "")],
    ),
    Mutant(
        group="vision",
        package="ys-model-openai-compat",
        name="M5：`ImageUrl.detail` 去掉 `skip_serializing_if`",
        desc="`detail: None` 时写出 `\"detail\":null` ⇒ 与既有请求逐字节不同，端点可能 400",
        cmd=CMD_PKG_NFF,
        expect_red="image_part_omits_absent_detail",
        edits=[
            (
                ADAPTER_REQUEST,
                """    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,""",
                """    pub detail: Option<String>,""",
            )
        ],
    ),
    # 占位与门控
    Mutant(
        group="vision",
        package="ys-model-openai-compat",
        name="G1：门控 `supports_image` 恒 `true`（fail-open）",
        desc="认不出视觉能力的模型也收到图 ⇒ 400 或静默丢内容（应为 fail-closed）",
        cmd=CMD_PKG_NFF,
        expect_red="image_gate_needs_both_layers",
        edits=[
            (
                ADAPTER_COMPAT,
                """        self.supports_image_input && is_vision_model(model)\n""",
                """        let _ = (self.supports_image_input, is_vision_model(model));
        true\n""",
            )
        ],
    ),
    Mutant(
        group="vision",
        package="ys-model-openai-compat",
        name="G2：「模型不支持」占位改成带路径（每图一条）",
        desc="三张图 ⇒ 三句同样的话 ⇒ 纯烧 token，且模型对此无能为力",
        cmd=CMD_PKG_NFF,
        expect_red="unsupported_placeholder_appears_once_per_batch",
        edits=[
            (
                ADAPTER_LIB,
                """                        if !unsupported_notice_sent {
                            unsupported_notice_sent = true;
                            image_parts.push(ContentPart::Text {
                                text: UNSUPPORTED_IMAGE_PLACEHOLDER.to_string(),
                            });
                        }
                        continue;""",
                """                        unsupported_notice_sent = true;
                        image_parts.push(ContentPart::Text {
                            text: media_error_placeholder(
                                path,
                                &MediaError::UnsupportedFormat {
                                    path: path.clone(),
                                    mime: "image/png".to_string(),
                                },
                            ),
                        });
                        continue;""",
            )
        ],
    ),
    # C9（序列化缓存）
    Mutant(
        group="vision",
        package="ys-model-openai-compat",
        name="C9：删掉剥 `stream_options` 后的 `*body_cache = None;`",
        desc="重发带上仍含该字段的陈旧字节 ⇒ 端点再回 400，回退形同失效",
        cmd=CMD_PKG_NFF,
        expect_red="stream_options_fallback_resends_a_body_without_the_field",
        edits=[(ADAPTER_LIB, """            *body_cache = None;\n""", "")],
    ),
    # 编码后闸门
    Mutant(
        group="vision",
        package="ys-model-openai-compat",
        name="E1：删掉 `:360` 的编码后体积闸门",
        desc="文件在 stat 与读盘之间长大 ⇒ 超限图被当正常图送上线",
        cmd=CMD_PKG_NFF,
        expect_red="truncated_read_is_caught_by_the_encoded_size_gate",
        edits=[
            (
                ADAPTER_MEDIA,
                """    if url.len() > limit {
        return Err(MediaError::SingleTooLarge {
            bytes: url.len(),
            limit,
        });
    }
""",
                "",
            )
        ],
    ),
]


# ─────────────────────── wheel：滚轮接管（ADR-0050 / 0064） ───────────────────────
WHEEL: list[Mutant] = [
    Mutant(
        group="wheel",
        package="ys-tui-coding",
        name="M1 滚轮 ScrollUp 接到输入历史",
        desc="",
        cmd=CMD_TUI_LIB,
        expect_red="test_wheel_scrolls_chat_and_never_input_history",
        edits=[
            (
                TUI_EVENTS,
                "        MouseEventKind::ScrollUp => scroll_wheel_batch(app, width, height, WheelDelta::one(true)),",
                "        MouseEventKind::ScrollUp => {\n"
                "            if let Some(t) = app.history.prev(&app.input.text) {\n"
                "                app.input.clear();\n"
                "                app.input.insert_str(&t);\n"
                "            }\n"
                "        }",
            )
        ],
    ),
    Mutant(
        group="wheel",
        package="ys-tui-coding",
        name="M2 滚轮步长改成一页",
        desc="",
        cmd=CMD_TUI_LIB,
        expect_red="test_wheel_scrolls_chat_and_never_input_history",
        edits=[
            (
                TUI_EVENTS,
                "        MouseEventKind::ScrollUp => scroll_wheel_batch(app, width, height, WheelDelta::one(true)),",
                "        MouseEventKind::ScrollUp => {\n"
                "            scroll(app, width, height, page_rows(app, width, height))\n"
                "        }",
            )
        ],
    ),
    Mutant(
        group="wheel",
        package="ys-tui-coding",
        name="M3 其余鼠标事件也滚动（抢终端拖选）",
        desc="",
        cmd=CMD_TUI_LIB,
        expect_red="test_other_mouse_events_are_ignored",
        # 锚点必须带上 `handle_mouse` 的 `_ => {}` 与其后的文档注释：只取 `_ => {}\n    }\n}`
        # 会命中 3 处，而注入要求文本唯一；不带 `refine_gesture` 头则更不容易被无关改动带偏。
        edits=[
            (
                TUI_EVENTS,
                "        _ => {}\n    }\n}\n\n/// 高亮还在 ⇒ 右键的**任一位**",
                "        _ => scroll_wheel_batch(app, width, height, WheelDelta::one(true)),\n"
                "    }\n}\n\n/// 高亮还在 ⇒ 右键的**任一位**",
            )
        ],
    ),
    Mutant(
        group="wheel",
        package="ys-tui-coding",
        name="M4 删掉 handle_event 的 Mouse 分支",
        desc="",
        cmd=CMD_TUI_LIB,
        expect_red="test_handle_event_routes_mouse_to_scroll",
        edits=[(TUI_EVENTS, "        Event::Mouse(m) => handle_mouse(m, app, width, height),\n", "")],
    ),
    Mutant(
        group="wheel",
        package="ys-tui-coding",
        name="M5 restore_sequence 漏关鼠标捕获",
        desc="",
        cmd=CMD_TUI_LIB,
        expect_red="restore_sequence_contains_terminal_state_restore",
        edits=[
            (
                TUI_RUN,
                "        DisableBracketedPaste,\n        DisableMouseCapture,\n        PopKeyboardEnhancementFlags",
                "        DisableBracketedPaste,\n        PopKeyboardEnhancementFlags",
            )
        ],
    ),
    Mutant(
        group="wheel",
        package="ys-tui-coding",
        name="M6 ScrollDown 方向反了",
        desc="",
        cmd=CMD_TUI_LIB,
        expect_red="test_wheel_scrolls_chat_and_never_input_history",
        edits=[(TUI_EVENTS, "WheelDelta::one(false)", "WheelDelta::one(true)")],
    ),
    Mutant(
        group="wheel",
        package="ys-tui-coding",
        name="M7 每事件退回到 1 视觉行（WHEEL_ROWS 失效）",
        desc="",
        cmd=CMD_TUI_LIB,
        expect_red="test_fold_wheel_accumulates_and_cancels",
        edits=[(TUI_EVENTS, "        self.net().saturating_mul(WHEEL_ROWS)", "        self.net()")],
    ),
    Mutant(
        group="wheel",
        package="ys-tui-coding",
        name="M8 批次只取最后一个（一次滑动只滚一行）",
        desc="",
        cmd=CMD_TUI_LIB,
        expect_red="test_fold_wheel_accumulates_and_cancels",
        edits=[
            (
                TUI_EVENTS,
                "            MouseEventKind::ScrollUp => delta.push(true),",
                "            MouseEventKind::ScrollUp => delta = WheelDelta::one(true),",
            )
        ],
    ),
    Mutant(
        group="wheel",
        package="ys-tui-coding",
        name="M9 净量为零的一批改成滚一格（方向抵消时视窗抖动）",
        desc="",
        cmd=CMD_TUI_LIB,
        expect_red="test_null_wheel_batch_leaves_offset_untouched",
        edits=[
            (
                TUI_EVENTS,
                "    let net = delta.rows();\n    if net == 0 {\n        return;\n    }",
                "    let mut net = delta.rows();\n    if net == 0 {\n        net = WHEEL_ROWS;\n    }",
            )
        ],
    ),
    Mutant(
        group="wheel",
        package="ys-tui-coding",
        name="M10 初始化用 crossterm 的全量鼠标捕获（连带开拖拽/移动上报）",
        desc="",
        cmd=CMD_TUI_LIB,
        expect_red="setup_sequence_enables_drag_and_wheel",
        edits=[
            (
                TUI_RUN,
                "        EnableBracketedPaste,\n        EnableMouseReporting\n    );",
                "        EnableBracketedPaste,\n        crossterm::event::EnableMouseCapture\n    );",
            )
        ],
    ),
    Mutant(
        group="wheel",
        package="ys-tui-coding",
        name="M11 初始化根本不开鼠标模式（滚轮落回输入历史）",
        desc="",
        cmd=CMD_TUI_LIB,
        expect_red="setup_sequence_enables_drag_and_wheel",
        edits=[
            (
                TUI_RUN,
                "        EnableBracketedPaste,\n        EnableMouseReporting\n    );",
                "        EnableBracketedPaste\n    );",
            )
        ],
    ),
]



# ─────────────────────── cross-provider：具名模型的跨 provider 归属解析 ───────────────────────

CROSS_PROVIDER: list[Mutant] = [
    Mutant(
        group="cross-provider",
        package="ys-agent",
        name="未登录 provider 限定名静默回退 None（不报错）",
        desc="`minimax/MiniMax-M3` 未登录时静默当成裸名/当前 provider ⇒ 派发到错端点而非 fail-closed",
        cmd=("cargo", "test", "-p", "{pkg}", "resolve_model_owner", "--", "--test-threads=1"),
        expect_red="test_resolve_model_owner_qualified_requires_login",
        edits=[
            (
                PROVIDER,
                """            return Err(format!(
                "provider `{provider}` 未登录（没有凭证）—— 先用 /login 登录，或换一家已登录的 provider"
            ));""",
                """            return Ok(None);""",
            )
        ],
    ),
    Mutant(
        group="cross-provider",
        package="ys-agent",
        name="同名跨 provider 歧义时随手取第一家（不报错）",
        desc="裸名在两家已登录 provider 目录里重名 ⇒ 静默挑一家会把请求发到错端点",
        cmd=("cargo", "test", "-p", "{pkg}", "resolve_model_owner", "--", "--test-threads=1"),
        expect_red="test_resolve_model_owner_qualified_and_catalog",
        edits=[
            (
                PROVIDER,
                """        match hits.len() {
            0 => Ok(None),
            1 => Ok(Some((hits.remove(0), spec.to_string()))),
            _ => Err(format!(
                "模型名 `{spec}` 同时出现在已登录 provider 的目录里：{} —— 用 `provider/model` 限定名指明归属",
                hits.join(" / ")
            )),
        }""",
                """        match hits.len() {
            0 => Ok(None),
            _ => Ok(Some((hits.remove(0), spec.to_string()))),
        }""",
            )
        ],
    ),
    Mutant(
        group="cross-provider",
        package="ys-agent",
        name="归属 provider 的窗口不去隔离（读全部目录的第一个同名 id）",
        desc="同名 id 跨 provider 时窗口借用另一家的值 ⇒ 按错窗口决定压缩点",
        cmd=("cargo", "test", "-p", "{pkg}", "catalog_context_window_in", "--", "--test-threads=1"),
        expect_red="test_catalog_context_window_in_is_scoped_to_owner",
        edits=[
            (
                PROVIDER,
                """        self.model_cache
            .get(cache_key(&base))
            .and_then(|models| models.iter().find(|m| m.id == model))
            .and_then(|m| m.context_window)""",
                """        let _ = base;
        self.catalog_context_window(model)""",
            )
        ],
    ),
    Mutant(
        group="cross-provider",
        package="ys-agent",
        name="具名模型缓存的键丢掉归属 provider",
        desc="同名 id 跨 provider 共用缓存实例 ⇒ 第二次派发静默用错的端点",
        cmd=("cargo", "test", "-p", "{pkg}", "cross_provider_dispatch", "--", "--test-threads=1"),
        expect_red="cross_provider_dispatch_resolves_owner_and_caches_per_provider",
        edits=[
            (
                SUBAGENT,
                """                let key = (
                    owner.clone(),
                    bare.clone(),""",
                """                let key = (
                    None,
                    bare.clone(),""",
            )
        ],
    ),
    Mutant(
        group="cross-provider",
        package="ys-agent",
        name="跨 provider 派发用当前 provider 的端点构造模型",
        desc="限定名派发的子 agent 仍发到当前 provider 的 base/key（跨 provider 归属失效）",
        cmd=("cargo", "test", "-p", "{pkg}", "cross_provider_dispatch", "--", "--test-threads=1"),
        expect_red="cross_provider_dispatch_resolves_owner_and_caches_per_provider",
        edits=[
            (
                CONFIG,
                """        let endpoint = self.endpoint_for(owner)?;
        let factory = self.model_factory_for.as_ref().ok_or_else(|| {""",
                """        let _ = owner;
        let endpoint = self.endpoint_for(None)?;
        let factory = self.model_factory_for.as_ref().ok_or_else(|| {""",
            )
        ],
    ),
]

# ─────────────────────── plugin：插件内核 M1 不变量（M1–M9） ───────────────────────

PLUGIN: list[Mutant] = [
    Mutant(
        group="plugin",
        package="ys-plugin",
        name="M1 副作用清理不逆序（正序 drain）",
        desc="design.md §4 M1：卸载时清理序必须严格逆注册序",
        expect_red="effects_run_in_reverse_order",
        edits=[
            (PLUGIN_FIBER,
             "        for (_label, slot) in drained.into_iter().rev() {",
             "        for (_label, slot) in drained.into_iter() {")
        ],
    ),
    Mutant(
        group="plugin",
        package="ys-plugin",
        name="M1 清理去掉 catch_unwind（一个清理 panic 吞掉其余）",
        desc="design.md §4 M1：单个清理 panic 不阻断其余",
        expect_red="effects_run_in_reverse_order",
        edits=[
            (PLUGIN_EFFECT,
             "    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(cleanup));",
             "    cleanup();")
        ],
    ),
    Mutant(
        group="plugin",
        package="ys-plugin",
        name="M2 provide 不唤醒下游（先挂消费者后挂提供者不激活）",
        desc="design.md §4 M2：依赖唤醒连锁到不动点",
        expect_red=("chain_a_b_c_wakes_to_fixpoint", "disposing_provider_unloads_consumer"),
        edits=[
            (PLUGIN_CONTEXT,
             "        app.wake_all();\n        Ok(disposer)",
             "        Ok(disposer)")
        ],
    ),
    Mutant(
        group="plugin",
        package="ys-plugin",
        name="M3 一次性槽改成只读不消费（清理可执行两次）",
        desc="design.md §4 M3：Disposer 双次 dispose 是 no-op",
        expect_red="disposer_and_fiber_dispose_are_idempotent",
        edits=[
            (PLUGIN_EFFECT,
             "        lock!(self.slot).take()",
             "        lock!(self.slot).clone()")
        ],
        note="槽类型是 Option<Box<dyn FnOnce>>，clone 编译不过 ⇒ 由类型层抓住",
        compile_is_catch=True,
        compile_must_mention="Clone",
    ),
    Mutant(
        group="plugin",
        package="ys-plugin",
        name="M4 dispose 清理后不唤醒下游（依赖失效不触发下游卸载）",
        desc="design.md §4 M4：卸载即依赖失效",
        expect_red="disposing_provider_unloads_consumer",
        edits=[
            (PLUGIN_CONTEXT,
             "            app_for_cleanup.wake_all();",
             "            let _ = &app_for_cleanup;")
        ],
    ),
    Mutant(
        group="plugin",
        package="ys-plugin",
        name="M5 waterfall 短路语义破坏（不调 next 时框架仍跑下游）",
        desc="design.md §4 M5：不调 next 即短路",
        expect_red="waterfall_short_circuit",
        edits=[
            (PLUGIN_EVENTS,
             "        let next = Self {\n            ctx: self.ctx.clone(),\n            cursor: self.cursor.next(),\n        };\n        listener(self.ctx, value, next).await",
             "        let next = Self {\n            ctx: self.ctx.clone(),\n            cursor: self.cursor.next(),\n        };\n        let out = listener(self.ctx.clone(), value, next).await?;\n        Box::pin(Self { ctx: self.ctx.clone(), cursor: self.cursor.next() }.call(out)).await")
        ],
    ),
    Mutant(
        group="plugin",
        package="ys-plugin",
        name="M6 apply 失败路径跳过 drain（服务残留）",
        desc="design.md §4 M6：apply 失败不残留",
        expect_red="failed_apply_leaves_no_service",
        edits=[
            (PLUGIN_FIBER,
             "                            self.set_state(FiberState::Unloading);\n                            self.teardown_effects();\n                            self.set_state(FiberState::Failed);",
             "                            self.set_state(FiberState::Failed);")
        ],
    ),
    Mutant(
        group="plugin",
        package="ys-plugin",
        name="M7 事件注册不校验契约（同名换类型/模式被放行）",
        desc="design.md §4 M7：事件契约绑定",
        expect_red="event_contract_binds_mode_and_payload_by_name",
        edits=[
            (PLUGIN_EVENTS,
             "                if record.contract != contract {\n                    return Err(contract_mismatch(name, record.contract, contract));\n                }\n                record.hooks.push((id, listener));",
             "                let _ = contract;\n                record.hooks.push((id, listener));")
        ],
    ),
    Mutant(
        group="plugin",
        package="ys-plugin",
        name="M8 shutdown 跳过根 fiber（根上注册物残留）",
        desc="design.md §4 M8：shutdown 撤销完整性（含根 fiber）",
        expect_red="shutdown_revokes_everything",
        edits=[
            (PLUGIN_CONTEXT,
             "        self.root_fiber.begin_dispose();",
             "        let _ = &self.root_fiber;")
        ],
    ),
    Mutant(
        group="plugin",
        package="ys-plugin",
        name="M9 provide 在持 services 锁时唤醒（锁序反转）",
        desc="design.md §4 M9：provide 释放 services 锁后才唤醒",
        cmd=CMD_PLUGIN_CONC,
        expect_red="concurrent_provide_and_plugin_do_not_deadlock",
        edits=[
            (PLUGIN_CONTEXT,
             "        app.wake_all();\n        Ok(disposer)",
             "        {\n            let _held = lock!(app.services);\n            let _ = &_held;\n            app.wake_all();\n        }\n        Ok(disposer)")
        ],
    ),
    Mutant(
        group="plugin",
        package="ys-loop",
        name="并行段忽略注入的 summarizer（回落模型摘要器）",
        desc="M1.5 可达性：并行调用点只钉一处的话，单点改坏不会变红",
        cmd=CMD_PKG,
        expect_red="injected_summarizer_wins_on_parallel_path",
        edits=[
            (LOOP_BASIC,
             "            let fallback = ModelSummarizer { model: ctx.model };\n            let summarizer: &dyn ys_tool::Summarizer = ctx.summarizer.unwrap_or(&fallback);\n            // 用 `buffer_unordered` 而非 `spawn`",
             "            let fallback = ModelSummarizer { model: ctx.model };\n            let summarizer: &dyn ys_tool::Summarizer = &fallback;\n            // 用 `buffer_unordered` 而非 `spawn`")
        ],
    ),
    Mutant(
        group="plugin",
        package="ys-tool",
        name="ApprovalChain 首个 Denied 后不短路（继续问后续 handler）",
        desc="M1.5 组合器：一票否决即停问，不得继续弹审批框",
        cmd=CMD_PKG,
        expect_red="approval_chain_first_denied_vetoes",
        edits=[
            (PLUGIN_APPROVAL,
             "            if let ApprovalDecision::Denied { reason } =\n                handler.request_approval(tool_name, input).await\n            {\n                return ApprovalDecision::Denied { reason };\n            }",
             "            if let ApprovalDecision::Denied { reason } =\n                handler.request_approval(tool_name, input).await\n            {\n                let _ = reason;\n            }")
        ],
    ),
    Mutant(
        group="plugin",
        package="ys-tool",
        name="ToolSink 撤销失效（dispose 变 no-op）",
        desc="M2 贡献槽：卸载插件后它的工具必须从表里消失",
        cmd=CMD_PKG,
        expect_red="dispose_is_targeted_and_idempotent",
        edits=[(
            "crates/ys-tool/src/contribution.rs",
            "        entries.retain(|(entry, _)| *entry != id);",
            "        let _ = id;",
        )],
    ),
    Mutant(
        group="plugin",
        package="ys-tool",
        name="ToolSink 折表不按 order 排序",
        desc="M2 贡献槽：顺序必须是编译期 order 常量，不由贡献插入序决定",
        cmd=CMD_PKG,
        expect_red="drain_sorted_orders_by_order",
        edits=[(
            "crates/ys-tool/src/contribution.rs",
            "        plugins.sort_by_key(|p| p.order);",
            "        // mutated: no sort",
        )],
    ),
    Mutant(
        group="plugin",
        package="ys-agent",
        name="web 插件不贡献工具（apply 空转）",
        desc="M2 adapter：插件未 contribute ⇒ 折出的表少两条、卸载用例也红",
        cmd=CMD_PKG,
        expect_red="plugin_fold_matches_sync_producers",
        edits=[(
            "adapters/tools-web/src/plugin.rs",
            "            for plugin in web_tool_plugins(&config) {",
            "            for plugin in Vec::<ToolPlugin>::new() {",
        )],
    ),
    Mutant(
        group="plugin",
        package="ys-agent",
        name="build_agent_with_loop 忽略 agent-loop 工厂",
        desc="M2 agent-loop 服务：工厂被丢掉 ⇒ builder 仍回落 BasicLoop，行为静默退步",
        cmd=CMD_PKG,
        expect_red="build_agent_with_loop_uses_the_factory",
        edits=[(
            "apps/ys-agent/src/main.rs",
            "    if let Some(factory) = loop_factory {\n        builder = builder.agent_loop(BoxedLoop(factory.build()));\n    }",
            "    let _ = loop_factory;",
        )],
    ),
    Mutant(
        group="plugin",
        package="ys-agent",
        name="tools-basic 插件不贡献基础工具",
        desc="M2.5：basic 插件 apply 空转 ⇒ 折表少 9 条基础工具",
        cmd=CMD_PKG,
        expect_red="plugin_fold_matches_sync_producers",
        edits=[(
            "adapters/tools-basic/src/plugin.rs",
            "            for plugin in plugins {",
            "            for plugin in Vec::<ToolPlugin>::new() {",
        )],
    ),
    Mutant(
        group="plugin",
        package="ys-agent",
        name="split 把追加前段错归基础表",
        desc="M2.5：追加顺序是契约，bash_bg / subagent_* 进子表会破坏前缀与追加段断言",
        cmd=CMD_PKG,
        expect_red="plugin_folded_build_role_is_byte_equal_to_sync_path",
        edits=[(
            "apps/ys-agent/src/plugin_assembly.rs",
            "        .partition(|p| APPENDED_ORDER.contains(&p.order));",
            "        .partition(|p| p.order >= ys_tools_todo::ORDER);",
        )],
    ),
    Mutant(
        group="plugin",
        package="ys-agent",
        name="subagent 插件少贡献一条工具",
        desc="M2.5：三条派发工具同源声明，少一条 ⇒ 父表追加段与同步路径断言红",
        cmd=CMD_PKG,
        expect_red="subagent_tool_plugins",
        edits=[(
            "apps/ys-agent/src/subagent_plugin.rs",
            "        ToolPlugin::new(ORDER_SUBAGENT_SEND, vec![Box::new(SubagentSendTool::new())]),",
            "        // mutated: omit subagent_send",
        )],
    ),
]


# ─────────────────────── plan：`/plan [<任务>]` 一族 ───────────────────────
PLAN_GROUP: list[Mutant] = [
    Mutant(
        group="plan",
        package="ys-agent",
        name="① 切失败也派活：`plan_task_to_dispatch` 不看 `switched_ok`",
        desc="切到 `plan` 失败（未知名 / 装配失败）仍把任务发出去 —— 任务会以当前（通常是 `general` 可写）角色跑，正好与敲 `/plan` 的意图相反。",
        cmd=CMD_PKG,
        expect_red="plan_task_is_dropped_when_switch_failed",
        edits=[(
            APP_LOOP,
            "fn plan_task_to_dispatch(task: Option<Message>, switched_ok: bool) -> Option<Message> {\n    task.filter(|_| switched_ok)\n}",
            "fn plan_task_to_dispatch(task: Option<Message>, switched_ok: bool) -> Option<Message> {\n    // MUTATION: 切失败也照样派\n    let _ = switched_ok;\n    task\n}",
        )],
    ),
    Mutant(
        group="plan",
        package="ys-tui-coding",
        name="② `/plan` 被折成两条请求（SetAgent + Prompt）",
        desc="TUI 把切换与派活拆成两条 `Request` ⇒ app 侧按「先 SetAgent 后 Prompt」跑，切失败就无从拦下任务（这正是单条 `Plan` 变体要防的）。",
        cmd=CMD_TUI_LIB,
        expect_red="plan_with_task_sends_one_request_and_does_not_light_working",
        edits=[(
            "crates/ys-tui-coding/src/commands.rs",
            "fn parse_plan(task: &str) -> Action {\n    Action::Request(Request::Plan {\n        task: if task.is_empty() {\n            None\n        } else {\n            Some(prompt_message(task))\n        },\n    })\n}",
            "fn parse_plan(task: &str) -> Action {\n    // MUTATION: 有任务时改发普通 Prompt（丢掉切换那条）\n    Action::Request(if task.is_empty() {\n        Request::SetAgent {\n            name: Some(\"plan\".into()),\n        }\n    } else {\n        Request::Prompt(prompt_message(task))\n    })\n}",
        )],
    ),
    Mutant(
        group="plan",
        package="ys-tui-coding",
        name="③ `/plan` 当场点亮 Working（切失败就卡死）",
        desc="本地把 `is_turning` 置真 ⇒ 切换失败时永远等不到终局事件，界面卡在 Working，Esc 也回不来。",
        cmd=CMD_TUI_LIB,
        expect_red="plan_with_task_sends_one_request_and_does_not_light_working",
        edits=[(
            "crates/ys-tui-coding/src/events.rs",
            "    if let Some(msg) = task {\n        app.note_queued_task(message_text(msg));\n    }",
            "    if let Some(msg) = task {\n        // MUTATION: 当成普通提交，当场进 turn 态\n        app.begin_local_turn(message_text(msg));\n    }",
        )],
    ),
    Mutant(
        group="plan",
        package="ys-tui-coding",
        name="④ `/plan <任务>` 的任务原文被折叠空白",
        desc="从 `split_whitespace` 重拼任务文本 ⇒ 用户敲的缩进 / 换行被折成单空格（同 `/goal` 的坑）。",
        cmd=CMD_TUI_LIB,
        expect_red="parse_plan_switches_and_optional_task",
        edits=[(
            "crates/ys-tui-coding/src/commands.rs",
            "        \"plan\" => parse_plan(text[1 + name.len()..].trim()),",
            "        \"plan\" => parse_plan(&arg()),",
        )],
    ),
]


# ─────────────────── sandbox：`rw` 预设的 `Refer` 一族 ───────────────────
SANDBOX_GROUP: list[Mutant] = [
    Mutant(
        group="sandbox",
        package="ys-tools-basic",
        name="① `rw` 丢失 `Refer`：跨目录 rename/link 返回 EXDEV",
        desc="`Refer` 只在 `all` 里 ⇒ `rw` 档下跨目录树的 rename/link 被内核拒（EXDEV，实际并未跨设备）；"
        "`cargo build` 这类「写临时目录 → rename 到位」的工具当场挂。",
        cmd=("cargo", "test", "-p", "{pkg}", "--features", "sandbox", "--lib", "sandbox_allows_cross_directory_link"),
        expect_red="sandbox_allows_cross_directory_link",
        edits=[(
            SEABOX_CONFIG,
            "            LandlockPerm::Truncate,\n            // 缺它会拒绝跨目录树的 rename/link（内核报 EXDEV）：`cargo` 写归档、git 换 index 都靠它。\n            LandlockPerm::Refer,\n",
            "            LandlockPerm::Truncate,\n            // MUTATION: Refer 掉回 all 独有\n",
        )],
    ),
    Mutant(
        group="sandbox",
        package="ys-agent",
        name="② `rw` 丢失 `Refer`：app 父表 bash 也不能跨目录 link",
        desc="同一个缺陷的 app 侧观察面：父表 `bash` 是生产执行路径，缺 `Refer` 就写不了归档。",
        cmd=("cargo", "test", "-p", "{pkg}", "--bin", "ys-agent", "--features", "sandbox", "parent_bash_can_link_across_dirs_under_sandbox"),
        expect_red="parent_bash_can_link_across_dirs_under_sandbox",
        edits=[(
            SEABOX_CONFIG,
            "            LandlockPerm::Truncate,\n            // 缺它会拒绝跨目录树的 rename/link（内核报 EXDEV）：`cargo` 写归档、git 换 index 都靠它。\n            LandlockPerm::Refer,\n",
            "            LandlockPerm::Truncate,\n            // MUTATION: Refer 掉回 all 独有\n",
        )],
    ),
]

# ─────────────────────── steer：插话打断工具（ADR-0091） ───────────────────────
STEER_GROUP: list[Mutant] = [
    Mutant(
        group="steer",
        package="ys-protocol",
        name="探针扫队列时也认 Deferred/Compact",
        desc="后台结果到达也不该杀掉正在跑的工具；探针只认 Steer",
        cmd=CMD_PKG,
        expect_red="test_has_pending_steer_ignores_other_variants",
        edits=[(
            YS_PROTOCOL_BOUNDARY,
            "fn is_steer(b: &Boundary) -> bool {\n    matches!(b, Boundary::Steer(_))\n}",
            "fn is_steer(b: &Boundary) -> bool {\n    !matches!(b, Boundary::Abort)\n}",
        )],
    ),
    Mutant(
        group="steer",
        package="ys-protocol",
        name="探针顺带消费队首",
        desc="探针绝不能取走队列内容（插话的唯一消费点是轮边界）",
        cmd=CMD_PKG,
        expect_red="test_has_pending_steer_is_non_destructive",
        edits=[(
            YS_PROTOCOL_BOUNDARY,
            "    pub fn has_pending_steer(&self) -> bool {\n        self.lock().queue.iter().any(is_steer)\n    }",
            "    pub fn has_pending_steer(&self) -> bool {\n        let mut inner = self.lock();\n        let hit = inner.queue.iter().any(is_steer);\n        if hit {\n            inner.queue.pop_front();\n        }\n        hit\n    }",
        )],
    ),
    Mutant(
        group="steer",
        package="ys-tools-basic",
        name="exec 主循环命中探针后仍返回 Eof",
        desc="探针必须杀子进程；返回 Eof 就是「插话不打断工具」的旧行为",
        cmd=CMD_PKG,
        expect_red="test_run_bounded_steer_mid_run_stops_it",
        edits=[(
            TOOLS_BASIC_EXEC,
            "        if boundary.is_some_and(|b| b.has_pending_steer()) {\n            return Ok(Stop::Steered);\n        }",
            "        if boundary.is_some_and(|b| b.has_pending_steer()) {\n            return Ok(Stop::Eof);\n        }",
        )],
    ),
    Mutant(
        group="steer",
        package="ys-tools-basic",
        name="Steered 结果置 is_error: true",
        desc="插话打断不是失败，模型不该把它当错误重试",
        cmd=CMD_PKG,
        expect_red="test_bash_steer_mid_command_stops_it",
        edits=[(
            TOOLS_BASIC_BASH,
            "    render_result(\n        stdout,\n        stderr,\n        None,\n        Some(&combined),\n        Some(&full),\n        spill_root,\n        capped,\n    )\n}",
            "    let mut r = render_result(\n        stdout,\n        stderr,\n        None,\n        Some(&combined),\n        Some(&full),\n        spill_root,\n        capped,\n    );\n    r.is_error = true;\n    r\n}",
        )],
    ),
    Mutant(
        group="steer",
        package="ys-loop",
        name="skip_reason 漏掉 steer 分支（只认 abort）",
        desc="同批剩余调用会照常执行，插话仍等整批跑完",
        cmd=CMD_PKG,
        expect_red="steer_skips_remaining_serial_calls_in_batch",
        edits=[(
            LOOP_BASIC,
            "    if boundary.has_pending_steer() {\n        return Some(CoreToolResult::text(\"工具未执行：已被用户插话打断\", false));\n    }",
            "    // MUTATION: steer 跳过判据被去掉",
        )],
    ),
]


# ─────────────────────── empty-retry：空响应重试判据 ───────────────────────
EMPTY_RETRY: list[Mutant] = [
    Mutant(
        group="empty-retry",
        package="ys-loop",
        name="空产出催促轮不关思考",
        desc="同一份请求重发，把输出预算全花在思考上的推理模型会再空一次 ⇒ 只能靠多跑一整个回合来拉回来。",
        cmd=CMD_PKG,
        expect_red="empty_retry_round_disables_thinking",
        edits=[
            (
                LOOP_BASIC,
                """                    || empty_retry_thinking_off)""",
                """                    || false)""",
            )
        ],
    ),
    Mutant(
        group="empty-retry",
        package="ys-loop",
        name="空响应重试的 finish_reason 闸改回 `== Stop`",
        desc="provider 省略或给了未识别的 finish_reason（归一化为 Other）⇒ 催一次被跳过，回合直接收 NoOutput，TUI 停在那里等用户。",
        cmd=CMD_PKG,
        expect_red="empty_response_with_unknown_finish_reason_still_retries",
        edits=[
            (
                LOOP_BASIC,
                """                && *finish_reason != FinishReason::ContentFilter\n""",
                """                && *finish_reason == FinishReason::Stop\n""",
            )
        ],
    ),
    Mutant(
        group="empty-retry",
        package="ys-loop",
        name="把 `ContentFilter` 也当成该催的空回复",
        desc="内容策略过滤了回复，重发仍会被过滤 ⇒ 白烧一次模型调用。",
        cmd=CMD_PKG,
        expect_red="content_filtered_empty_response_does_not_retry",
        edits=[
            (
                LOOP_BASIC,
                """                && *finish_reason != FinishReason::ContentFilter\n""",
                """                && true\n""",
            )
        ],
    ),
]


# ─────────────────── cwd：`/cd` 切工作区（会话内切目录） ───────────────────
CWD_GROUP: list[Mutant] = [
    Mutant(
        group="cwd",
        package="ys-agent",
        name="① `/cd` 去掉 `is_dir` 校验（把文件当目录）",
        desc="`canonicalize` 对普通文件也会成功 ⇒ 不查 `is_dir` 就把工作区切到一个文件上，此后一切工具路径都落在文件下。",
        cmd=CMD_PKG,
        expect_red="cd_invalid_target_keeps_state_untouched",
        edits=[(
            APP_LOOP,
            """    if !target.is_dir() {
        return Err(format!(
            "不是目录：{}，保持当前工作区不变",
            target.display()
        ));
    }
""",
            """    // MUTATION: 不查 is_dir
""",
        )],
    ),
    Mutant(
        group="cwd",
        package="ys-agent",
        name="② `/cd` 不记句柄（退出行 / meta.workspace 指旧目录）",
        desc="句柄是退出行与回合末 `SessionMeta.workspace` 的唯一来源 ⇒ 不记的话 `/resume` 会回到旧目录，且三处都不报错。",
        cmd=CMD_PKG,
        expect_red="cd_switches_workspace_consistently",
        edits=[(
            APP_LOOP,
            "        self.worktree.record(binding);\n",
            "        // MUTATION: 不记句柄\n        let _ = binding;\n",
        )],
    ),
    Mutant(
        group="cwd",
        package="ys-agent",
        name="③ `/cd` 不钉旧 `meta.cwd`（会话归属目录漂移）",
        desc="`SessionMeta.cwd` 是启动归属目录（只在空槽写一次）；不先钉旧值的话，`/cd` 后的首个回合末会把它写成新目录。",
        cmd=CMD_PKG,
        expect_red="cd_does_not_overwrite_startup_cwd_in_meta",
        edits=[(
            APP_LOOP,
            "        let pin = pin_cwd.then(|| old_cwd.clone());",
            "        let pin: Option<PathBuf> = None;\n        let _ = &pin_cwd;\n        let _ = &old_cwd;",
        )],
    ),
    Mutant(
        group="cwd",
        package="ys-agent",
        name="④ `/cd` 回共享工作区不清 `meta.workspace`（下次 `/resume` 回旧目录）",
        desc="句柄回 `None` 了，但 `meta.workspace` 仍指着旧目录 ⇒ `/resume` 这个会话时会恢复旧工作区。",
        cmd=CMD_PKG,
        expect_red="cd_back_to_default_clears_binding",
        edits=[(
            APP_LOOP,
            "                    if to_shared {\n                        meta.workspace = None;\n                    }\n",
            "                    // MUTATION: 回共享时不清 meta.workspace\n",
        )],
    ),
]


# ─────────────────── wait-pause：`subagent_await` 声明式等待（ADR-0094） ───────────────────
WAIT_PAUSE_GROUP: list[Mutant] = [
    Mutant(
        group="wait-pause",
        package="ys-agent",
        name="① `subagent_await` 用空会话 id 置位（park 永不被核销）",
        desc="与 `deliver` / `is_parked` 的真实会话 id 不同源 ⇒ 等待集合成孤儿，追问链永不恢复。",
        cmd=CMD_PKG,
        expect_red="subagent_await_tool_parks_in_runner_session_and_ends_turn",
        edits=[(
            SUBAGENT,
            "        let waited = self.results.park(&runner.session_id(), live);",
            '        let waited = self.results.park("", live);',
        )],
    ),
    Mutant(
        group="wait-pause",
        package="ys-agent",
        name="② `subagent_await` 不请求结束回合",
        desc="工具结果不带 `end_turn` ⇒ 模型在 await 之后继续调工具/输出，暂停形同虚设。",
        cmd=CMD_PKG,
        expect_red=(
            "subagent_await_tool_parks_in_runner_session_and_ends_turn",
            "await_ends_turn_and_parks_follow_up_until_all_handles_return",
        ),
        edits=[(
            SUBAGENT,
            "        .with_end_turn())",
            "        )",
        )],
    ),
    Mutant(
        group="wait-pause",
        package="ys-loop",
        name="③ 并行工具段丢 `end_turn` 信号",
        desc="并行段不把工具的请求收场信号传出去 ⇒ 含 `subagent_await` 的并行批仍让模型再跑一轮。",
        cmd=CMD_PKG,
        expect_red="end_turn_propagates_from_parallel_segment",
        edits=[(
            LOOP_BASIC,
            """                        end_turn |=
                            Self::run_parallel_segment(ctx, tool_calls, &indices, outcomes).await?;""",
            "                        Self::run_parallel_segment(ctx, tool_calls, &indices, outcomes).await?;",
        )],
    ),
    Mutant(
        group="wait-pause",
        package="ys-loop",
        name="④ `end_turn` 不触发回合收场",
        desc="`run_tool_batch` 忽略 `end_turn` ⇒ 工具结果回喂后仍继续调模型。",
        cmd=CMD_PKG,
        expect_red=(
            "end_turn_tool_result_finishes_turn_without_another_model_round",
            "end_turn_propagates_from_parallel_segment",
        ),
        edits=[(
            LOOP_BASIC,
            """            if end_turn {
                let result = state
                    .finish(ctx.events, StopReason::Completed, None)
                    .await?;
                return Ok(RoundFlow::Return(result));
            }""",
            "            let _ = end_turn;",
        )],
    ),
    Mutant(
        group="wait-pause",
        package="ys-loop",
        name="⑤ 重复批闸跳过 `subagent_await`",
        desc="无参 await 到阈值被跳过并回喂「工具调用已跳过」⇒ 模型被带偏继续轮询。",
        cmd=CMD_PKG,
        expect_red="repeat_signature_exempts_subagent_await",
        edits=[(
            LOOP_BASIC,
            """    if tool_calls.iter().any(|call| call.name == "subagent_await") {
        return None;
    }
""",
            "    // MUTATION: 不豁免 subagent_await\n",
        )],
    ),
]


BY_GROUP: dict[str, list[Mutant]] = {
    "cancellation": CANCEL,
    "goal": GOAL_GROUP,
    "selection": SELECTION,
    "theme": THEME,
    "vision": VISION,
    "wheel": WHEEL,
    "plugin": PLUGIN,
    "cross-provider": CROSS_PROVIDER,
    "plan": PLAN_GROUP,
    "sandbox": SANDBOX_GROUP,
    "empty-retry": EMPTY_RETRY,
    "steer": STEER_GROUP,
    "cwd": CWD_GROUP,
    "wait-pause": WAIT_PAUSE_GROUP,
}

MUTANTS: list[Mutant] = [m for g in GROUPS for m in BY_GROUP[g]]


class InjectionError(RuntimeError):
    """注入本身失败（文本不匹配 / 不唯一）—— 绝不能当成「测试通过」。"""


def apply_edits(edits: list[tuple[str, str, str]]) -> None:
    """按精确文本替换注入。`old` 必须**恰好命中一次**。

    同一文件的多处 edit 顺序应用：第二处看到的是第一处之后的内容。
    """
    for rel, old, new in edits:
        path = ROOT / rel
        src = path.read_text(encoding="utf-8")
        count = src.count(old)
        if count == 0:
            raise InjectionError(f"{rel}: 锚点未命中（找不到待替换文本，源码已变？）\n---\n{old[:200]}")
        if count > 1:
            raise InjectionError(f"{rel}: 锚点命中 {count} 次（须唯一）\n---\n{old[:200]}")
        path.write_text(src.replace(old, new), encoding="utf-8")


def snapshot(paths: list[str]) -> dict[str, str]:
    return {rel: (ROOT / rel).read_text(encoding="utf-8") for rel in paths}


def restore(snap: dict[str, str]) -> None:
    for rel, content in snap.items():
        path = ROOT / rel
        if path.read_text(encoding="utf-8") != content:
            path.write_text(content, encoding="utf-8")


def verify_restored(snap: dict[str, str]) -> None:
    """还原后的硬校验：每份目标文件必须与快照逐字节相同。

    一条没还原干净的源码会让**后面每个 mutant 的结果都是假的**（锚点命中旧文本、
    或文件已被改过）。宁可当场硬失败，也不要输出一张错位的汇总表。
    """
    for rel, content in snap.items():
        actual = (ROOT / rel).read_text(encoding="utf-8")
        if actual != content:
            raise RuntimeError(f"还原失败：{rel} 与快照不一致（后续结果不可信）")


def check_anchors(picked: list[tuple[int, Mutant]], snap: dict[str, str]) -> list[str]:
    """跑前把所有 `old` 试一遍：任何一条不恰好命中一次就**在跑第一个 mutant 之前**报出来。

    只**检查**不落盘。每个 mutant 各自从原始快照独立试 —— mutant 之间共享锚点
    （同一段源码被多条使用），累积应用会让先跑的 mutant 抢走后面的原文。
    """
    problems: list[str] = []
    for num, m in picked:
        probe = dict(snap)
        for rel, old, new in m.edits:
            count = probe[rel].count(old)
            if count != 1:
                problems.append(
                    f"[{m.group} {num}] {m.name}\n"
                    f"    {rel}: 锚点命中 {count} 次（须恰好 1 次）\n"
                    f"    {old.splitlines()[0][:120] if old else '（空锚点）'}"
                )
                break
            probe[rel] = probe[rel].replace(old, new)
    return problems


def run_tests(cmd: tuple[str, ...], package: str) -> tuple[str, list[str], str]:
    """跑一条测试命令。

    返回 (状态, 失败的用例名列表, 诊断正文)：
      - ``"red"``          —— 编译通过且**有**用例失败（真正的「被抓住」）。
      - ``"green"``        —— 编译通过且全绿（**覆盖缺口**）。
      - ``"build-failed"`` —— 编译不过。对普通变异是「注入写法有问题、不算被抓住」；
        对 `compile_is_catch` 的变异则**正是被抓住**（类型层守护）。
      - ``"errored"``      —— 跑起来了但非零退出、且没有 FAILED 行（崩溃/挂住）。
    """
    argv = [a.format(pkg=package) for a in cmd]
    proc = subprocess.run(argv, cwd=ROOT, capture_output=True, text=True)
    failed = sorted(set(re.findall(r"^test (\S+) \.\.\. FAILED", proc.stdout, re.M)))
    diag = proc.stderr + proc.stdout
    if failed:
        return "red", failed, ""
    if "could not compile" in diag or re.search(r"^error\[E", diag, re.M):
        return "build-failed", [], diag
    if "running " not in proc.stdout:
        return "build-failed", [], diag
    if proc.returncode != 0:
        return "errored", [], diag
    return "green", [], ""


def concurrent_writers(paths: list[str]) -> list[str]:
    """两次 mtime + md5 采样（间隔 3 s）：有变化即视为「正在被别处写」。

    本脚本会临时改写这些文件，与并行任务撞车时谁的后写谁赢 —— 预检只是把那 3 秒
    的等待换掉一次互相覆盖。
    """
    def stamp() -> dict[str, tuple[int, str]]:
        out: dict[str, tuple[int, str]] = {}
        for rel in paths:
            path = ROOT / rel
            if not path.exists():
                out[rel] = (-1, "")
                continue
            st = path.stat()
            out[rel] = (st.st_mtime_ns, hashlib.md5(path.read_bytes()).hexdigest())
        return out

    first = stamp()
    time.sleep(3)
    second = stamp()
    return [rel for rel in paths if first[rel] != second[rel]]


USAGE = """用法：
    python3 scripts/mutation.py                  # 跑全部
    python3 scripts/mutation.py --list           # 只列清单
    python3 scripts/mutation.py cancellation     # 只跑某一组
    python3 scripts/mutation.py wheel 3 7        # 跑某组的第 3、7 条
    python3 scripts/mutation.py --check-anchors  # 只做锚点自检（不编译、不改文件）
选项：--force 跳过并发写入预检
组：""" + " / ".join(GROUPS)


def parse_args(argv: list[str]) -> tuple[str | None, list[int], set[str]] | None:
    """手写解析：首个位置参数若是组名则收组，其余位置参数是编号。"""
    rest = list(argv)
    group = None
    if rest and rest[0] in GROUPS:
        group = rest.pop(0)
    ids: list[int] = []
    flags: set[str] = set()
    for a in rest:
        if a in ("--list", "--check-anchors", "--force"):
            flags.add(a[2:])
        elif a in ("-h", "--help"):
            flags.add("help")
        elif a.startswith("-"):
            print(f"未知选项：{a}\n\n{USAGE}", file=sys.stderr)
            return None
        else:
            try:
                ids.append(int(a))
            except ValueError:
                print(f"编号必须是整数：{a}\n\n{USAGE}", file=sys.stderr)
                return None
    return group, ids, flags


def pick(group: str | None, ids: list[int]) -> list[tuple[int, Mutant]] | None:
    """按组 / 编号挑出待跑条目，编号对于所跑范围（组内或全局）从 1 起。"""
    pool: list[tuple[int, Mutant]] = []
    if group:
        pool = list(enumerate(BY_GROUP[group], 1))
    else:
        pool = list(enumerate(MUTANTS, 1))
    if not ids:
        return pool
    wanted = set(ids)
    out = [(n, m) for n, m in pool if n in wanted]
    for n in sorted(wanted - {n for n, _ in out}):
        print(f"编号越界：{n}（范围 1..{len(pool)}）", file=sys.stderr)
        return None
    return out


def list_all(picked: list[tuple[int, Mutant]]) -> None:
    for num, m in picked:
        print(f"{num:2}. [{m.group}/{m.package}] {m.name}")
        if m.desc:
            print(f"    {m.desc}")
        exp = m.expects()
        if exp:
            print(f"    期望红：{' / '.join(exp)}")
        elif m.compile_is_catch:
            print("    期望红：编译失败（类型层守护）")


def preflight(picked: list[tuple[int, Mutant]]) -> tuple[dict[tuple, str], dict[int, str]] | None:
    """基线预检：每条不同的测试命令先跑一次未注入的版本。

    返回 (命令状态表, 跳过表)；失败返回 None。编译不过只允许 `skip_if_uncompiled`
    的条目跳过（依赖的用例可能还没合入），其余一律算前置失败。
    """
    states: dict[tuple, str] = {}
    skipped: dict[int, str] = {}
    for num, m in picked:
        key = (m.cmd, m.package)
        if key not in states:
            status, failed, _ = run_tests(m.cmd, m.package)
            states[key] = status
            print(f"基线：{' '.join(a.format(pkg=m.package) for a in m.cmd)} → {status}", flush=True)
            if status in ("red", "errored"):
                print(
                    f"  前置失败：基线不是绿的（red={failed[:3]}，变异=[{m.group} {num}] {m.name}）",
                    file=sys.stderr,
                )
                return None
        if states[key] == "green":
            continue
        if states[key] == "build-failed" and m.skip_if_uncompiled:
            skipped[num] = m.note or f"`{m.expect_suffix or m.name}` 所在 crate 当前编译不过"
            continue
        print(
            f"  前置失败：基线编译不过（[{m.group} {num}] {m.name}）",
            file=sys.stderr,
        )
        return None
    return states, skipped


def judge(m: Mutant, status: str, failed: list[str], build_err: str) -> tuple[str, str]:
    """把一次运行结果判成状态与一行说明。"""
    if status == "red":
        exp = m.expects()
        if exp and not any(e in t for e in exp for t in failed):
            return "wrong-catcher", f"变红了，但不是期望的用例（期望含 {' / '.join(exp)}）：{', '.join(failed[:5])}"
        return "caught", f"被抓住（{len(failed)} 个用例红）：{', '.join(failed[:5])}"
    if status == "build-failed" and m.compile_is_catch:
        if m.compile_must_mention and m.compile_must_mention not in build_err:
            return (
                "build-failed",
                f"编译失败，但错误里没有预期靶子 {m.compile_must_mention!r} —— 可能是注入写法问题",
            )
        return "compile-caught", f"被编译器拦住（类型层守护）：{m.compile_must_mention}"
    if status == "build-failed":
        head = " / ".join(build_err.strip().splitlines()[:2])[:200]
        return "build-failed", f"编译失败 —— 注入写法有问题，不算被抓住（{head}）"
    if status == "errored":
        return "errored", "测试非零退出但无 FAILED 行（崩溃/挂住）—— 需人工看"
    return "green", "无用例变红 —— 这条逻辑没有被测试罩住"


MARKS = {"caught": "✓", "compile-caught": "✓", "skipped": "-"}
FAILING = {"wrong-catcher", "build-failed", "errored", "green", "injection-failed"}


def main(argv: list[str]) -> int:
    parsed = parse_args(argv)
    if parsed is None:
        return 2
    group, ids, flags = parsed
    if "help" in flags:
        print(USAGE)
        return 0

    picked = pick(group, ids)
    if picked is None:
        return 2
    if "list" in flags:
        list_all(picked)
        return 0

    paths = sorted({rel for _, m in picked for rel, _, _ in m.edits})
    snap = snapshot(paths)

    problems = check_anchors(picked, snap)
    if problems:
        print(f"锚点自检失败 —— 源码已变而本脚本没跟上（{len(problems)} 条）：\n", file=sys.stderr)
        for p in problems:
            print(f"  {p}\n", file=sys.stderr)
        return 1
    print(f"锚点自检：{len(picked)}/{len(picked)} 条恰好命中一次", flush=True)
    if "check-anchors" in flags:
        return 0

    if "force" not in flags:
        busy = concurrent_writers(paths)
        if busy:
            print(
                "！以下文件正在被写入，先等它稳定再跑（本脚本会临时改写它们）：\n  "
                + "\n  ".join(busy),
                file=sys.stderr,
            )
            return 2

    checked = preflight(picked)
    if checked is None:
        return 1
    _, skipped = checked

    rows: list[tuple[int, Mutant, str, str]] = []
    try:
        for num, m in picked:
            if num in skipped:
                rows.append((num, m, "skipped", skipped[num]))
                print(f"\n=== [{m.group} {num}] {m.name} ===\n  跳过（{skipped[num]}）", flush=True)
                continue
            print(f"\n=== [{m.group} {num}] {m.name} ===", flush=True)
            try:
                apply_edits(m.edits)
            except InjectionError as err:
                restore(snap)
                rows.append((num, m, "injection-failed", f"注入失败：{err}"))
                print(f"  注入失败：{err}", file=sys.stderr)
                continue
            status, failed, build_err = run_tests(m.cmd, m.package)
            restore(snap)
            verify_restored(snap)
            state, detail = judge(m, status, failed, build_err)
            rows.append((num, m, state, detail))
            print(f"  {MARKS.get(state, '✗')} {detail}")
    finally:
        restore(snap)
        verify_restored(snap)

    print("\n" + "=" * 78)
    print("变异测试汇总")
    print("=" * 78)
    caught = 0
    for num, m, state, detail in rows:
        if state in ("caught", "compile-caught"):
            caught += 1
        print(f"{MARKS.get(state, '✗')} [{m.group} {num}] {m.name}")
        print(f"    {detail}")
    skipped_n = sum(1 for *_, s, _ in rows if s == "skipped")
    print("=" * 78)
    print(f"{caught}/{len(rows)} 处变异被测试抓住" + (f"（{skipped_n} 处跳过）" if skipped_n else ""))
    bad = [(num, m, state) for num, m, state, _ in rows if state in FAILING]
    if bad:
        print("未抓住：")
        for num, m, state in bad:
            print(f"  - [{m.group} {num}] {m.name}（{state}）")
    return 0 if not bad else 1


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
