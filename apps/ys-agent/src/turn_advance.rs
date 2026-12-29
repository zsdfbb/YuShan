//! 回合结束后「要不要再来一轮」的两条判据与合并规则：有计划时由 `goal::decide` 说了算（一期 git 判据不参与），无计划时退回一期 `HEAD` 判据（否则接线后一期追问会静默失效）。

use ys_protocol::{FollowUp, StopCause};

use crate::goal::decide;
use crate::goal_state::GoalState;
use ys_core::StopReason;
use ys_tools_todo::TodoStore;

/// 一条回合链的推进状态（跨回合存活，由调用方持有）。
pub(crate) struct AdvanceState {
    /// 已追加的追问回合数（不含首个回合）；仅诊断，不参与闸门（上限判据在 `goal.exhausted()`）。
    pub(crate) used: u32,
    /// 一期的 `HEAD` 追问是否已用过；不加这个标记，追问回合自己又提交一次就会无限追问。
    pub(crate) git_follow_up_used: bool,
    /// 含本回合在内的连续空产出回合数；连到 [`crate::goal::EMPTY_STREAK_LIMIT`] 才不再继续。
    pub(crate) empty_streak: u32,
}

impl AdvanceState {
    pub(crate) fn new() -> Self {
        Self {
            used: 0,
            git_follow_up_used: false,
            empty_streak: 0,
        }
    }
}

/// 问一次「还要不要再来一轮」；返回 [`Advance`] 而非裸 `FollowUp`，因为调用方要知道下一轮喂什么输入。
#[allow(clippy::too_many_arguments)]
pub(crate) fn advance(
    store: &TodoStore,
    state: &mut AdvanceState,
    outcome: &Result<ys_loop::RunResult, ys_loop::LoopError>,
    follow_up_on_commit: bool,
    head_before: Option<&str>,
    head_after: Option<String>,
    goal: Option<&GoalState>,
    parked: bool,
) -> Advance {
    let last_stop = match outcome {
        Ok(result) => result.stop_reason.clone(),
        // 失败回合：收场形态不可续，交给 `decide` 的第 2 条判据。
        Err(_) => StopReason::Failed,
    };
    // 连续空产出计数：本回合空则累加，有任何正常产出则归零。
    if matches!(last_stop, StopReason::NoOutput) {
        state.empty_streak = state.empty_streak.saturating_add(1);
    } else {
        state.empty_streak = 0;
    }
    let decision = decide(store, state.used, state.empty_streak, &last_stop, goal);
    match decision {
        // 预算耗尽判定必须在 `Push` 分支内部：否则「用户 Esc」与「清单已清空」也会被改写成 `FinalReport`。
        FollowUp::Push => match goal {
            Some(g) if g.exhausted() => Advance::FinalReport,
            // 等待后台子 agent：所有高优先闸门已过，追问链暂停直到句柄核销完。
            _ if parked => Advance::Parked,
            _ => Advance::Push,
        },
        // 一期兜底：无清单 ⇒ 交给一期 HEAD 判据（同一份实现）；至多一次，且不参与三期回合预算。
        FollowUp::Stop(StopCause::NoPlan) => {
            if state.git_follow_up_used {
                return Advance::Stop(StopCause::NoPlan);
            }
            if crate::post_turn::should_follow_up(
                outcome,
                head_before,
                head_after,
                follow_up_on_commit,
            ) {
                state.git_follow_up_used = true;
                Advance::Push
            } else {
                Advance::Stop(StopCause::NoPlan)
            }
        }
        FollowUp::Stop(cause) => Advance::Stop(cause),
    }
}

/// [`advance`] 的结论。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Advance {
    /// 再跑一轮。
    Push,
    /// 停下，理由见载荷。
    Stop(StopCause),
    /// 预算耗尽 ⇒ 停下但**先跑一个收卷回合**；与 [`Advance::Stop`] 互斥（后者直接收场）。
    FinalReport,
    /// `subagent_await` 的句柄尚未全部收场 ⇒ 追问链暂停，不发推进句。
    Parked,
}

