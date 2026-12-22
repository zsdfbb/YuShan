# CLI flag 解析重构 — 修改报告（2026-12-22）

## 验收合同（Phase 1 测试合同原样誊抄）

新增功能：

- **N1 表驱动单一真值** — `cargo test -p ys-agent parse_flag`；判定：`FLAG_TABLE` 存在，
  表内每个 flag 在首部 / `-p` / `init` / `worktree attach` 四个入口都不被当成「未知参数」；必测
- **N2 报错文案由表生成** — `cargo test -p ys-agent parse_error_lists`；判定：`flag_names()`
  含表内全部 flag 名 + `--resume`，未知参数文案复用它；必测
- **N3 `worktree attach|create` 认全部 flag** — `cargo test -p ys-agent parse_worktree_attach_accepts`；
  判定：`attach <name> --no-sandbox` / `--debug` 被吃下，`--nope` 报未知参数；必测

护栏（防既有行为回归）：

- **N4 既有测试全绿** — `cargo test -p ys-agent`；判定：21 个测试二进制 0 failed；必测
- **N5 `--resume` 位置差异不变** — `parse_resume_matrix_and_flag_order`；首部 `--resume x --debug`
  ⇒ `Resume::Id("x")`，尾部 `-p --resume solo` ⇒ `Resume::Pick`；必测
- **N6 `--` 语义不变** — `double_dash_*` 五条；必测
- **N7 `--stats` 模式限制不变** — `init --stats` / `worktree attach --stats` / 顶层 `--stats` 报错，
  `-p --stats hi` 生效，任务文本里的 `--stats` 不被吃；必测
- **N8 lint / clippy 不新增告警** — `python3 scripts/lint-fn-length.py` + `cargo clippy -p ys-agent --all-targets`；必测

## 结果

| 条目 | 状态 | 证据 |
|---|---|---|
| N1 | ✅ | `parse_flag_table_covers_every_entry_point` 通过 |
| N2 | ✅ | `parse_error_lists_flags_from_the_table` 通过 |
| N3 | ✅ | `parse_worktree_attach_accepts_interactive_flags` 通过 |
| N4 | ✅ | `cargo test -p ys-agent`：**770 passed / 0 failed**（21 个测试二进制） |
| N5 | ✅ | `parse_resume_matrix_and_flag_order` 通过 |
| N6 | ✅ | 五条 `double_dash_*` 通过 |
| N7 | ✅ | `parse_stats_*` / `init --stats` / 顶层 `--stats` 均按预期 |
| N8 | ✅ | 函数长度 lint 通过；clippy 仅剩 2 条存量测试告警（改动前同样存在） |

## 变异验证（2 条，均被抓到）

1. 从 `FLAG_TABLE` 删掉 `--no-sandbox` 一行 → **2 failed**（`parse_flag_table_covers_every_entry_point`、
   `parse_no_sandbox_flag_positions`）。
2. `scan_flags` 忽略 `resume_takes_trailing`（`let eat = next.is_some();`）→ **1 failed**
   （`parse_resume_matrix_and_flag_order`）。

## 改动内容

**根因**：同一个「flag 清单」被复制了三份（`scan_flags` 的 match 分支 / `split_head_flags` 的 match
分支 / `parse_mode_tail` 的白名单），三份必然分叉 —— 上一轮的 bug 就是 worktree 的副本没跟上。

**修复**（`apps/ys-agent/src/main.rs`）：

1. **`FLAG_TABLE` 单一真值**（`main.rs:199`）：`--stats` / `--debug` / `--no-sandbox` / `--config` /
   `--channel` / `--model` / `--agent` 各一行（`name` / `value` 占位符 / `apply` / `takes_value`）。
   新增一个 flag 只加一行，四个入口自动同权。
2. **单一循环 `scan_flags(rest, resume_takes_trailing)`**（`main.rs:258`）：删掉 `split_head_flags`
   整个函数；`--` 终止符、`--name=value` 拒绝、缺值报错都在这一处；`--resume` 是唯一留在表外的
   特例（值可选且取不取看后面还有没有 token），由 `resume_takes_trailing` 表达首部与 `-p` 尾部的
   既有差异。
3. **`parse_mode_tail` 白名单消失**（`main.rs:586`）：改为「先 `scan_flags` 剥离，再按残留判定」——
   零消费 ⇒ 未知参数；残留 ⇒ 不能再跟任务文本；`--stats` ⇒ 模式校验拒。
4. **报错文案由表生成**：`flag_names()`（`main.rs:245`）；三处手写 flag 列表删除；
   `--stats` 的模式拒绝文案统一为常量 `STATS_ONLY_PRINT`。
5. **首位置裸词不再静默降级**（`parse_args` 的 `other` 臂）：`ys-agent whatever` 现在报
   `未知参数：whatever（…）`；单独的 `-` 仍当普通位置参数。

**行为变化**（均已确认）：

- `ys-agent --stats` → `--stats 只对 -p / --json 有意义`（此前是「未知参数：--stats」）。
- `ys-agent whatever` → 报未知参数（此前静默进交互式）。
- `ys-agent --` → 终止符，不再报「未知参数：--」。

**文档同步**：`docs/design-final/coding-agent-tui.md:1270`、`docs/design-final/worktree.md:90`、
`apps/ys-agent/README.md:188,216`。

## 已知未处理

- `worktree remove -p` 仍把 `-p` 当名字（`docs/design-final/worktree.md:118` 已记为已知缺口，不在本次范围）。
- `init` 仍静默接受 `--agent` / `--channel` / `--model` / `--resume`（沿用既有行为，未收紧）。
