# docs-groom 首轮：废弃文档清算（批 A）— 报告

> 日期：2026-12-22 ｜ 前一轮基线 `0b54a1a`
> 工具：`~/.yushan/skills/docs-groom/scripts/scan_docs.py`（实装于 JackCC/claude/skills，软链进 `~/.yushan/skills/`）
> 范围：**批 A**（废弃文档清算）+ **批 B**（状态翻转 / 编号 / 计划归档 / 悬空引用 / 陈旧断言）皆已完成。
> 闭环：`scan_docs.py --root . --check` → 0 条，exit 0。

## 1. 删掉的 8 个文件（3,035 行）

| 文件 | 行数 | 处置依据 |
|---|---|---|
| `docs/arch/plan-mode/context.md` | 532 | 方向被 ADR-0085 取代（只读规划改走内置主 agent `plan`） |
| `docs/arch/plan-mode/design.md` | 826 | 同上 |
| `docs/arch/tui-stack-revisit/analysis.md` | 201 | 行式 REPL 方向未采纳（实际仍是 ratatui） |
| `docs/arch/tui-stack-revisit/design.md` | 233 | 同上 |
| `docs/arch/tui-pi-codewhale-borrow/design.md` | 386 | 建立在「行式 REPL + 不自绘」的作废前提上 |
| `docs/arch/coding-agent-tui/tui-repl-context.md` | 639 | 已作废前身（结论已并入 `coding-agent-tui/design.md` 与 `design-final`） |
| `docs/arch/commands/adr-command-architecture.md` | 56 | 过期稿（`worktree/context.md` 自己说它过期） |
| `docs/arch/task-latency-optimization/adr-latency-levers.md` | 162 | `docs/adr/0062` 的同源旧副本（0 带行号引用） |

## 2. 消解的入站引用（22 个文件，53 处增、3,118 处删含删除文件）

按合计四类动作：

| 动作 | 文件 | 说明 |
|---|---|---|
| 直接删引用 | `docs/arch/worktree/context.md`、`docs/adr/0062-task-latency-levers.md`、`docs/arch/task-latency-optimization/review.md`、`docs/arch/coding-agent-tui/design.md`、`docs/design-final/coding-agent-tui.md`、`docs/adr/0025-hide-inline-thinking-tags.md`、`docs/arch/hide-inline-thinking/context.md` | 删掉指向被删文档的行/链接 |
| 改指向 | `docs/arch/task-latency-optimization/design.md` | 决策记录指向 `docs/adr/0062`（原来指向本目录的 `adr-latency-levers.md`） |
| 自证化（删出处、留结论） | `docs/adr/0080-seabox-feature-isolation.md`、`docs/arch/seabox-feature-isolation/{context,design,review}.md` | 11 处「plan-mode 决策 5/6 已定/已禁」改成自证理由（「本仓只消费 seabox、不定义沙箱抽象层」「硬约束禁止跨动态库边界传 trait object」）——**结论仍成立**，只是不再指向被废文档 |
| 去路径 / 去出处（旧立场） | `docs/adr/0030-tui-markdown-render.md`、`docs/arch/tui-markdown-render/{context,design}.md`、`docs/adr/0085-builtin-plan-agent.md`、`docs/arch/main-agent-presets/{context,design}.md`、`docs/arch/input-history/context.md`、`docs/arch/skills/context.md`、`docs/arch/skills-and-compaction/context.md`、`docs/arch/per-turn-model-switch/context.md` | 删掉被推翻立场的出处（3 处「已砍」文档、`tui-repl-context:266-296` 等），保留结论本身 |

**另外**：`docs/adr/0063-plan-mode.md` Status 改 `superseded by ADR-0085（2026-12-22）` + 首行补「仅作决策沿革留档」；
它的两条 `docs/arch/plan-mode/*.md` 指针删掉。

## 3. 白名单（命中但**不改**，5 处）

