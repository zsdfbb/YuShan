# PR 审核工作流 修改报告

## 变更摘要

按 `docs/arch/pr-review-workflow/design.md` 实现：`ys-tool` 的 `WorktreeResolver` trait、`Exec::for_workspace`、`bash` 的可选 `worktree` 入参（每次单造一份 `Exec`、写根 = 该树、不改会话工作区）、`HostWorktrees::resolve`（建树/复用/重建/失败清理）、两个项目级 skill（`pr-review` / `pr-merge`）与两行配套文本。

- 16 个文件（13 改 + 3 新文件 + 1 新目录 `.yushan/skills/`），代码净增约 780 行（其中测试约 380 行）。
- 新增用例 30 条（`bash.rs` 10、`launch.rs` 5、`worktree_resolver.rs` 8、`skills.rs` 1、`pr_workflow_repo_docs.rs` 6）。按新增 `#[test]` / `#[tokio::test]` 计。

## 执行效率度量

```
- 单元数 N = 5 ; 单元平均文件数 = 3.4 ; 单元平均墙钟 = 16 min
- subagent 调用总数 = 8 （impl 4 + deep review 5 ；shallow 单元由 orchestrator 自己跑命令自检，不计入）
- 判据: N = 5 ≤ 6 且 并发利用率 ≈ 0.85 → 未触发「拆分过细」
```

| 单元 | deps | review 档 | 轮次 | 结果 |
|------|------|-----------|------|------|
| U1 `ys-tool` trait + `for_workspace` | — | deep | 1 | ✅ 通过（0 P0/P1，4 条 P2） |
| U2 `bash` 的 `worktree` 入参 + 装配 | U1(hard) | deep | 1 | ✅ 通过（0 P0/P1，4 条 P2） |
| U3 `HostWorktrees::resolve` | U1(soft) | deep | 1 | ✅ 通过（0 P0/P1，1 条 P2 + 5 条 P3） |
| U4 两个 SKILL.md + `.gitignore` + `CONTRIBUTING.md` | — | shallow | 1 | ✅ 通过（orchestrator 自检） |
| U5 skill 机制性质 + 配套文本用例 | U2(soft), U4(hard) | deep | 1 | ✅ 通过（无 P0/P1） |

- **基线 ref**: `027434ff5afd329647df359a7d62332b4b6b6197`（备份分支 `sw-backup/pr-review-workflow`）
- **subagent 中断**: 0 次（一次并发期编译失败发生在 U2 改 `bash.rs` 与 U1/U3 验证重叠时，属正常并发，等 U2 落定后复验通过）
- **基线全量 diff**: 16 个文件，与 exec-plan 的单元文件集一致（另加本报告与两份计划本身），无计划外改动
- **工作区快照 diff**: 见 Phase 5 核对

## 文件变更清单

| 操作 | 文件 | 说明 |
|------|------|------|
| A | `crates/ys-tool/src/worktree.rs` | `WorktreeResolver` trait（单方法、同步、无 IO） |
| M | `crates/ys-tool/src/lib.rs` | `mod worktree;` + `pub use` + object-safety 用例 |
| M | `adapters/tools-basic/src/launch.rs` | `ExecInner` 存 `policy`/`credentials`；`Exec::for_workspace`；5 条用例 |
| M | `adapters/tools-basic/src/bash.rs` | `worktree` 入参（schema + 拆分出 `prepare_worktree` 等）、`WorktreeTarget`/`WorktreePrep`、`combine_notes`、`finish` 收 `exec`/`workspace`；新增 8 条用例 |
| M | `adapters/tools-basic/src/plugin.rs` | `BasicPluginInputs{Owned}.worktrees`；两条 `ORDER_BASH` 构造都带 resolver |
| A | `apps/ys-agent/src/worktree_resolver.rs` | `HostWorktrees` + `impl WorktreeResolver`；8 条用例 |
| M | `apps/ys-agent/src/worktree.rs` | `recreate_on_branch`（不带 `-b`）；`branch_exists` 改 `pub(crate)` |
| M | `apps/ys-agent/src/main.rs` | `mod worktree_resolver;` |
| M | `apps/ys-agent/src/toolset.rs` | `Probe.worktrees`；`flatten_tools` 注入；两个指纹锚更新 |
| M | `apps/ys-agent/src/plugin_assembly.rs` | `BasicPluginInputs` 注入 `probe.worktrees` |
| M | `apps/ys-agent/src/assembly.rs` | 父表 `bash` 原位替换带 `with_worktrees` |
| M | `apps/ys-agent/src/skills.rs` | 只加 1 条用例（M10：`pr-merge` 不进 `catalogue.lines` 但可 `expand_invocation`） |
| A | `apps/ys-agent/tests/pr_workflow_repo_docs.rs` | 6 条纯文本回归（M9 / M10b / `.gitignore` / `CONTRIBUTING.md`） |
| A | `.yushan/skills/pr-review/SKILL.md` | 5 步：取 PR → 需求原文 → 审核 → 快测 → 报告（**不含合入**） |
| A | `.yushan/skills/pr-merge/SKILL.md` | 7 步：确认树 → squash → 再审核 → fix commit → 完整门 → 推送 → 报告；带 `disable-model-invocation: true` |
| M | `.gitignore` | 加 `.yushan/memory/`（ADR-0099 的改口） |
| M | `CONTRIBUTING.md` | 加「一律 squash」与「合入由人发话」两句 |
| M | `docs/arch/pr-review-workflow/design.md` | §3 建树流程图补「陈旧登记」分支；M9 判据收窄为「`command=` 行」 |
| M | `docs/design-plans/2026-12-27-pr-review-workflow.md` | U5 落点从 `pr_workflow_docs.rs` + `pr_workflow_toolset.rs` 改成 `pr_workflow_repo_docs.rs` + `skills.rs`（`ys-agent` 只有 bin 没有 lib ⇒ 集成测试不能 import 内部模块） |
| M | `docs/exec-plans/2026-12-27-pr-review-workflow.md` | 同上；U5 细节 |

