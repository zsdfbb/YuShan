//! 目标验收的**词汇层**：纯数据、零 IO、零 tokio（判据在 app 层）。

/// 回合结束后的推进决定：`Stop` 必须带原因，否则 UI 无法区分「干完了」与「预算烧光」。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FollowUp {
    /// 再起一轮：仍有未达成的工作，且没有闸门拦下。
    Push,
    /// 停下，理由见载荷。
    Stop(StopCause),
}

/// 停下来的原因（用于 UI 提示与统计）：正常收场按「本任务有无活动目标」分两种。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StopCause {
    /// 没有计划（本回合从未写过清单）⇒ 按普通回合处理。
    NoPlan,
    /// **无目标**时清单被清空（曾经有项、现在无 open 项）⇒ 正常收场。
    AllDone,
    /// **有目标**时清单被清空 ⇒ 目标达成，正常收场（与 [`StopCause::AllDone`] 区分）。
    GoalReached,
    /// 回合被取消（用户 Ctrl+C）。**用户意图永远优先于任何判据**。
    Aborted,
    /// 回合收场形态不可续（截断 / 失败 / 轮数用尽 / 无产出）。
    NotContinuable,
}

impl StopCause {
    /// 面向 UI 的一句中文文案（非空、各变体互不相同）；穷尽 `match`，不留 `_` 兜底臂。
    pub fn text(self) -> &'static str {
        match self {
            StopCause::NoPlan => "没有计划：本回合未写过清单",
            StopCause::AllDone => "清单已清空，工作收尾",
            StopCause::GoalReached => "目标达成：清单已清空",
            StopCause::Aborted => "回合被用户中断",
            StopCause::NotContinuable => "收场形态不可续（截断 / 失败 / 无产出）",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `Push` 与每个 `Stop(..)` 都不相等，且 `Stop` 携带原因。
    #[test]
    fn follow_up_carries_stop_cause() {
        assert_ne!(FollowUp::Push, FollowUp::Stop(StopCause::AllDone));
        assert_ne!(
            FollowUp::Stop(StopCause::AllDone),
            FollowUp::Stop(StopCause::GoalReached),
            "不同停机原因不得相等 —— UI 与统计靠它区分"
        );
        assert_eq!(
            FollowUp::Stop(StopCause::Aborted),
            FollowUp::Stop(StopCause::Aborted)
        );
    }

    /// 每个 `StopCause` 都有一句非空文案，且 5 句两两不同。
    #[test]
    fn every_stop_cause_has_text() {
        let causes = [
            StopCause::NoPlan,
            StopCause::AllDone,
            StopCause::GoalReached,
            StopCause::Aborted,
            StopCause::NotContinuable,
        ];
        for cause in causes {
            assert!(
                !cause.text().trim().is_empty(),
                "{cause:?} 必须有非空文案 —— UI 要直接显示它"
            );
        }

        let texts: std::collections::HashSet<&'static str> =
            causes.iter().map(|c| c.text()).collect();
        assert_eq!(
            texts.len(),
            causes.len(),
            "停机文案不得重复 —— 否则 UI 无法区分不同停机原因"
        );
    }
}
