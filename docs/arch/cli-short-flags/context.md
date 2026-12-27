# ys-agent CLI 选项简写 — 架构上下文

## 概述

为 `ys-agent` 现有的长命令行选项提供短别名，减少手打量；不改动解析语义、模式判定与既有长名的行为契约。

## 现有架构

### 模块边界

- `apps/ys-agent/src/main.rs`：`parse_args` / `scan_flags` / `FLAG_TABLE` / `flag_names` / `parse_task_args` / `parse_init_args` / `parse_worktree` / `parse_mode_tail` / `merge_flags`，是 CLI 参数解析的单一真值所在。
- `apps/ys-agent/src/help.rs`：`HELP_TEXT` 静态常量 + `help_text()`，拼出 `--help` 全文（用法 / 公共 flag / 配置 / TUI 斜杠命令 / 示例）；`--help` / `-h` / `help` 三种触发都走这里。
- `apps/ys-agent/README.md`：`CLI 参数` 节与 `worktree 子命令` 节是面向用户的参数文档。
- `apps/ys-agent/tests/help_cli.rs`、`config_cli.rs`、`init_cli.rs`、`debug_log.rs`、`session_cli.rs`、`worktree_cli.rs` 等：以真二进制或 `parse_args` 验证参数行为。
- `docs/design-final/coding-agent-tui.md`、`docs/design-final/worktree.md`、`docs/design-final/session-default-new.md`：as-built 设计对账点；`docs/reports/2026-12-22-cli-flag-parse-report.md` 记录了上一轮表驱动重构的验收合同。

### 核心抽象

- `FLAG_TABLE: &[FlagSpec]`（`main.rs`）：每个公共 flag 一行，`name` / `value` 占位符 / `apply: fn(&mut Flags, Option<&str>)` / `takes_value`。四个入口（首部、`-p`/`--json`、`init`、`worktree create|attach`）共用 `scan_flags` 表驱动循环；新增 flag 只加一行。
- `Flags` / `Args` / `Mode` / `Resume`：`scan_flags` 产出 `Flags`，`merge_flags` 合并首部与模式 flag（后者 last-wins，布尔取或），最终进 `Args`。
- `--resume` 是表中唯一特例：值可选且是否吃下一个 token 取决于 `resume_takes_trailing`（首部无论后面有无文本都吃，`-p` 尾部必须留出任务文本）；裸 `--resume` = `Resume::Pick`，`--resume <id>` = `Resume::Id`。
- 模式与子命令 flag：`-p` / `--json` / `--resume [<id>]` / `--help` | `-h` | `help` / `--version` / `--` / `worktree <动词>` / `init`。`-h` 已是 `--help` 的别名，`--version` 明确无 `-V` 别名。

### 关键数据流

1. `parse_args(argv)` → `scan_flags(argv, false)` 剥离首部公共 flag → 按第一个非 flag token 分派模式或子命令。
2. `-p` / `--json` → `parse_task_args` → `scan_flags(tail, true)` 剥离模式后的 flag 区 → 剩余 token 拼成任务文本；任务文本一旦开始就不再剥离。
3. `init` → `parse_init_args` → `scan_flags(rest, true)`，不接受任务文本。
4. `worktree create|attach` → `parse_mode_tail` → `scan_flags`，交互式 flag 之后不能再跟任务文本；`worktree list|remove` 不走 `scan_flags`。
5. `scan_flags` 内统一处理 `--` 终止符、`--name=value` 拒绝（`--config=...` / `--resume=<id>` 均报「改为空格形态」）与必填值缺值报错；报错文案的可用清单由 `flag_names()` 从 `FLAG_TABLE` 派生。

### 外部依赖

| 依赖 | 用途 | 版本 | 备注 |
|---|---|---|---|
| 无新增依赖 | 解析为纯 std 字符串处理 | — | 未引入 clap 等参数库，保持表驱动单一真值 |

## 约束

