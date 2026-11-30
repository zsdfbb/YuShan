//! 回合结束后的推进判据：纯函数，闸门按序短路 —— 取消 > 不可续收场 > 正常收场 > 空清单 > 继续；顺序即语义。

use ys_core::StopReason;
use ys_protocol::{FollowUp, StopCause};
use ys_tools_todo::TodoStore;

use crate::goal_state::GoalState;

/// 回合结束后问一次：要不要再起一轮？`used` 只是诊断计数，不参与任何闸门。
pub(crate) fn decide(
    store: &TodoStore,
    used: u32,
    last_stop: &StopReason,
    goal: Option<&GoalState>,
) -> FollowUp {
    let _ = used;

    // 判据 1：取消赢过「清单已清空」—— 达成不能覆盖用户的 Ctrl+C。
    if matches!(last_stop, StopReason::Cancelled) {
        return FollowUp::Stop(StopCause::Aborted);
    }

    // 判据 2：`StopReason` 是 `#[non_exhaustive]` ⇒ 未知收场一律按不可续处理。
    match last_stop {
        StopReason::Completed => {}
        StopReason::Truncated
        | StopReason::Failed
        | StopReason::MaxRounds
        | StopReason::NoOutput => {
            return FollowUp::Stop(StopCause::NotContinuable);
        }
        _ => return FollowUp::Stop(StopCause::NotContinuable),
    }

    // 判据 3：`revision > 0` 才区分「刚干完」与「根本没计划」——`apply` 清空后两者快照一样。
    if !store.has_open_items() && store.revision() > 0 {
        return FollowUp::Stop(match goal {
            Some(_) => StopCause::GoalReached,
            None => StopCause::AllDone,
        });
    }

    // 判据 4：有目标时空清单也要 `Push`，否则模型没写清单就把目标静默丢掉。
    if store.snapshot().is_empty() {
        return match goal {
            Some(_) => FollowUp::Push,
            None => FollowUp::Stop(StopCause::NoPlan),
        };
    }

    FollowUp::Push
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use ys_tools_todo::{TodoItem, TodoStatus};

    fn item(content: &str, status: TodoStatus) -> TodoItem {
        TodoItem::new(content, status)
    }

    /// 纯内存 store（`open(None)`）—— 不落盘、不碰临时目录。
    fn store_with(items: Vec<TodoItem>) -> Arc<TodoStore> {
        let store = TodoStore::open(None);
        store.apply(items).expect("测试用的清单应被接受");
        store
    }

    /// 写一份清单再全部终结 —— 留下「曾经写过、现在无 open 项」的 store。
    fn store_after_finishing() -> Arc<TodoStore> {
        let store = store_with(vec![item("写完的", TodoStatus::Pending)]);
        store
            .apply(vec![
                item("写完的", TodoStatus::Completed),
                item("放弃的", TodoStatus::Cancelled),
            ])
            .expect("全终态 ⇒ 清空");
        store
    }

    /// 从未写过清单的 store。
    fn store_never_written() -> Arc<TodoStore> {
        TodoStore::open(None)
    }

    /// 一次调用所需的全部状态。
    struct Env {
        goal: Option<GoalState>,
    }

    impl Env {
        /// 无目标。
        fn plain() -> Self {
            Self { goal: None }
        }

        /// 有目标。
        fn with_goal(text: &str) -> Self {
            Self {
                goal: Some(GoalState::new(text.to_string())),
            }
        }

        fn decide(&self, store: &TodoStore, used: u32, stop: StopReason) -> FollowUp {
            decide(store, used, &stop, self.goal.as_ref())
        }
    }

    /// `Cancelled` ⇒ `Stop(Aborted)`，即便清单已清空（判据 3 的条件也成立）。
    #[test]
    fn cancelled_wins_over_all_done() {
        let store = store_after_finishing();
        assert!(!store.has_open_items(), "前置：清单已无 open 项");

        for env in [Env::plain(), Env::with_goal("修好 flaky 测试")] {
            assert_eq!(
                env.decide(&store, 0, StopReason::Cancelled),
                FollowUp::Stop(StopCause::Aborted),
                "用户 Ctrl+C 永远优先于「达成」"
            );
        }
    }

    /// 取消也赢过「不可续」：`Cancelled` 不该落到判据 2 的通配臂。
    #[test]
    fn cancelled_is_not_not_continuable() {
        let store = store_with(vec![item("写判据", TodoStatus::InProgress)]);
        assert_eq!(
            Env::plain().decide(&store, 0, StopReason::Cancelled),
            FollowUp::Stop(StopCause::Aborted)
        );
    }

    /// 四种不可续收场各触发一次 `Stop(NotContinuable)`，即使清单还有 open 项。
    #[test]
    fn non_continuable_stop_reasons_stop() {
        for env in [Env::plain(), Env::with_goal("跑完整套测试")] {
            for stop in [
                StopReason::Truncated,
                StopReason::Failed,
                StopReason::MaxRounds,
                StopReason::NoOutput,
            ] {
                let store = store_with(vec![item("写判据", TodoStatus::InProgress)]);
                assert_eq!(
                    env.decide(&store, 0, stop.clone()),
                    FollowUp::Stop(StopCause::NotContinuable),
                    "{stop:?} 不该续跑"
                );
            }
        }
    }

    /// 曾经写过清单、现在无 open 项 ⇒ 无目标报 `AllDone`，有目标报 `GoalReached`；一项 `cancelled` 也算收场。
    #[test]
    fn no_open_items_reports_goal_reached_or_all_done() {
        let store = store_after_finishing();
        assert!(!store.has_open_items(), "前置：apply 应清空全终态清单");
        assert!(store.revision() > 0, "前置：写过清单");

        assert_eq!(
            Env::plain().decide(&store, 0, StopReason::Completed),
            FollowUp::Stop(StopCause::AllDone),
            "无目标 ⇒ 清单清空"
        );
        assert_eq!(
            Env::with_goal("修好 flaky 测试").decide(&store, 0, StopReason::Completed),
            FollowUp::Stop(StopCause::GoalReached),
            "有目标 ⇒ 目标达成"
        );
    }

    /// 全新 store（从未写过）：有目标 ⇒ `Push`（无清单 ≠ 完成），无目标 ⇒ `Stop(NoPlan)`。
    #[test]
    fn never_written_plan_pushes_only_with_goal() {
        let store = store_never_written();
        assert_eq!(store.revision(), 0, "前置：从未写过");
        assert!(store.snapshot().is_empty(), "前置：清单为空");

        assert_eq!(
            Env::with_goal("给 /goal 接上追问循环").decide(&store, 0, StopReason::Completed),
            FollowUp::Push,
            "有目标 + 空清单 ⇒ 续跑，绝不报 NoPlan"
        );
        assert_eq!(
            Env::plain().decide(&store, 0, StopReason::Completed),
            FollowUp::Stop(StopCause::NoPlan),
            "无目标 + 空清单 ⇒ 交给一期 git 兜底"
        );
    }

    /// 清单有 open 项、无闸门拦下 ⇒ `Push`（有目标 / 无目标都一样）。
    #[test]
    fn open_items_push() {
        let store = store_with(vec![item("写判据", TodoStatus::Pending)]);
        for env in [Env::plain(), Env::with_goal("写判据")] {
            assert_eq!(env.decide(&store, 0, StopReason::Completed), FollowUp::Push);
        }
    }

    /// `used = 999` 与 `used = 0` 结论相同 —— 回合数不参与任何判据（覆盖全部出口 × 有/无目标）。
    #[test]
    fn used_never_changes_the_verdict() {
        for env in [Env::plain(), Env::with_goal("跑完整套测试")] {
            for (label, store) in [
                ("已收场", store_after_finishing()),
                ("从未写过", store_never_written()),
                (
                    "有 open 项",
                    store_with(vec![item("写判据", TodoStatus::Pending)]),
                ),
            ] {
                for stop in [
                    StopReason::Completed,
                    StopReason::Cancelled,
                    StopReason::Truncated,
                ] {
                    assert_eq!(
                        env.decide(&store, 0, stop.clone()),
                        env.decide(&store, 999, stop.clone()),
                        "{label} / {stop:?}：回合数不得改变结论"
                    );
                }
            }
        }
    }
}
