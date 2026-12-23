//! 一个任务的活动目标（状态 + 两段文案，判据不在本模块）。注入块字节只由目标原文决定 —— 塞进回合序号会让每回合都是一笔全价尾字节。

/// 唯一上限（常量、不读配置）。
pub(crate) const GOAL_TURN_CAP: u32 = 200;

/// 连续 N 回合无清单提醒的上限。
pub(crate) const NO_PLAN_REMIND_LIMIT: u32 = 5;

/// 一个任务的活动目标；`/goal` 设下、`/goal clear` 作废，不落盘。
pub(crate) struct GoalState {
    /// 用户原话，逐字保留。注入块与收卷块都引它。
    text: String,
    /// 已消耗的回合数（不含收卷回合）。
    turns: u32,
    /// 已发出的无清单提醒次数。
    plan_reminders: u32,
}

impl GoalState {
    pub(crate) fn new(text: String) -> Self {
        Self {
            text,
            turns: 0,
            plan_reminders: 0,
        }
    }

    pub(crate) fn turns(&self) -> u32 {
        self.turns
    }

    /// 显示投影：纯显示数据，真值（是否达成、何时收卷）仍在本结构体。
    pub(crate) fn view(&self) -> ys_tui_coding::GoalView {
        ys_tui_coding::GoalView {
            text: self.text.clone(),
            turns: self.turns,
            cap: GOAL_TURN_CAP,
        }
    }

    /// 记一个已消耗的回合。饱和加 —— 计数只是诊断量，溢出没有意义。
    pub(crate) fn consume(&mut self) {
        self.turns = self.turns.saturating_add(1);
    }

    /// 预算是否耗尽 ⇒ 调用方在循环外起收卷回合（D-M）。
    pub(crate) fn exhausted(&self) -> bool {
        self.turns >= GOAL_TURN_CAP
    }

    /// 每回合注入的目标块（`Role::Harness`）；字节只由 `text` 决定 —— 塞进回合序号或剩余预算会让每回合都是一笔全价尾字节。
    pub(crate) fn marker_text(&self) -> String {
        format!(
            "<goal_brief>\n\
             本任务的目标（用户原话，逐字保留）：\n\
             {text}\n\
             \n\
             要求：\n\
             - 动手之前先把目标拆成可验收的清单项，用 `todo` 工具全量写入：\n\
             一项一条，写到「指着它就能说做完了」的粒度，不要只写笼统的一行。\n\
             - 每完成一项就更新清单，不要攒到最后一次性更新。\n\
             - 未完成的清单项优先推进；清单全部完成即视为目标达成。\n\
             - 目标是否达成由清单判定，不由你觉得「差不多了」判定。\n\
             </goal_brief>",
            text = self.text
        )
    }

    /// 收卷回合的输入（`Role::Harness`）：预算耗尽，要求把账讲清；不含回合序号（会成易漂字节）。
    pub(crate) fn wrap_up_text(&self) -> String {
        format!(
            "本任务的回合预算已耗尽，现在收尾 —— 不要再开新工作。\n\
             \n\
             目标（用户原话）：\n\
             {text}\n\
             \n\
             请一次性讲清三件事：\n\
             - 已经完成的部分：具体做了什么、改在哪些文件、怎么验证的；\n\
             - 仍未完成的部分：具体差什么，以及要继续做下去的话下一步是什么；\n\
             - 已知的问题或风险：没验证到的假设、绕过去的坑、需要人来定的取舍。\n\
             \n\
             清单里仍未完成的项要逐项点到，不要含糊带过。",
            text = self.text
        )
    }

    /// 无清单提醒：前 [`NO_PLAN_REMIND_LIMIT`] 次返回文案，之后 `None`；只改追问输入文案，不改判据结论、不占回合额度。
    pub(crate) fn plan_remind(&mut self) -> Option<&'static str> {
        if self.plan_reminders >= NO_PLAN_REMIND_LIMIT {
            return None;
        }
        self.plan_reminders += 1;
        Some("还没写清单。先把这个目标拆成可验收的清单项（`todo` 工具全量写入），再动手。")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 变异：把 `turns` 写进 `marker_text` ⇒ 本用例变红。
    #[test]
    fn marker_text_is_byte_identical_across_calls() {
        let mut goal = GoalState::new("修好 flaky 测试".into());
        let first = goal.marker_text();
        for _ in 0..7 {
            goal.consume();
        }
        let later = goal.marker_text();

        assert_eq!(first, later, "注入块不得随回合数变化");
        assert!(
            !first.chars().any(|c| c.is_ascii_digit()),
            "注入块不得含数字（回合序号 / 剩余预算都会以数字形式出现）：{first}"
        );
        assert!(
            !first.to_lowercase().contains("turn"),
            "注入块不得含 turn 字样：{first}"
        );
        assert!(!first.contains("200"), "注入块不得含上限 200");
    }

