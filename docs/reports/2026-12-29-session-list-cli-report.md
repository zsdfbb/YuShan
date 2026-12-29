# `session` 子命令 修改报告

## 验收合同

> quick 方案跳过 Write 阶段，合同原样誊抄自 Phase 1：

| # | 条款 | 验收方法 | 优先级 |
|---|---|---|---|
| N1 | 列出会话：stdout 按 mtime 倒序、`<id>\t<标题>`，裸 `session` 同义 | `cargo test -p ys-agent --test session_list_cli` — 7 passed | 必测 |
| N2 | 空目录 exit 0、stdout 空、stderr 有说明 | 同上 | 必测 |
| N3 | 无凭证可跑、不进入启动 / 模型解析 | 同上 | 必测 |
| N4 | 未知动词 / 多余参数硬失败、不降级成 TUI | 同上 | 必测 |
| N5 | `session --help` exit 0 给子命令帮助；顶层 `--help` 提到该子命令 | 同上 | 必测 |
| N6 | 清单里的 id 可直接给 `--resume <id>`（含反向对照） | 同上 | 必测 |
| N7 | `--config` 父目录派生与 `[paths].sessions` 覆盖都生效 | 同上 | 必测 |
| G1 | 护栏：`help_cli` / `resume_cli` / `session_cli` 仍全绿 | `par-test.sh` 全量 | 必测 |
| G2 | 护栏：未知裸词仍报错、不降级成交互式 | `cargo test -p ys-agent --lib` | 必测 |

## 变更摘要

给 `ys-agent` 加 `session [list]` 子命令：只读列出会话清单（id + 标题），复用
`ys_wiring::sessions::list`，不读凭证、不建 runtime、不进 TUI。

- 4 个文件（3 改 + 1 新测试），净增约 125 行生产代码 + 380 行测试。
- 新增用例 7 条（`tests/session_list_cli.rs`）。

## 执行效率度量

```
- 单元数 N = 1 ; 单元平均文件数 = 4 ; 单元平均墙钟 ≈ 35 min（含 review 后修复轮）
- subagent 调用总数 = 1 （impl 0 — 单单元由 orchestrator 直接实现；deep review 1）
- 判据: N = 1 ≤ 6 → 未触发「拆分过细」
```

| 单元 | review 档 | 轮次 | 结果 |
|------|-----------|------|------|
| U1 `session list` 子命令 | deep | 2（第 1 轮不通过 → 修 3 条 P1 → 复验通过） | ✅ |

- **基线 ref**: `3d2536a04845c4651f401e2a4bca589267977752`（工作区干净，未建备份分支）
- **工作区快照**: 空（基线时无脏文件）
- **subagent 中断**: 0 次

## 文件变更清单

| 操作 | 文件 | 说明 |
|------|------|------|
| M | `apps/ys-agent/src/main.rs` | `Mode::SessionList` / `Mode::SessionHelp`；`parse_session_args`（先剥离 flag 再判动词）；`resolve_early_paths`；`run_session_list`；`print_early_mode` 两分支；`dispatch_mode` 的 unreachable 臂 |
| M | `apps/ys-agent/src/help.rs` | `SESSION_HELP_TEXT` + `subcommand_help_text("session")` + 顶层帮助一行 |
| M | `apps/ys-agent/README.md` | 「session 子命令」一节；CLI 参数表两行；已知子命令清单与 flag 位置规则各补一处 |
| A | `apps/ys-agent/tests/session_list_cli.rs` | 7 条子进程 e2e（N1–N7） |
| A | `docs/design-final/session-list-cli.md` | as-built |

## 第一轮 review（独立 deep，判定不通过）与修复

reviewer 实跑 6 次变异，指出 3 条 P1 / 4 条 P2 / 3 条 P3。已逐条处理：

| # | 问题 | 处置 |
|---|---|---|
| P1-1 | N7 的 `--config` 父目录派生被 `[paths].sessions` 覆盖掩盖（变异 D 实证该用例仍绿） | 拆成三段：只写 `[logging]` 的 alt 配置走父目录派生（三种 flag 位置形态）× 再单独验显式覆盖。复跑变异 ⇒ 该用例红 |
| P1-2 | N3 的 `!stderr.contains("未配置模型")` 恒真（该字面串在 ys-agent 侧不存在） | 改断 `No model configured` 与 `未配置` 两个真实串 |
| P1-3 | `ys-agent session --config <path>` 直接报「未知的 session 动词」，与 README 承诺矛盾 | `parse_session_args` 改为先 `scan_flags` 再判动词（与 `init` 同形），动词后再扫一次 flag；README 补一句规则 |
| P2-4 | README 已知子命令清单漏 `session` | 已补 |
| P2-5 | `merge_flags` 后的 `args.mode = Mode::SessionList` 是死代码 | 删掉，改用 `..new_interactive()` |
| P2-6 | `Mode::SessionList` 不走 `ensure_migrated`，坏配置静默丢弃覆盖 | 抽出 `resolve_early_paths`：迁移 note 与解析失败都走 stderr |
| P2-7 | N5 抓不住「`SESSION_HELP_TEXT` 没接进 `subcommand_help_text`」 | 断言改看子命令帮助独有串 + 与顶层帮助不同 + stderr 为空；变异验证自动红 |
| P3-8/9/10 | 列对齐 / 「最近活动」措辞 / `session list --` 静默成功 | 前两条不改（沿袭现状）；第三条记入 as-built 的已知边界 |

## 测试结果

| 类型 | 命令 | 结果 |
|------|------|------|
| 新用例 | `cargo test -p ys-agent --test session_list_cli` | ✅ 7 passed |
| 相邻护栏 | `cargo test -p ys-agent --test help_cli --test resume_cli --test session_cli` | ✅ 8 + 2 + 9 passed |
| 全量 | `./scripts/par-test.sh --no-lint --jobs 2` | ✅ 75 个测试二进制全过 |
| 函数 lint | 同上（`lint-fn-length` / `lint-fn-name`） | ✅ 通过 |
| 零 warning | `./scripts/par-test.sh --jobs 2` | ⚠️ 本机 `xcrun --show-sdk-path` 因系统资源不足偶发 1 条环境 warning（非本仓源码告警）；首轮全量运行时该门为绿 |

## 变异验证（实现者自做 + review 复跑）

| 变异 | 期望红的用例 | 实测 |
|---|---|---|
| 输出顺序反转（`entries.into_iter().rev()`） | `lists_sessions_newest_first_on_stdout` | ✅ 唯一红 |
| 空目录 exit code 0 → 1 | `empty_session_dir_exits_zero_with_empty_stdout` | ✅ 唯一红 |
| `session` 臂改成 `Mode::Interactive` | 全部 7 条 | ✅ 7 红 |
| `ConfigPaths::resolve` 忽略 `--config` 父目录 | `config_path_and_sessions_override_are_honored` | ✅ 红（修复后） |
| `subcommand_help_text` 去掉 `session` 臂 | `help_covers_the_session_subcommand` | ✅ 红（修复后） |
| `sessions::resolve` 恒 `Err`（reviewer 加做） | `listed_id_is_accepted_by_resume` | ✅ 红 |

## 与设计的偏离 / 后续

- 无设计文档（quick 方案）；行为契约记在 `docs/design-final/session-list-cli.md`。
- 不做全文检索、不做分页过滤 —— 那是 `docs/goals.md` 的「会话检索」待评项，不在本次范围。