/// 本回合是不是「无可见产出」—— 追问输入据此换成空产出话术。
pub(crate) fn was_empty(outcome: &Result<ys_loop::RunResult, ys_loop::LoopError>) -> bool {
    matches!(outcome, Ok(r) if r.stop_reason == StopReason::NoOutput)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use ys_tools_todo::{TodoItem, TodoStatus};

    fn store_with(items: Vec<TodoItem>) -> Arc<TodoStore> {
        let store = TodoStore::open(None);
        store.apply(items).unwrap();
        store
    }

    fn ok_result(stop: StopReason) -> Result<ys_loop::RunResult, ys_loop::LoopError> {
        Ok(ys_loop::RunResult {
            stop_reason: stop,
            usage: ys_core::Usage::default(),
            cache_reading: None,
            compaction_usage: ys_core::Usage::default(),
            rounds: 1,
            final_message: None,
        })
    }

    fn item(content: &str, status: TodoStatus) -> TodoItem {
        TodoItem {
            content: content.into(),
            status,
        }
    }

    /// **一期行为不变**：没有清单 + 开关开 + HEAD 变了 ⇒ 追问一轮（与接线前一致）。
    #[test]
    fn no_plan_falls_back_to_git_follow_up() {
        let store = TodoStore::open(None);
        let mut state = AdvanceState::new();
        assert_eq!(
            advance(
                &store,
                &mut state,
                &ok_result(StopReason::Completed),
                true,
                Some("a"),
                Some("b".into()),
                None,
                false,
            ),
            Advance::Push
        );
    }

    /// 没有清单 + HEAD 没变 ⇒ 停（`NoPlan`），不白跑一轮。
    #[test]
    fn no_plan_without_head_change_stops() {
        let store = TodoStore::open(None);
        let mut state = AdvanceState::new();
        assert_eq!(
            advance(
                &store,
                &mut state,
                &ok_result(StopReason::Completed),
                true,
                Some("a"),
                Some("a".into()),
                None,
                false,
            ),
            Advance::Stop(StopCause::NoPlan)
        );
    }

    /// 开关关 ⇒ 一期不追问（与接线前 `should_follow_up(enabled=false)` 一致）。
    #[test]
    fn follow_up_disabled_stops() {
        let store = TodoStore::open(None);
        let mut state = AdvanceState::new();
        assert_eq!(
            advance(
                &store,
                &mut state,
                &ok_result(StopReason::Completed),
                false,
                Some("a"),
                Some("b".into()),
                None,
                false,
            ),
            Advance::Stop(StopCause::NoPlan)
        );
    }

    /// 有计划 ⇒ 三期说了算，一期的 HEAD 变化不参与（清单有 open 项 ⇒ 继续推）。
    #[test]
    fn plan_takes_precedence_over_git() {
        let store = store_with(vec![item("修好登录超时", TodoStatus::InProgress)]);
        let mut state = AdvanceState::new();
        assert_eq!(
            advance(
                &store,
                &mut state,
                &ok_result(StopReason::Completed),
                false,
                None,
                None,
                None,
                false,
            ),
            Advance::Push
        );
    }

    /// 必须先写入一项再标完成：全终态时 `apply` 清空且**不推进 revision**，而 `decide` 靠 `revision > 0` 区分「刚干完」与「没写过」。
    #[test]
    fn all_done_stops_even_if_head_changed() {
        let store = TodoStore::open(None);
        store
            .apply(vec![item("修好登录超时", TodoStatus::InProgress)])
            .unwrap();
        store
            .apply(vec![item("修好登录超时", TodoStatus::Completed)])
            .unwrap();
        assert!(store.snapshot().is_empty(), "全终态后清单应被清空");
        assert!(store.revision() > 0, "清空必须留下 revision 痕迹");

        let mut state = AdvanceState::new();
        assert_eq!(
            advance(
                &store,
                &mut state,
                &ok_result(StopReason::Completed),
                true,
                Some("a"),
                Some("b".into()),
                None,
                false,
            ),
            Advance::Stop(StopCause::AllDone)
        );
    }

    /// 变异：去掉 `git_follow_up_used` 标记 ⇒ 追问回合又推进 `HEAD` 时返回 `Push` 而变红。
    #[test]
    fn git_follow_up_happens_at_most_once() {
        let store = TodoStore::open(None);
        let mut state = AdvanceState::new();
        let first = advance(
            &store,
            &mut state,
            &ok_result(StopReason::Completed),
            true,
            Some("a"),
            Some("b".into()),
            None,
            false,
        );
        assert_eq!(first, Advance::Push);
        let second = advance(
            &store,
            &mut state,
            &ok_result(StopReason::Completed),
            true,
            Some("a"),
            Some("c".into()),
            None,
            false,
        );
        assert_eq!(second, Advance::Stop(StopCause::NoPlan), "一期追问至多一次");
    }

    /// 等待后台子 agent 时追问链暂停；取消 / 不可续 / 预算仍优先。
    #[test]
    fn parked_blocks_push_only() {
        let store = store_with(vec![item("写判据", TodoStatus::InProgress)]);
        let mut state = AdvanceState::new();
        assert_eq!(
            advance(
                &store,
                &mut state,
                &ok_result(StopReason::Completed),
                false,
                None,
                None,
                None,
                true,
            ),
            Advance::Parked
        );
        assert_eq!(
            advance(
                &store,
                &mut state,
                &ok_result(StopReason::Cancelled),
                false,
                None,
                None,
                None,
                true,
            ),
            Advance::Stop(StopCause::Aborted),
            "取消必须赢过等待"
        );
        let mut goal = GoalState::new("跑完整套测试".into());
        for _ in 0..crate::goal_state::GOAL_TURN_CAP {
            goal.consume();
        }
        assert_eq!(
            advance(
                &store,
                &mut state,
                &ok_result(StopReason::Completed),
                false,
                None,
                None,
                Some(&goal),
                true,
            ),
            Advance::FinalReport,
            "预算耗尽必须赢过等待"
        );
    }

    /// 用户取消永远赢：清单还有 open 项也不续跑。
    #[test]
    fn cancelled_stops_even_with_open_items() {
        let store = store_with(vec![item("修好登录超时", TodoStatus::InProgress)]);
        let mut state = AdvanceState::new();
        assert_eq!(
            advance(
                &store,
                &mut state,
                &ok_result(StopReason::Cancelled),
                true,
                Some("a"),
                Some("b".into()),
                None,
                false,
            ),
            Advance::Stop(StopCause::Aborted)
        );
    }

    /// 变异：把上限判据写成 `>= GOAL_TURN_CAP - 1` ⇒ 本用例得 `FinalReport`。
    #[test]
    fn goal_under_cap_pushes() {
        let store = store_with(vec![item("修好登录超时", TodoStatus::InProgress)]);
        let mut goal = GoalState::new("修好 flaky 测试".into());
        for _ in 0..(crate::goal_state::GOAL_TURN_CAP - 1) {
            goal.consume();
        }
        assert!(!goal.exhausted(), "前置：预算还有一回合");

        let mut state = AdvanceState::new();
        assert_eq!(
            advance(
                &store,
                &mut state,
                &ok_result(StopReason::Completed),
                false,
                None,
                None,
                Some(&goal),
                false,
            ),
            Advance::Push
        );
    }

    /// 变异：去掉 `Push` 分支里的 `exhausted()` 判定 ⇒ 本用例得到 `Push` 而变红。
    #[test]
    fn goal_at_cap_final_reports() {
        let store = store_with(vec![item("修好登录超时", TodoStatus::InProgress)]);
        let mut goal = GoalState::new("修好 flaky 测试".into());
        for _ in 0..crate::goal_state::GOAL_TURN_CAP {
            goal.consume();
        }
        assert!(goal.exhausted(), "前置：预算已耗尽");

        let mut state = AdvanceState::new();
        assert_eq!(
            advance(
                &store,
                &mut state,
                &ok_result(StopReason::Completed),
                false,
                None,
                None,
                Some(&goal),
                false,
            ),
            Advance::FinalReport
        );
    }

    /// 变异：把 `exhausted()` 判定挪到 `match decision` 之前 ⇒ 本用例看到 `FinalReport`。
    #[test]
    fn no_goal_never_final_reports() {
        let open = store_with(vec![item("修好登录超时", TodoStatus::InProgress)]);
        let mut state = AdvanceState::new();
        state.used = 999;
        assert_eq!(
            advance(
                &open,
                &mut state,
                &ok_result(StopReason::Completed),
                false,
                None,
                None,
                None,
                false,
            ),
            Advance::Push,
            "无目标 ⇒ 有 open 项就继续推"
        );

        // 全终态 ⇒ `Stop(AllDone)`，同样不是 `FinalReport`。
        let done = TodoStore::open(None);
        done.apply(vec![item("修好登录超时", TodoStatus::InProgress)])
            .unwrap();
        done.apply(vec![item("修好登录超时", TodoStatus::Completed)])
            .unwrap();
        let mut state = AdvanceState::new();
        state.used = 999;
        assert_eq!(
            advance(
                &done,
                &mut state,
                &ok_result(StopReason::Completed),
                false,
                None,
                None,
                None,
                false,
            ),
            Advance::Stop(StopCause::AllDone),
            "无目标 ⇒ 清单收场就是 AllDone"
        );
    }

    /// 变异：把上限判定挪到 `decide` 之前（`exhausted()` 先返回 `FinalReport`）⇒ 本用例变红。
    #[test]
    fn stop_wins_over_exhausted() {
        let store = store_with(vec![item("修好登录超时", TodoStatus::InProgress)]);
        let mut goal = GoalState::new("修好 flaky 测试".into());
        for _ in 0..crate::goal_state::GOAL_TURN_CAP {
            goal.consume();
        }
        assert!(goal.exhausted(), "前置：预算已耗尽");

        let mut state = AdvanceState::new();
        assert_eq!(
            advance(
                &store,
                &mut state,
                &ok_result(StopReason::Cancelled),
                true,
                Some("a"),
                Some("b".into()),
                Some(&goal),
                false,
            ),
            Advance::Stop(StopCause::Aborted),
            "用户取消 ⇒ 直接收场，不再跑收卷回合"
        );
    }

    /// 锁住调用方的读法：取消分支返回后 `turns()` 与 `marker_text()` 都没变（作废目标只有 `/goal clear` 做）。
    #[test]
    fn aborted_leaves_goal_state_untouched() {
        let store = store_with(vec![item("修好登录超时", TodoStatus::InProgress)]);
        let mut goal = GoalState::new("修好 flaky 测试".into());
        goal.consume();
        goal.consume();
        let turns_before = goal.turns();

        let mut state = AdvanceState::new();
        assert_eq!(
            advance(
                &store,
                &mut state,
                &ok_result(StopReason::Cancelled),
                true,
                Some("a"),
                Some("b".into()),
                Some(&goal),
                false,
            ),
            Advance::Stop(StopCause::Aborted),
            "前置：取消即收场"
        );

        assert_eq!(
            goal.turns(),
            turns_before,
            "取消不得消耗预算 —— 它是「停下这一回合」，不是「烧掉一个回合」"
        );
        assert_eq!(
            goal.marker_text(),
            GoalState::new("修好 flaky 测试".into()).marker_text(),
            "取消不得改动目标的注入块 —— 下个回合注入的还是同一份"
        );
    }

    /// 空产出第一次仍往下走（清单有 open 项），连到顶才停；变异：删掉 `decide` 的容忍臂 ⇒ 本用例红。
    #[test]
    fn empty_output_pushes_once_then_stops() {
        let store = store_with(vec![item("修好登录超时", TodoStatus::InProgress)]);
        let mut state = AdvanceState::new();

        assert_eq!(
            advance(
                &store,
                &mut state,
                &ok_result(StopReason::NoOutput),
                false,
                None,
                None,
                None,
                false,
            ),
            Advance::Push,
            "第一次空产出仍应追问（清单还有 open 项）"
        );
        assert_eq!(state.empty_streak, 1, "连空计数要落下来");

        assert_eq!(
            advance(
                &store,
                &mut state,
                &ok_result(StopReason::NoOutput),
                false,
                None,
                None,
                None,
                false,
            ),
            Advance::Stop(StopCause::NotContinuable),
            "连到顶必须收场"
        );
    }

    /// 中间有一回合正常产出 ⇒ 连空计数归零；变异：`else` 分支的归零去掉 ⇒ 本用例红。
    #[test]
    fn normal_turn_resets_empty_streak() {
        let store = store_with(vec![item("修好登录超时", TodoStatus::InProgress)]);
        let mut state = AdvanceState::new();
        let empty = ok_result(StopReason::NoOutput);
        let ok = ok_result(StopReason::Completed);

        let _ = advance(&store, &mut state, &empty, false, None, None, None, false);
        assert_eq!(state.empty_streak, 1, "前置：已空一次");

        assert_eq!(
            advance(&store, &mut state, &ok, false, None, None, None, false),
            Advance::Push
        );
        assert_eq!(state.empty_streak, 0, "有产出就把连空归零");

        assert_eq!(
            advance(&store, &mut state, &empty, false, None, None, None, false),
            Advance::Push,
            "归零之后再空一次仍只算第一次"
        );
    }

    /// 空产出 + 清单已清空 ⇒ 直接按「清空」收场，不被当成空产出而多跑一轮。
    #[test]
    fn empty_output_with_finished_plan_stops_at_once() {
        let store = TodoStore::open(None);
        store
            .apply(vec![item("写判据", TodoStatus::Pending)])
            .unwrap();
        store
            .apply(vec![
                item("写判据", TodoStatus::Completed),
                item("放弃的", TodoStatus::Cancelled),
            ])
            .unwrap();
        let mut state = AdvanceState::new();
        assert_eq!(
            advance(
                &store,
                &mut state,
                &ok_result(StopReason::NoOutput),
                false,
                None,
                None,
                None,
                false,
            ),
            Advance::Stop(StopCause::AllDone),
            "清单已清空 ⇒ 不该因为空产出多跑一轮"
        );
    }

    /// `was_empty`：只有 `NoOutput` 算空产出，其余与 `Err` 都不算。
    #[test]
    fn was_empty_only_matches_no_output() {
        assert!(was_empty(&ok_result(StopReason::NoOutput)));
        for stop in [StopReason::Completed, StopReason::Cancelled, StopReason::Failed] {
            assert!(!was_empty(&ok_result(stop.clone())), "{stop:?} 不算空产出");
        }
        let err: Result<ys_loop::RunResult, ys_loop::LoopError> =
            Err(ys_loop::LoopError::ConfigError("boom".into()));
        assert!(!was_empty(&err), "失败回合不算空产出");
    }
}