    /// 首行含标记 —— 调用方靠它在会话历史里判存在性（与 `todo_inject::TODO_MARKER` 同契约）。
    #[test]
    fn marker_text_carries_marker() {
        let goal = GoalState::new("整理日志目录".into());
        let text = goal.marker_text();
        let first_line = text.lines().next().expect("注入块非空");

        assert!(
            first_line.contains("<goal_brief"),
            "首行必须是标记行：{first_line}"
        );
    }

    /// 第 199 次 `consume` 仍可续，第 200 次即耗尽（上限含当回合）。
    #[test]
    fn consume_advances_toward_cap() {
        let mut goal = GoalState::new("跑完整套测试".into());
        assert!(!goal.exhausted(), "新目标不该一上来就耗尽");

        for i in 0..199 {
            goal.consume();
            assert!(!goal.exhausted(), "第 {} 个回合不该耗尽", i + 1);
        }
        assert_eq!(goal.turns(), GOAL_TURN_CAP - 1);

        goal.consume();
        assert_eq!(goal.turns(), GOAL_TURN_CAP);
        assert!(goal.exhausted(), "第 200 个回合必须耗尽预算");
    }

    /// 变异：把上限判断改成 `> NO_PLAN_REMIND_LIMIT` ⇒ 第 6 次仍 `Some`。
    #[test]
    fn plan_remind_caps_at_limit() {
        let mut goal = GoalState::new("拆解需求".into());

        for i in 0..NO_PLAN_REMIND_LIMIT {
            let prefix = goal.plan_remind();
            assert!(prefix.is_some(), "第 {} 次提醒应给文案", i + 1);
        }
        assert_eq!(goal.plan_reminders, NO_PLAN_REMIND_LIMIT);

        assert!(
            goal.plan_remind().is_none(),
            "第 6 次起不再提醒 —— 静默推进，出口是 Esc"
        );
        assert!(goal.plan_remind().is_none(), "提醒一旦封顶就不再恢复");
        assert_eq!(
            goal.plan_reminders, NO_PLAN_REMIND_LIMIT,
            "返回 None 时计数不得再涨"
        );
    }

    /// 投影必须逐字给原文、`turns` 跟着 `consume()` 走、`cap` 是唯一上限。
    #[test]
    fn view_projects_text_turns_cap() {
        let text = "把测试跑绿，并且讲清剩下的未完成项（不要截断这段中文）";
        let mut goal = GoalState::new(text.into());

        let first = goal.view();
        assert_eq!(first.text, text, "投影必须逐字给原文，不截断");
        assert_eq!(first.turns, 0, "初值 0 回合");
        assert_eq!(first.cap, GOAL_TURN_CAP, "上限是唯一真值常量");

        goal.consume();
        goal.consume();
        let after = goal.view();
        assert_eq!(after.turns, 2, "turns 必须随 consume() 增长");
        assert_eq!(after.text, text, "文本不随回合变");
    }

    /// 收卷块必须带着目标原文 —— 收卷回合看不到原话就只能凭记忆汇报。
    #[test]
    fn wrap_up_text_quotes_goal() {
        let text = "把 /goal 的收卷回合接上，并且写清还剩什么没做";
        let goal = GoalState::new(text.into());
        let wrap_up = goal.wrap_up_text();

        assert!(wrap_up.contains(text), "收卷块必须逐字引用目标原文");
        assert!(
            wrap_up.contains("未完成"),
            "收卷块必须要求讲清仍未完成的部分"
        );
        assert!(!wrap_up.contains("200"), "收卷块不得含回合序号 / 上限");
    }
}
