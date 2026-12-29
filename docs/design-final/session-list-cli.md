# `session` 子命令 — As-built

> 性质：**实际建成记录**。走 quick 流程（无 design-plan / exec-plan），
> 报告 `docs/reports/2026-12-29-session-list-cli-report.md`。
> 日期：2026-12-29 ｜ 基线 `3d2536a`。

## 一句话

`ys-agent session [list]` —— 只读列出会话清单（`<id>\t<标题>`，mtime 倒序），
复用 `ys_wiring::sessions::list` 的既有视图，**不读凭证、不建 runtime、不启动 TUI**。

## 落点

```
apps/ys-agent/src/main.rs            Mode::SessionList / SessionHelp；parse_session_args；
                                     resolve_early_paths；run_session_list；print_early_mode 分支
apps/ys-agent/src/help.rs            SESSION_HELP_TEXT + subcommand_help_text("session")；顶层帮助一行
apps/ys-agent/tests/session_list_cli.rs  7 条子进程 e2e（N1–N7）
apps/ys-agent/README.md              「session 子命令」一节 + CLI 参数表两行 + 已知子命令 / flag 规则两处
```

**短名**：`parse_args` 的 `"session" | "s"` 臂（与 `"worktree" | "wt"` 同形，纯别名，不改行为）；
帮助两处（顶层 + `SESSION_HELP_TEXT`）与 README 三处同步。

## 契约（当前行为）

| 方面 | 契约 |
|---|---|
| 形态 | `session [list]`（动词可省）；**短名 `s`** 是纯别名（同 `wt`）；`session --help / -h / help / list --help` |
| 别名边界 | `s` 与 `-s` 不冲突：后者仍是 `--stats`（带横哨）；`s explode` / `s list extra` 仍报错 |
| 输出 | stdout 每行 `<id>\t<标题>`，按文件 mtime 倒序；说明（会话目录 / 空列表）走 stderr |
| 空目录 | exit 0，stdout 为空，stderr 写「没有会话」 |
| 未知动词 / 多余参数 | 非零退出 + stderr 点名参数；不降级成 TUI |
| 落点解析 | `resolve_early_paths`：`--config` 父目录派生 → 旧 json 迁移 → `[paths]` 覆盖；坏配置在 stderr 明说退路 |
| flag 位置 | 公共 flag 可在动词前后（先 `scan_flags` 再判动词），`--stats` 仍只对 `-p` / `-j` 有意义 |
| 早退 | 在 `parse_args` 之后、建 runtime / 读凭证之前；与 `init` / `--help` 同一早退层 |
| id 可续 | 清单里的 id 直接给 `--resume <id>`（同一 `sessions::resolve` 口径） |

## 为什么这么切

- **不复用 TUI 的 `/resume` 浮层**：那是交互式选择器，而这里要的是「不进界面也能看清单」——管道、脚本、终端之外的场景。
- **不新建协议 / 视图字段**：`SessionSummary` 与 `sessions::list` 已经承载 id / 标题 / mtime，零核心 crate 改动。
- **`<id>\t<标题>` 两列**：id 在前且完整（反解与 `--resume` 都以它为准），不引入相对时间格式（本仓无时间依赖库，
  TUI 的相对时间是 `ys-tui-coding` 私有函数）。
- **早退而非走完整启动**：`session` 只读目录，走启动链会读凭证、扫 skill、建 runtime——口令上没必要，也会把 stderr 弄脏。

## 已知边界

- 排序看的是**文件 mtime**（最近写入时间），不是 meta 里的 `created_at`；与 `/resume` 浮层同源。
- 只读首行 meta（封顶 4 KiB），不解析消息体 ⇒ 标题就是 `meta.title`，原会话没写标题则回落 `DEFAULT_TITLE`（「新会话」）。
- 没有分页 / 过滤 / 全文检索（`docs/goals.md` 的「会话检索」仍是待评项，不是本条的范围）。
- `session list --` 静默成功（`scan_flags` 遇 `--` 跳过自身），与 `init` 同一行为，属沿袭。