## 测试结果

| 类型 | 命令 | 结果 |
|------|------|------|
| 全量 | `./scripts/par-test.sh` | ✅ 74 个测试二进制全过；函数长度 / 函数名 lint 通过 |
| 构建 | `./scripts/cargo-build.sh --tests` | ✅ 退出 0 |
| `ys-tool` 单测 | `cargo test -p ys-tool --lib` | ✅ 93 passed |
| `tools-basic` 单测（全部） | `cargo test -p ys-tools-basic --lib` | ✅ 371 passed |
| `tools-basic` `bash` 过滤 | `cargo test -p ys-tools-basic --lib -- bash` | ✅ 72 passed（既有 62 + 新增 10） |
| `tools-basic` 关沙箱 | `cargo test -p ys-tools-basic --no-default-features --lib` | ✅ 编得过（`bash` 59 passed） |
| `ys-agent` `toolset` | `cargo test -p ys-agent --bin ys-agent -- toolset` | ✅ 30 passed（父表 18 / 子表 11 / 指纹锚） |
| `ys-agent` `assembly` | `cargo test -p ys-agent --bin ys-agent -- assembly` | ✅ 27 passed |
| `ys-agent` `worktree_resolver` | `cargo test -p ys-agent --bin ys-agent -- worktree_resolver` | ✅ 8 passed |
| `ys-agent` `worktree` | `cargo test -p ys-agent --bin ys-agent -- worktree` | ✅ 25 passed |
| `ys-agent` `skills` | `cargo test -p ys-agent --bin ys-agent -- skills` | ✅ 45 passed（含新那 1 条） |
| `ys-agent` `worktree` CLI | `cargo test -p ys-agent --test worktree_cli` | ✅ 20 passed |
| 仓库文本回归 | `cargo test -p ys-agent --test pr_workflow_repo_docs` | ✅ 6 passed |
| lint | `python3 scripts/lint-fn-length.py` / `lint-fn-name.py` | ✅ 无违例 |

## 变异验证（实现者 + review 各自复跑，均被测试抓住）

| 变异 | 应对用例 | 结果 |
|---|---|---|
| `for_workspace` 把原 workspace 也加进 landlock 规则 | `for_workspace_write_root_excludes_main_repo` | 🔴 变红 |
| 带 `worktree` 的 `SpawnSpec.cwd` 改回 `self.workspace` | `bash_with_worktree_does_not_touch_session_workspace` | 🔴 变红 |
| 分支不对也映射成 `InvalidInput` | `wrong_branch_is_error_result_not_invalid_input` | 🔴 变红 |
| 「分支已存在」那支退回 `create`（带 `-b`） | `recreate_after_tree_removed_with_branch_left`、`stale_registration_is_pruned_and_rebuilt` | 🔴 变红 |
| 去掉「分支不符就硬失败」（登记在就复用） | `existing_tree_wrong_branch_hard_fails` | 🔴 变红 |
| `validate_name` 挪到建树之后 | `invalid_name_rejected_without_side_effects` | 🔴 变红 |
| 删掉 `reuse_or_reject` 的 `is_dir()` 判据（陈旧登记） | `stale_registration_is_pruned_and_rebuilt` | 🔴 变红 |
| 删掉 `recreate_on_branch` 的 prune 重试 | `stale_registration_is_pruned_and_rebuilt` | 🔴 变红 |
| 删掉 `pr-merge/SKILL.md` 的 `disable-model-invocation` | `skills.rs` 的 M10 用例、`pr_workflow_repo_docs` 的 frontmatter 断言 | 🔴 都变红 |
| `combine_notes` 实参对调（P2 修复后新增） | `worktree_note_precedes_cd_strip_note` | 🔴 变红 |
| schema 去掉 `worktree` 字段 | `toolset.rs` 指纹锚（回到旧锚 `0xeb4b7310fa2712c8`） | 🔴 变红 |

