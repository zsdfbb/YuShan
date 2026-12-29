//! `--help` 文案：静态四段（用法 / flag / 环境变量 / 示例）留常量，TUI 斜杠命令段由命令表生成。

/// 静态四段 + 命令段的插入点（命令段内容由 [`help_text`] 从命令表生成填入）。
const HELP_TEXT: &str = r#"ys-agent —— 轻量、组件化的 Agent 运行时

用法：
  ys-agent                       启动交互式 TUI（默认）
  ys-agent -p <任务>              单次 print 模式（整回合跑完才输出正文）
  ys-agent -j <任务>              JSON 事件模式（`--json` 的简写，逐行 Envelope）
  ys-agent --json <任务>          JSON 事件模式（逐行 Envelope）
  ys-agent --resume [<id>]        恢复既有会话（默认新会话；裸 --resume 列出候选并选择，
                                        --resume <id> 指定会话 id 或文件路径；简写 -r）
  ys-agent worktree <动词> …      create [name] | attach [name] | list | remove <name> [--force]
                                        简写：wt c|a|l|rm；长短可混用
                                        create / attach 可带 -p / -j / -r；
                                        remove --force 显式丢弃未提交改动（分支仍保留）；
                                        create 建完树即以新树为工作区启动
                                        `ys-agent worktree --help` 看子命令帮助
  ys-agent session [list]         列出会话（每行 `<id>\t<标题>`，新的在前）；id 可直接给 --resume
                                        短名：s（`ys-agent s` 等价 `ys-agent session`）
                                        `ys-agent session --help` 看子命令帮助
  ys-agent init                  生成 / 补齐 config.toml（只补缺失键，不覆盖已有值）
  ys-agent init --help           打印 init 子命令帮助后退出
  ys-agent --help | -h | help     打印本帮助后退出（不读凭证、不建运行时）
  ys-agent --version              打印版本后退出

公共 flag：
  -c, --config <path> 指定配置文件（默认 ~/.yushan/config.toml）；其余落点随它的父目录派生
      --channel <name> 会话所属信道（由外部通道如 weixin 桥传入）
  -m, --model <name>  模型名（压过配置与会话 meta）
  -d, --debug         结构化执行日志（压过 [logging].debug）
  -n, --no-sandbox    关闭命令沙箱（压过配置的 sandbox 键，优先级最高）
  -r, --resume [<id>] 恢复既有会话；空格形态 <id>，`--resume=<id>` / `-r=<id>` 已移除
  -s, --stats         把背压统计摘要写到 stderr（仅 `-p` / `-j` 的 flag 区）
  -a, --agent <name>  启动期指定角色（压过会话 meta，不写回 meta）
  -h                  `--help` 的别名
  --version           打印版本后退出（不读凭证、不建运行时）
  --                  终止 flag 解析：其后的全部 token 逐字当任务文本，本身不进文本。
                      只在 -p / -j 的 flag 区（含 worktree create|attach 带二者的 flag 区）
                      生效；worktree 的名字参数位置不接受 --

配置：~/.yushan/config.toml（TOML；`--config` 可换路径；旧 config.json 首次启动自动迁移）
  [providers.<name>]   api_base / api_key / model（凭证；`/login` 写入）
  [websearch]          tavily_key / yuanbao_key / deepseek_key
                       （各自配置才进链；`/login` 选搜索后端即可配置并热生效）
                       tavily_monthly_limit / yuanbao_monthly_limit / deepseek_monthly_limit
                       （缺省 1000 / 0 / 0；0 = 不限；yuanbao 免费 2000 次后 4 元/1000 次，deepseek 5 元/1000 次；UTC 自然月；月度用量存同目录 websearch-quota.json）
  [paths]              logs / sessions / fetched / bg / subagents / worktrees（绝对路径才收）
  [logging]            debug（默认 true）/ debug_args（none|head|full，默认 head）
  [runtime]            channel_capacity / worker_threads / result_budget_bytes
  顶层键：model / reasoning_effort / sandbox / sandbox_credential_paths / max_rounds / max_turn_duration_secs /
          context_cap_tokens / batch_nudge_at_tool_calls / soft_round_advice_at /
          stream_interrupt_retries / follow_up_on_commit / memory
  [context_window] / [compaction] / [model_retry] / [model_timeout]
  未知段与注释原样保留；状态与主题另存 ~/.yushan/state.toml（`--config` 时同目录）。
  运行 `ys-agent init` 可按注释逐项写出可配置项（已配置的值不会被覆盖）。
TUI 斜杠命令：

示例：
  ys-agent -p "解释这个仓库的架构"
  ys-agent --json --stats "跑一遍测试"
  ys-agent --resume 2026-10-07-abc"#;