- 技术：`FLAG_TABLE` 仍是唯一真值；简写不能另起一套解析分支，否则四个入口会再次分叉（见 `docs/reports/2026-12-22-cli-flag-parse-report.md` 的根因）。
- 技术：`--help` 总行数有测试护栏（`help_cli.rs` 断言 40..=120 行）；`help.rs` 中 `--config <path>`、`--channel <name>`、`--model <name>` 等字面串被测试逐项断言。
- 技术：函数长度 lint（≤100 代码行）与函数名 lint（非测试 fn ≤32 字符）对 `main.rs` 生效；`./scripts/par-test.sh` 是全量测试唯一入口。
- 性能：无影响（启动期一次性解析）。
- 演进：长名、位置规则、`--` 语义、`--name=value` 拒绝、`--stats` 仅 `-p`/`--json`、`--resume` 首部/尾部取值差异均需保持向后兼容；`ys-weixin-channel` 等外部调用方使用长名，不能破坏。
- 组织：单仓维护，改动集中在 `apps/ys-agent` 与少量 as-built 文档；注释最多一行、文档与讨论用中文。

## 需求范围

### 范围内（已确认方案）

- 给公共 flag 与模式 flag 增加单字母短别名，使手打更短；长名继续完全有效，二者语义等价。

| 短名 | 长名 | 备注 |
|---|---|---|
| `-j` | `--json` | 与 `-p` 对仗，模式 flag |
| `-r` | `--resume [<id>]` | 沿用值可选与首部/尾部取值差异 |
| `-c` | `--config <path>` | |
| `-m` | `--model <name>` | |
| `-s` | `--stats` | 仅 `-p` / `-j` 的 flag 区有效 |
| `-n` | `--no-sandbox` | |
| `-d` | `--debug` | |
| `-a` | `--agent <name>` | |

- 不设简写：`--channel <name>`（与 `-c` 只差大小写、手打少）、`--version`（保留无 `-V` 别名契约）、`--help`（已有 `-h`）。
- 不支持 Unix 组合短 flag（`-ds`）与紧贴值（`-c/path`）；值一律空格分隔；短名同样拒绝 `=` 形态。
- `worktree` 子命令增加纯别名（只做名字映射，不改行为）：

| 别名 | 规范名 |
|---|---|
| `wt` | `worktree` |
| `c` | `create` |
| `a` | `attach` |
| `l` | `list` |
| `rm` | `remove` |

- 长短名、长短动词可任意混用；动词先规范化成长名再走原解析路径，报错文案、帮助与 README 只呈现一套规范名称。
- `FLAG_TABLE` / `flag_names()` / 报错文案 / `--help` / `README.md` 同步体现短名与 `wt` 别名。
- 补充解析测试与帮助文案测试，覆盖四个入口的短名、别名与既有长名回归。

### 范围外（明确不做的）

- 不引入第三方 CLI 解析库，不重写 `scan_flags` 的状态机。
- 不改变模式判定、`--` 终止语义、`--name=value` 拒绝策略、`--stats` 模式限制、`--resume` 取值差异。
- 不改 `worktree` 动词、`init` 行为、`config.toml` 格式或 `YUSHAN_*` 环境变量策略。

### 关键场景

- 场景 1：`ys-agent -p -s -m deepseek-chat "任务"` —— 短名与长名混用、顺序无关，与长名形态解析结果逐字段一致。
- 场景 2：`ys-agent --config /tmp/x/config.toml -c /tmp/y/config.toml -j "任务"` —— 长短名同指一个字段时 last-wins。
- 场景 3：`ys-agent -p -s -- --stats` —— 短名在 flag 区生效，`--` 后文本逐字保留。
- 场景 4：`ys-agent init -c /tmp/x/config.toml`、`ys-agent wt a feat-a -n -d` —— 四个入口短名同权，子命令别名与长动词混用。
- 场景 5：`ys-agent wt l`、`ys-agent wt rm feat-a`、`ys-agent wt c -p "任务"` —— 别名与原形态逐字段一致。
- 场景 6：`ys-agent --help` 与 `README.md` 能一眼查到每个短名对应的长名及 `wt` 别名。

## 未澄清问题

无（方案已确认，见「范围内」）。

## 后续建议

- 用 `arch-design` 复核已确认方案（本次用户已直接定案，可跳过）。
- 实现按 `sequential-workflow` 推进；验收以 `./scripts/par-test.sh` 与 `python3 scripts/lint-fn-length.py` 为准，并按需对 `scan_flags` 做变异验证（`scripts/mutation.py`）。
