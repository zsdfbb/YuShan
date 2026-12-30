# `docs/arch/` — 一个需求一个目录

**一个需求 = 一个目录**。目录名是 slug（日期不进路径，日期写进文件头部）。
探索、设计、计划、执行、落地、报告全部落在同一目录里。

| 文件 | 写什么 | 谁产出 |
|---|---|---|
| `context.md` | 现状与约束（探索期） | `/arch-explore` |
| `design.md` | 需求设计：方案、取舍、接口 | `/arch-design` |
| `review.md` | 设计期质量分析 | `/arch-validate` |
| `design-plan.md` | 设计计划（模块、波及文件、测试合同） | dev-workflow Phase 2 |
| `exec-plan.md` | 执行计划（单元图、deps、验证命令） | dev-workflow Phase 2 |
| `report.md` | 修改报告 | dev-workflow Phase 4 |
| `review-impl*.md` | 执行期 review 报告（按单元） | dev-workflow Phase 3 |
| `final.md` | **落地形态**（as-built，含与设计的分歧） | dev-workflow Phase 4 |
| `note-*.md` | 散落的分析、诊断、对比记录 | 按需 |

**没有 `completed/` 这一层**：目录本身即档案。只有 `context.md` 的目录表示探索完未做，不算错。

## 判据

- 一份新需求 → 新目录，不要往别人的目录里塞。
- **现状真值不在这里**：多个需求的结论上卷到 `docs/design.md`，结构骨架在 `docs/architecture.md`。
  读某个需求的 `final.md` 是读“它当时怎么落地”，不是读“现在长什么样”。
- 横切全仓的文档（如测试矩阵细目）放 `docs/` 顶层，不挂在某个需求目录下。

## 归档后不改写

`final.md` 与 `report.md` 记的是当时的事实。后续需求改动了同一处代码，**在它自己的目录里记**，
不回头改旧目录 —— 旧目录被新需求取代时，在文件头写一行「已被 `<新 slug>` 取代」。
