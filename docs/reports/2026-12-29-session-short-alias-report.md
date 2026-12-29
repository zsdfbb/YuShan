# `session` 短名 `s` 修改报告

## 验收合同

> quick 方案，无 design-plan；合同来自本轮需求「需要提供 session 的短命令，类似 worktree」，
> 参照既有 `worktree` 的 `wt` 别名。

| # | 条款 | 验收方法 | 优先级 |
|---|---|---|---|
| A1 | `s` 是纯别名：`ys-agent s` / `s list` / `s --help` 与长形态解析结果逐字段一致 | `cargo test -p ys-agent --bin ys-agent parse_session_short_alias` — 1 passed | 必测 |
| A2 | 子进程层逐字节等价（stdout / stderr / 退出码），含 help 形态 | `cargo test -p ys-agent --test session_list_cli` — 7 passed | 必测 |
| A3 | `-s`（带横哨）仍是 `--stats`，与裸词 `s` 不冲突 | 同 A1（单测断言报错含 `-p / -j`） | 必测 |
| A4 | 短名不吞错：`s explode` / `s list extra` 仍报错 | 同 A1 | 必测 |
| A5 | 顶层帮助与 session 子命令帮助都提到短名 | 同 A2（`help_covers_the_session_subcommand`） | 必测 |
| G1 | 护栏：既有 889 条 bin 单测、`help_cli` 8 条、`resume_cli` 2 条不变 | 全量 `par-test.sh` | 必测 |

## 变更摘要

`parse_args` 的子命令 match 加一个臂：`"session" | "s" => parse_session_args(...)`，
与 `"worktree" | "wt"` 同形。`parse_session_args` 仍是唯一实现 ⇒ `s` 自动继承动词省略、
`--help` / `-h` / `help`、未知动词报错、多余参数报错、`--stats` 拒绝、公共 flag 前后置等全部行为。

- 5 个文件（4 改 + 1 文档改），净增约 60 行（主要是测试）。
- 新增单测 1 条（`parse_session_short_alias_matches_long_forms`）；`session_list_cli.rs` 两个用例内加断言组。

## 执行效率度量

```
- 单元数 N = 1 ; 单元平均文件数 = 5 ; 单元平均墙钟 ≈ 25 min
- subagent 调用总数 = 1 （impl 0 — 单单元由 orchestrator 直接实现；deep review 1）
- 判据: N = 1 ≤ 6 → 未触发「拆分过细」
```

| 单元 | review 档 | 轮次 | 结果 |
|------|-----------|------|------|
| U1 `s` 短名 | deep | 1 | ✅ 通过（0 P0 / 0 P1；2 条 P2 + 5 条 P3，已处理 P2 与两条 P3） |

- **基线 ref**: `556b85a7f45abb85b7958007c3df96cc1cd8fce3`（备份分支 `sw-backup/session-short-alias`；
  该基线把上一轮未提交的 session 子命令改动一并入了基线 commit，还原点 `3d2536a`）
- **subagent 中断**: 0 次

## 文件变更清单

| 操作 | 文件 | 说明 |
|------|------|------|
| M | `apps/ys-agent/src/main.rs` | `parse_args` 的 `"session" \| "s"` 臂；未知参数文案补 `worktree\|wt` / `session\|s`；新增单测 |
| M | `apps/ys-agent/src/help.rs` | 顶层帮助 + `SESSION_HELP_TEXT` 各一行短名说明 |
| M | `apps/ys-agent/README.md` | CLI 参数两行改 `s\|session`；已知子命令清单补 `s`；session 一节加短名条目 |
| M | `apps/ys-agent/tests/session_list_cli.rs` | N1 加短名↔长形态逐字节等价 4 组；N5 加「帮助要提短名」两处断言 |
| M | `docs/design-final/session-list-cli.md` | 形态表补短名与别名边界；落点节说明别名实现 |

## 独立 review 结论与处置

判定**通过**（0 P0 / 0 P1）。reviewer 实跑 3 套测试（889 / 7 / 8）、真实二进制 20 余组短名↔长形态
逐字节对比、5 次变异（删别名 / `s` 走 Interactive / 摘 `-s` 表项 / `s` 丢弃参数 / 强制 Interactive）
全部能红。review 提出的问题与处置：

| 级别 | 问题 | 处置 |
|---|---|---|
| P2 | `main.rs:550-551` 的 `parse_session_args` doc 注释从 1 行变 2 行，违反「注释最多一行」 | 合并回 1 行 |
| P2 | as-built 在审查进行中被写入（计划外范围） | 确认为本轮有意产物（Phase 4 要求），内容与实现一致 |
| P3 | `--config` 那条测试对超出 fmt 行宽 | 折行 |
| P3 | README 参数行 `session --help` 未体现 `s` | 改 `s\|session --help` |
| P3 | as-built「帮助与 README 三处同步」处数含糊 | 改「帮助两处、README 三处」 |
| P3 | 子进程层错误路径只有长形态用例 | 单测已覆盖 `is_err`（`s explode` / `s list extra`），reviewer 变异 C2 验证能红；不改 |

## 测试结果

| 类型 | 命令 | 结果 |
|------|------|------|
| 单测（含新别名等价） | `cargo test -p ys-agent --bin ys-agent` | ✅ 889 passed |
| e2e | `cargo test -p ys-agent --test session_list_cli` | ✅ 7 passed |
| 全量 | `./scripts/par-test.sh --no-lint --jobs 2` | ✅ 75 个测试二进制全过 |
| 注释审计 | `python3 scripts/audit.py comments` | 本轮未新增违规块（新注释各 1 行） |

## 变异验证（orchestrator 自做 + review 复跑）

| 变异 | 期望红的用例 | 实测 |
|---|---|---|
| 删掉 `\| "s"`（回到只 `"session"`） | bin 单测 + `lists_sessions_newest_first_on_stdout` | ✅ 两处红（review 也复跑） |
| `"s"` 臂返回 `new_interactive()` | 同上 | ✅ 两处红 |
| `s` 单独成臂、丢弃 `rest[1..]` | 单测 `is_err` 两组 + N1 | ✅ 红 |
| 摘掉 `FLAG_TABLE` 的 `-s` | 单测（`-s` 不再报 `-p / -j`） | ✅ 红（连带两条既有单测） |
| 删 `SESSION_HELP_TEXT` 的短名行 | `help_covers_the_session_subcommand` | ✅ 红 |
| 删顶层帮助的短名行 | 同上 | ✅ 红 |

## 与设计的偏离 / 后续

- 短名选 `s`（`session` 的首字母），与既有 `wt`（`worktree`）同构；仓库内无其它单字母裸词冲突
  （裸词臂：`help` / `init` / `session` / `s` / `worktree` / `wt` / `-`；`-s` 是 `--stats` 的短名，带横哨不冲突）。
- 未在 `scripts/mutation.py` 登记 `s` 别名的注入点（本轮未改该脚本）。
