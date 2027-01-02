---
doc: adr/README
scope: ADR 目录的约定：编号规则、缺口沿革、背景必须自包含
excludes: 单条决策的内容（在各自的 ADR 里）
updated-by: 编号撞车或写法约定变了才改
---
# ADR 目录说明

全局编号 ADR：`NNNN-<slug>.md`，按编号递增。每份文件都有 `## 状态` 一节。

## 编号缺口

- 缺 `0005` / `0006` / `0023`：从未分配（不是丢失）。
- `0064` 共用两份：`0064-mouse-wheel-only.md`（已 superseded）与 `0064-steer-does-not-interrupt.md`。
  不改名，以免既有指针失效（沿革见 [ADR-0066](0066-restore-in-app-text-selection.md)）。
- `0095` 曾同时被两份占用（`0095-search-engine-cost-selection.md` 与解除「不做安全」的定位 ADR）；后者已改为
  [0096](0096-security-as-optional-component.md)，引用已同步。
- `0097` 是 `/cd` 切工作区（`0097-session-cwd-switch.md`）；它与 `0095` 的搜索后端选型无关。
- `0098` 是自学习回路（`0098-self-learning-reflection-loop.md`）；两份分支各自把 `0097` 给了新 ADR，合入时自学习那份顺延为 `0098`，引用已同步。

## 背景必须自包含

每份 ADR 的 `## 背景` 写清三件事：**谁提出的、什么场景下撞上了这个问题、不解决会怎样**。
过程材料（探索记录、候选对比、评审）不进仓库，因此背景不能写成「详见某份文档」——
读者只靠这份 ADR 就得看懂当时为什么非做不可。

取舍的结论写进 `docs/design.md`；这份 ADR 自己说明为什么选它、否决了什么。