/// `worktree` 子命令帮助：动词、简写、形态与公共 flag 同权。
const WORKTREE_HELP_TEXT: &str = r#"ys-agent worktree —— 管理 git worktree 并以其为工作区启动

用法：
  ys-agent worktree create [name]  建树并以新树为工作区启动（省略 name 自动生成）
  ys-agent worktree attach [name]  在既有树里启动（省略 name 列表选取）
  ys-agent worktree list           列出受管工作树
  ys-agent worktree remove <name>  删树（留分支，脏则拒删）
  ys-agent worktree help           打印本帮助后退出

  `worktree` 可简写为 `wt`，动词简写：c / a / l / rm；长短可混用。
  create / attach 的名字可省（首 token 以 `-` 开头即视为无名），之后可带
  -p / -j / -r 与公共 flag；list / remove 不接受额外参数。
  `--help` / `-h` / `help` 在子命令名之后、动词之前，或动词之后均可打印本帮助。

公共 flag：
"#;

/// `session` 子命令帮助。
const SESSION_HELP_TEXT: &str = r#"ys-agent session —— 只读列出会话（id + 标题）

用法：
  ys-agent session [list]          列出会话：每行 `<id>\t<标题>`，按最近活动倒序
                                   id 即会话文件名 stem，可直接用于 `--resume <id>`
                                   `session` 可简写为 `s`（`ys-agent s` = `ys-agent session`）
  ys-agent session --help | -h | help   打印本帮助后退出

  清单走 stdout，会话目录与空列表提示走 stderr。不读凭证、不建 runtime、不启动 TUI。

公共 flag：
"#;

/// `init` 子命令帮助。
const INIT_HELP_TEXT: &str = r#"ys-agent init —— 生成 / 补齐 config.toml（只补缺失键，不覆盖已有值）

用法：
  ys-agent init [--config <path>]
  ys-agent init --help | -h | help   打印本帮助后退出

公共 flag：
"#;

/// 子命令帮助全文：对应子命令的用法 + 顶层公共 flag 段（保证与顶层帮助同源）。
pub fn subcommand_help_text(subcommand: &str) -> String {
    let (_, common) = HELP_TEXT
        .split_once("公共 flag：\n")
        .expect("静态部分必须留公共 flag 段");
    let (common, _) = common
        .split_once("配置：")
        .expect("公共 flag 段必须以配置段收尾");
    let head = match subcommand {
        "worktree" => WORKTREE_HELP_TEXT,
        "init" => INIT_HELP_TEXT,
        "session" => SESSION_HELP_TEXT,
        _ => return help_text(),
    };
    format!("{head}{common}").trim_end().to_owned()
}

/// 帮助文档全文：静态四段 + **生成**的 TUI 斜杠命令段（插在环境变量之后）。
pub fn help_text() -> String {
    const MARKER: &str = "TUI 斜杠命令：\n";
    const HEAD: &str = "  以下斜杠命令仅在交互式 TUI 内可用，入口：先启动 TUI 然后输入 /。\n\n";

    let (before, after) = HELP_TEXT
        .split_once(MARKER)
        .expect("静态部分必须留命令段的插入点");
    // 命令表每行自带尾换行 ⇒ 先 `trim_end` 再补一个换行 + 空行，免得拼出破坏段落的游离行。
    format!(
        "{before}{MARKER}{HEAD}{}\n\n{}",
        ys_tui_coding::command_list_text().trim_end(),
        after.trim_start_matches('\n')
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn help_text_has_no_trailing_newline_and_documents_debug_default() {
        let text = help_text();
        assert!(!text.ends_with('\n'), "`println!` 负责唯一的尾换行");
        assert!(text.contains("[logging]"));
        assert!(text.contains("--config <path>"));

        let rendered = format!("{text}\n");
        assert!(rendered.ends_with('\n'));
        assert!(!rendered.ends_with("\n\n"), "help stdout 不得有双尾换行");
    }

    /// 变异：把 `MARKER` 里的 `\n` 删掉 ⇒ 命令段与上一段粘连。
    #[test]
    fn help_text_embeds_command_list_verbatim() {
        let text = help_text();
        let generated = ys_tui_coding::command_list_text();
        assert!(
            text.contains(&generated),
            "命令段未被原样嵌入：\n期望包含：\n{generated}\n实得：\n{text}"
        );
        // 每条命令的 `arg_hint` 与描述都来自命令表 ⇒ 抽查三处曾经漂移的位置。
        for needle in [
            "/clear  ",
            "清空对话上下文并清屏",
            "/loop [now] <间隔> <提示词> | off",
            "定时唤醒",
        ] {
            assert!(text.contains(needle), "缺 {needle:?}：\n{text}");
        }
    }
}