| 位置 | 为什么不改 |
|---|---|
| `docs/design-plans/completed/2026-10-10-tui-markdown-render.md:204-205` | 已归档计划 —— 记录的是**当时**的事实 |
| `docs/design-plans/completed/2026-09-21-skills.md:42` | 同上 |
| `docs/design-plans/completed/2026-10-29-task-latency-optimization.md:4,123` | 同上 |
| `docs/arch/hooks-and-plugins/notes.md:29,48` 的 `plan-mode` | 那是 **pi 的扩展名**，不是本仓文档 |

## 4. 复验实测

```
$ python3 ~/.yushan/skills/docs-groom/scripts/scan_docs.py --root . --check
# docs-groom 扫描结果（0 条）
```
exit 0（F1/F2/F3/F4/F5/F6/F7/F8 全为 0）。

```
$ bash scripts/doc-consistency.sh
doc-consistency: OK
```

批 A 的 `rg` 校验：删除的 6 份文档名在 `docs/` 里只剩已完成计划（白名单）里的引用。

## 5. 批 B（本轮执行）

| 类 | 起始 | 现状 | 动作 |
|---|---|---|---|
| F1 状态缺失 | 5 | 0 | `adr/0001–0004` 补 `## Status`；`arch/tui-redraw-residual/adr-tui-turn-heartbeat.md` 补状态 |
| F2 假 proposed | 19 | 0 | `0010/0034/0046/0048/0060/0061/0062/0075/0085/0087` + 本地 ADR（`headless-worker`、`tui-resident-status`、`tui-status-display`、`turn-output-and-feedback`、`turn-reliability-and-lean-context`、`weixin-channel`）→ 改 accepted / accepted (partial) |
| F3 应 superseded | 17 | 0 | 多为「某条决策被后续 ADR 改写」，给 10 份加 `> 局部修订：…` 注；其余已自标 |
| F5 悬空引用 | 43 | 0 | 路径层级修正（`../../adr/` → `../adr/` 等）；归档计划路径补 `completed/`；11 处 `docs/TODO.md:NNN` 行号引用去掉行号 |
| F6 编号冲突 | 15 | 0 | 新建 `docs/adr/README.md`（记缺号 0005/0006/0023、0064 共用编号、本地 ADR 体例）；两份 0064 首行互标；`adr-001-headless-worker-contract.md` 去掉撞号的 `001` |
| F7 计划未归档 | 7 | 0 | 7 份已完成的 `design-plans` / `exec-plans` `git mv` 到 `completed/` |
| F8 陈旧断言 | 27 | 0 | 改掉 13 处确实已落地的（ToolPlugin / TodoStore / BackTab / follow_up / context_window / StopReason 六态 / ADR-0017）；其余为同名不同物或评审快照，属误报 |

`docs/TODO.md`（空台账）→ 加「已退役（2026-12-22）」说明；12 处带行号引用改为
`docs/TODO.md（该台账已退役）`。未完成项指向 `docs/goals.md`。

## 6. 白名单（命中但**不改**）

- `docs/arch/**/review.md`、`docs/reports/**` —— 评审/调研快照，记录当时事实
- `docs/design-plans/completed/**`、`docs/exec-plans/completed/**` —— 归档快照
- `docs/adr/0089-memory-footprint-single-copy.md` —— **真 proposed**（状态行明写「待实现」）
- `docs/arch/coding-agent-tui/review.md:5` —— 评审快照引用了从未存在的 `tui-repl/context.md`
- `docs/arch/hooks-and-plugins/notes.md` 的 `plan-mode` —— 是 pi 的扩展名，不是本仓文档

## 7. 扫描器改进（随本轮一起）

修了 `scan_docs.py` 的多处误报/漏报：
- 状态行只认行首的 `**状态**：`；`normalize()` 以**行首**状态词为准（避免「accepted · 原 proposed」被带偏）
- F8 只认**定义点**（`struct/enum/fn/const/type`），并只看贴近断言（±40 字符）的符号 —— 排除同名不同物
- 跳过 README/评审快照/已自标「局部修订」「待实现」的文档
- 跳过代码注释里的提及与脚本字符串字面量（`swiftc`/`StallTracker` 只出现在注释/变异测试文案里）
- `code_blob` / `code_symbols` 去注释；`resolve()` 正确按仓库根解 `docs/…` 与相对层级
