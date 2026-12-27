# 0097 — `/cd` 切工作区：用户侧斜杠命令，复用整体重建

## Status

accepted（2026-10-14）

## 背景

会话内换工作区此前只有一条路：`/resume` 到记录过那个目录的旧会话（`apply_resumed_workspace`）。
用户在「带着当前上下文跨仓继续」时只能新开会话（丢历史）或退出重启。
`docs/arch/session-cwd-switch/context.md` 已确认：痛点真实、频率低，价值**只在用户侧**。

## 决策

1. **`/cd <dir>` 斜杠命令**（`ys-tui-coding` 命令表 + `Request::SetCwd { path: String }`），
   载荷是用户原话，由 app 侧按**当前工作区**解析与校验。无参打印当前 cwd（本地，不发请求）。
2. **整体重建**：抽出 `install_agent(...)` 供 `/resume` 与 `/cd` 共用 —— `fold_plugins` →
   `build_role_with_plugins` → 换 `agent` / `subagent` / `exec` → 设 `config.cwd`。
   `exec` 必须跟着换（沙箱写根绑工作区）。
3. **`WorktreeHandle` 照记**：目标等于 `default_workspace` ⇒ `None`，否则
   `Some(WorktreeBinding::from_path(target))` —— 它同时喂退出行与回合末 `SessionMeta.workspace`。
4. **`/cd` 成功前把旧 cwd 钉进空的 `SessionMeta.cwd`**：`finalize_turn_meta` 用 `config.cwd` 填该字段
   （只在空时写），若不先钉，`/cd` 后的首个回合就会把新目录写进去，与「`cwd` 是启动归属目录、
   读取方绝不可据它切工作区」（`crates/ys-session/src/meta.rs:51-52`）冲突。
5. **不做**：skill 目录重扫（与 `/resume` 同）、在飞子 agent/后台命令的迁移或终止、`~` 展开、
   任何模型侧形式（`bash` 的 `cwd` 参数、持久 shell）。

## 后果

- 新增两个概念（`Request::SetCwd`、`/cd`）与一个共用助手 `install_agent`。
- 已知限制：`/cd` 到另一仓后，新仓的 `.yushan/skills` / `.yushan/agents` 不可见（`Catalogue` 启动期冻结）。
- 退出行的 `worktree: <name>` 对普通目录也照样打印（`WorktreeBinding` 只是名字与路径）。
- `meta.cwd` 的语义不变（仍是启动归属目录），但多了一个「`/cd` 前先落盘」的写点。