## 收尾修复（按三个 deep review 的 P2 提的）

1. **`combine_notes` 实参顺序反了**（U2 review P2-1）：注释说「worktree 在前」，调用点却传成 `(cd_note, worktree_note)`。已修并补 `worktree_note_precedes_cd_strip_note`。
2. **`is_invalid_name_message` 用子串**（U2 review P2-3）：收成前缀 `starts_with("非法的 worktree 名")`（树名会把标记词嵌进别的文案）。两种非法名（`validate_name` 的 `Display` 与 `-x` 拼接句）都以该前缀开头 ⇒ 归类不变。
3. **`for_workspace` 失败静默降级**（U1 review P2-4）：`WorktreeTarget.sandbox_lost` —— 会话有沙箱但派生后没有 ⇒ 注记追加一行「[本树执行器未能重建沙箱 ⇒ 这次调用不受限运行]」。
4. **无沙箱机器上三条 N2 用例静默跳过**（U1 review P2-1）：跳过分支加 `eprintln!`（不动断言）。
5. **design.md §3 缺「陈旧登记」分支**（U3 review P2-1）：已补「是 且 branch 相符但目录不在（陈旧登记）⇒ 不复用，落到重建支」。
6. **design.md M9 判据会自己踩自己**（本轮自检发现）：`pr-review` 正文有 `git merge-base` 与一句「不执行 `git merge` …」，整篇子串判必红 ⇒ 改成按 `command=` 行判。

**未采纳的 P2/P3**（记录在案，不阻塞）：
- U1 P2-2「写根只等于新树是黑名单式断言，覆盖不了多出别的写根」（要收紧需白名单断言）。
- U1 P2-3「原 `exec` 未被污染、env 沿用的对照偏弱」。
- U2 P2-2「`finish` 新增的 `exec`/`workspace` 接线无专门回归用例」。
- U2 P2-4「沙箱写树用例在无 sandbox 环境 `return`」（与 U1 P2-1 同因，本机有 landlock 实测走过）。
- U3 P3-1 至 P3-5（弱断言、清理失败静默、分支数未断言、计划文字漂移等）。

## 遗留 / 已知

- `cargo clippy --all-targets` 有 6 条**既有**告警（`ys-tui-coding` 2、`app_loop.rs` 2、`main.rs` 2、`assembly.rs` 测试 2），都不在本次改动行上。
- `cargo fmt --check` 全仓有既有分歧（几十个文件），本次只保证改动行与 rustfmt 一致。
- `worktree.rs` 模块头写「全仓仅此模块 spawn git」，实际 `post_turn.rs` 也 spawn（基线既有，未动）。
- `CONTRIBUTING.md` 的两句是新文本，没有实机跑过（纯文本）。
- 未实机跑：macOS 臂（`build_config` 另一套）；`-p` / `--json` 下的完整门路径（文档已标「跑不了，停在第 5 步」）。

## 补记（整体 review 后的第二批修复）

- 新增 2 条用例：`invalid_name_predicate_is_prefix_only`（前缀判据自身有锚，`contains` 回归会红）、
  `worktree_note_reports_lost_sandbox`（`sandbox_lost` 的第二行注记有锚）。
- 两段注记之间改成空行（原来只一个 `\n`）。
- 超时转后台那条路也把注记带上（原来丢 `note`，`sandbox_lost` 的「不受限运行」模型看不见）。
- 补齐 `design.md` 的锚点漂移：`crates/ys-tool/src/lib.rs:29` / `adapters/tools-basic/src/bash.rs:119,609,627,22` /
  `adapters/tools-basic/src/launch.rs:255` / `apps/ys-agent/src/assembly.rs:535` / `apps/ys-agent/src/worktree.rs:383,424`；
  `design.md` §1.1 补「降级要看得见」那段与真实文案。
- `docs/design-final/pr-review-workflow.md` 与两份计划已归档到 `completed/`。
